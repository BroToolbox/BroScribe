//! Template definitions and automatic-run preferences in Settings.
//!
//! The editor sends instructions on stdin and keeps each draft bound to the
//! version it opened, including when a save is refused or returns late.

use std::collections::HashMap;
use std::ffi::OsString;

use crate::ui::kit::Checkbox;
use crate::ui::kit::DialogBody as _;
use crate::ui::kit::Input;
use crate::ui::kit::OpensMenu as _;
use crate::ui::kit::Textarea;
use broscribe_core::Error;
use broscribe_core::templates::{self, Template};
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputState, TextareaState};
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AppContext as _, Context, Entity, Focusable as _, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Window, div,
};

use crate::jobs::{ChildKind, core_user_text, failure_text};
use crate::state::{AppEvent, AppState, SummarySettingsSection};
use crate::ui::kit::{self, StatusKind, button};
use crate::ui::text_line;
use crate::views::settings::{args, muted, reload_config};
use crate::views::template_catalog::list_templates;

/// `{"name","description","body"[,"baseline"]}`: what `templates new | edit
/// <id> --stdin` reads. `baseline` (edit only) is the definition the editor
/// opened on: the CLI writes only while the definition still matches it,
/// under the library write lock (`template_changed` otherwise).
pub fn template_stdin(
    name: &str,
    description: &str,
    body: &str,
    baseline: Option<&Template>,
) -> Vec<u8> {
    let mut input = serde_json::json!({
        "name": name,
        "description": description,
        "body": body,
    });
    if let Some(baseline) = baseline {
        input["baseline"] = serde_json::to_value(baseline).expect("a template serializes");
    }
    serde_json::to_vec(&input).expect("a template serializes")
}

/// The definition a successful `templates new | edit` wrote, read from its
/// reply (`{"template": {…}}`): the baseline of a draft that stays open.
fn saved_template(reply: &serde_json::Value) -> Option<Template> {
    let t = &reply["template"];
    let text = |key: &str| t[key].as_str().map(str::to_owned);
    Some(Template {
        id: text("id")?,
        name: text("name")?,
        description: text("description")?,
        body: text("body")?,
        builtin: t["builtin"].as_bool()?,
        overridden: t["overridden"].as_bool()?,
    })
}

/// Error codes of a save refused because the definition is not the one
/// the editor opened on: edited, reset or deleted since (`edit`), or
/// created meanwhile (`new`).
const CONFLICT_CODES: [&str; 2] = ["template_changed", "already_exists"];

/// `templates edit <id> --stdin` for an existing template, else `templates
/// new <id> --stdin`.
pub fn save_template_args(id: &str, existing: bool) -> Vec<OsString> {
    args([
        "templates",
        if existing { "edit" } else { "new" },
        id,
        "--stdin",
    ])
}

/// `templates auto add | remove <id>`.
pub fn auto_args(id: &str, on: bool) -> Vec<OsString> {
    args(["templates", "auto", if on { "add" } else { "remove" }, id])
}

/// A free ID for a copy of `id`: `<id>-copy`, `<id>-copy-2`, … within the
/// 40-character limit.
pub fn duplicate_id(id: &str, taken: &[String]) -> String {
    let stem: String = id.chars().take(30).collect();
    let mut candidate = format!("{stem}-copy");
    let mut n = 2;
    while taken.contains(&candidate) {
        candidate = format!("{stem}-copy-{n}");
        n += 1;
    }
    candidate
}

// ---- Settings → Templates ----

/// The template being written.
struct Editor {
    /// The template edited, or `None` for a new one (also a duplicate).
    existing: Option<String>,
    /// Which editor this is: a save started by an editor that was cancelled
    /// or replaced never closes, fills or rebinds a later one.
    generation: u64,
    /// The definition as it was when the editor opened (`None` for a new
    /// template): a save is refused with [`Editor::conflict`] when the
    /// definition on disk no longer matches it.
    baseline: Option<Template>,
    id: Entity<InputState>,
    name: Entity<InputState>,
    description: Entity<InputState>,
    body: Entity<TextareaState>,
    error: Option<String>,
    conflict: Option<Conflict>,
    initial: Draft,
    advanced: bool,
    _changes: Vec<Subscription>,
}

impl Editor {
    /// The fields as typed: what a save sends, and how its reply tells
    /// whether the user typed on meanwhile.
    fn draft(&self, cx: &gpui::App) -> Draft {
        Draft {
            id: self.id.read(cx).value().to_string(),
            name: self.name.read(cx).value().to_string(),
            description: self.description.read(cx).value().to_string(),
            body: self.body.read(cx).value().to_string(),
        }
    }
}

/// An [`Editor`]'s fields as typed (untrimmed).
#[derive(Clone, PartialEq)]
struct Draft {
    id: String,
    name: String,
    description: String,
    body: String,
}

/// The definition changed outside this editor since it opened; the draft is
/// kept until the user chooses.
#[derive(Clone, Debug, PartialEq)]
pub enum Conflict {
    /// It was edited, reset or created elsewhere: what is defined now.
    Changed(Template),
    /// It was deleted elsewhere.
    Deleted,
}

/// What a save found and did.
/// "Couldn't save {template}. {Cause}." and, while the editor still holds
/// the draft (`kept`), "Your text is kept." (WRT-08, SET-64).
pub fn save_failure(name: &str, cause: &str, kept: bool) -> String {
    failure_text(
        &format!("Couldn't save {name}."),
        cause,
        if kept { "Your text is kept." } else { "" },
    )
}

/// Why a save refused as changed shows no conflict: the template as it is
/// now could not be read.
const UNREADABLE_AFTER_CONFLICT: &str =
    "It was changed elsewhere, and BroScribe couldn't read the new version.";

enum SaveOutcome {
    Saved(std::result::Result<serde_json::Value, crate::jobs::CliError>),
    Conflict(Conflict),
    /// Refused as changed, and what is defined now could not be read.
    Unreadable,
}

pub struct TemplatesSettings {
    state: Entity<AppState>,
    templates: Option<std::result::Result<Vec<Template>, String>>,
    /// Bumped by every list; an older list's late answer is dropped.
    load_generation: u64,
    editor: Option<Editor>,
    /// Bumped by every editor opened.
    editor_generation: u64,
    menu_focus: HashMap<String, gpui::FocusHandle>,
    edit_focus: HashMap<String, gpui::FocusHandle>,
    new_focus: gpui::FocusHandle,
    row_status: HashMap<String, (StatusKind, String)>,
    editor_modal: Option<gpui::AnyWindowHandle>,
    discard_prompt: bool,
    providers: Option<Entity<super::providers::ProvidersView>>,
    providers_changed: Option<Subscription>,
    busy: bool,
    notice: Option<(String, bool)>,
}

impl TemplatesSettings {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            state,
            templates: None,
            load_generation: 0,
            editor: None,
            editor_generation: 0,
            menu_focus: HashMap::new(),
            edit_focus: HashMap::new(),
            new_focus: cx.focus_handle(),
            row_status: HashMap::new(),
            editor_modal: None,
            discard_prompt: false,
            providers: None,
            providers_changed: None,
            busy: false,
            notice: None,
        };
        this.load(cx);
        this
    }

    pub(crate) fn use_summary_providers(
        &mut self,
        providers: Entity<super::providers::ProvidersView>,
        cx: &mut Context<Self>,
    ) {
        self.providers_changed = Some(cx.observe(&providers, |_, _, cx| cx.notify()));
        self.providers = Some(providers);
    }

    #[cfg(test)]
    pub(crate) fn templates(&self) -> Option<&std::result::Result<Vec<Template>, String>> {
        self.templates.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn notice(&self) -> Option<&(String, bool)> {
        self.notice.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn editing(&self) -> Option<Option<&str>> {
        self.editor.as_ref().map(|e| e.existing.as_deref())
    }

    #[cfg(test)]
    pub(crate) fn editor_error(&self) -> Option<&str> {
        self.editor.as_ref().and_then(|e| e.error.as_deref())
    }

    /// The outside change a save of the open editor ran into, if any.
    #[cfg(test)]
    pub(crate) fn editor_conflict(&self) -> Option<&Conflict> {
        self.editor.as_ref().and_then(|e| e.conflict.as_ref())
    }

    /// Whether `id` runs after each meeting (`[templates] auto`).
    pub fn is_auto(&self, id: &str, cx: &gpui::App) -> bool {
        self.state
            .read(cx)
            .config()
            .templates
            .auto
            .iter()
            .any(|a| a == id)
    }

    pub fn load(&mut self, cx: &mut Context<Self>) {
        self.load_generation += 1;
        let generation = self.load_generation;
        if matches!(&self.templates, Some(Err(_))) {
            self.templates = None;
            cx.notify();
        }
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let task = self
            .state
            .read(cx)
            .cli()
            .spawn(cx.background_executor(), async move {
                list_templates(&data_dir)
            });
        cx.spawn(async move |this, cx| {
            let list = task.await;
            this.update(cx, |this, cx| {
                if this.load_generation != generation {
                    return;
                }
                this.templates = Some(list);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn template(&self, id: &str) -> Option<&Template> {
        self.templates
            .as_ref()?
            .as_ref()
            .ok()?
            .iter()
            .find(|t| t.id == id)
    }

    fn open_editor(
        &mut self,
        existing: Option<String>,
        baseline: Option<Template>,
        values: (String, String, String, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, name, description, body) = values;
        let id = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("id: lowercase letters, digits and -")
                .default_value(id)
        });
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Name")
                .default_value(name)
        });
        let description = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Short description (optional)")
                .default_value(description)
        });
        let body = cx.new(|cx| {
            TextareaState::new(window, cx)
                .placeholder("Instructions: what to write from the transcript, in Markdown.")
                .default_value(body)
        });
        let initial = Draft {
            id: id.read(cx).value().to_string(),
            name: name.read(cx).value().to_string(),
            description: description.read(cx).value().to_string(),
            body: body.read(cx).value().to_string(),
        };
        let mut changes = [&name, &description]
            .into_iter()
            .map(|field| cx.observe(field, |_, _, cx| cx.refresh_windows()))
            .collect::<Vec<_>>();
        changes.push(cx.observe(&body, |_, _, cx| cx.refresh_windows()));
        self.editor_generation += 1;
        self.editor = Some(Editor {
            existing,
            generation: self.editor_generation,
            baseline,
            id,
            name,
            description,
            body,
            error: None,
            conflict: None,
            initial,
            advanced: false,
            _changes: changes,
        });
        self.notice = None;
        cx.notify();
    }

    fn editor_id(&self, editor: &Editor, draft: &Draft) -> String {
        if let Some(id) = &editor.existing {
            return id.clone();
        }
        if !draft.id.trim().is_empty() {
            return draft.id.trim().to_owned();
        }
        let stem = broscribe_core::paths::slugify(&draft.name);
        let stem = stem.trim_matches('-');
        let stem = if stem.is_empty() { "template" } else { stem };
        let id = stem
            .chars()
            .take(templates::ID_MAX_CHARS)
            .collect::<String>();
        if self.template(&id).is_none() {
            return id;
        }
        let taken = self
            .templates
            .iter()
            .flatten()
            .flatten()
            .map(|template| template.id.clone())
            .collect::<Vec<_>>();
        duplicate_id(&id, &taken)
    }

    fn mount_editor(
        &mut self,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(editor) = &self.editor else {
            return;
        };
        if self.editor_modal.is_some() || window.root::<gpui::component::Root>().flatten().is_none()
        {
            return;
        }
        let title = editor.baseline.as_ref().map_or_else(
            || "New template".to_owned(),
            |template| format!("Edit “{}”", template.name),
        );
        let name = editor.name.clone();
        let initial_focus = std::cell::Cell::new(true);
        let view = cx.weak_entity();
        self.editor_modal = Some(window.window_handle());
        opener.focus(window, cx);
        window.open_dialog(cx, move |dialog, window, cx| {
            // BroScribe's dialogs stand on the popover ground, not the desk.
            let dialog = dialog.bg(cx.theme().popover);
            if initial_focus.replace(false) {
                name.focus_handle(cx).focus(window, cx);
            }
            let content = view
                .update(cx, |this, cx| {
                    this.editor
                        .as_ref()
                        .map(|editor| this.render_editor(editor, cx).into_any_element())
                })
                .ok()
                .flatten();
            let cancel = view.clone();
            dialog
                .title(kit::dialog_heading("template-editor-title", title.clone()))
                .width(window.rem_size() * 40.)
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .on_ok(|_, _, _| false)
                .on_cancel(move |_, window, cx| {
                    cancel
                        .update(cx, |this, cx| this.request_editor_close(window, cx, None))
                        .unwrap_or(true)
                })
                .on_close({
                    let opener = opener.clone();
                    move |_, window, cx| opener.focus(window, cx)
                })
                .scroll_body("template-editor-body", div().children(content))
        });
    }

    pub(super) fn has_discard_prompt(&self) -> bool {
        self.discard_prompt
    }

    pub(super) fn has_editor_modal(&self) -> bool {
        self.editor_modal.is_some()
    }

    pub(super) fn close_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_resolved: Option<super::SettingsExit>,
    ) -> bool {
        let mounted = self.editor_modal.is_some();
        if !self.request_editor_close(window, cx, on_resolved) {
            return false;
        }
        if mounted {
            window.close_dialog(cx);
        }
        true
    }

    fn request_editor_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_resolved: Option<super::SettingsExit>,
    ) -> bool {
        if self.discard_prompt || self.busy {
            return false;
        }
        let Some(editor) = &self.editor else {
            return true;
        };
        if editor.draft(cx) == editor.initial {
            self.cancel_edit(cx);
            self.editor_modal = None;
            return true;
        }
        let name = editor
            .baseline
            .as_ref()
            .map_or("this template", |template| template.name.as_str());
        let title = if editor.baseline.is_some() {
            format!("Discard changes to “{name}”?")
        } else {
            "Discard changes to this template?".into()
        };
        let opener = window
            .focused(cx)
            .unwrap_or_else(|| editor.name.focus_handle(cx));
        let dialog = window.window_handle();
        let view = cx.weak_entity();
        let cancel = view.clone();
        self.discard_prompt = true;
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |_| {
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line("template-discard-title", title.clone()),
                    "template-discard",
                    "template-discard-actions",
                    "template-discard-cancel",
                    kit::confirm_line("template-discard-confirm", "Discard"),
                );
                spec.goes.push(kit::confirm_line(
                    "template-discard-changes",
                    "Your unsaved changes to the template.",
                ));
                Some(spec)
            },
            move |_, cx| {
                let _ = cancel.update(cx, |this, cx| {
                    this.discard_prompt = false;
                    super::clear_pending_transitions(cx);
                });
                true
            },
            move |_, cx| {
                let close = view.clone();
                cx.defer(move |cx| {
                    let _ = dialog.update(cx, |_, window, cx| {
                        let _ = close.update(cx, |this, cx| {
                            this.cancel_edit(cx);
                            this.editor_modal = None;
                            this.discard_prompt = false;
                        });
                        window.close_dialog(cx);
                        if let Some(on_resolved) = on_resolved {
                            on_resolved(window, cx);
                        }
                    });
                });
                true
            },
        );
        false
    }

    pub(super) fn is_saving(&self) -> bool {
        self.busy
    }

    pub(super) fn has_unsaved_edits(&self, cx: &gpui::App) -> bool {
        self.busy
            || self
                .editor
                .as_ref()
                .is_some_and(|editor| editor.draft(cx) != editor.initial)
    }

    pub fn new_template(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_editor(None, None, Default::default(), window, cx);
    }

    /// Opens the editor on `id` as listed; that definition is the baseline
    /// a save checks the file against.
    pub fn edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.template(id).cloned() else {
            return;
        };
        self.open_on(t, window, cx);
    }

    fn open_on(&mut self, t: Template, window: &mut Window, cx: &mut Context<Self>) {
        let values = (
            t.id.clone(),
            t.name.clone(),
            t.description.clone(),
            t.body.clone(),
        );
        self.open_editor(Some(t.id.clone()), Some(t), values, window, cx);
    }

    pub fn duplicate(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(t) = self.template(id).cloned() else {
            return;
        };
        let taken: Vec<String> = self
            .templates
            .iter()
            .flatten()
            .flatten()
            .map(|t| t.id.clone())
            .collect();
        self.open_editor(
            None,
            None,
            (
                duplicate_id(&t.id, &taken),
                format!("{} (copy)", t.name),
                t.description,
                t.body,
            ),
            window,
            cx,
        );
    }

    /// Closes the editor and drops its draft. A save still running ends on
    /// its own and reports in the notice; it never touches a later editor.
    pub fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.editor = None;
        cx.notify();
    }

    /// Writes the editor's template through the CLI (stdin JSON). An edit
    /// sends the definition the editor opened on as `baseline` and a new
    /// template is create-only, so the CLI writes nothing (under the library
    /// write lock) once the definition changed elsewhere; the editor then
    /// shows the conflict with what is defined now, keeping the draft. The
    /// editor closes on success only while its fields still hold what was
    /// sent; text typed during the save stays, checked from then on against
    /// the version saved.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            return;
        };
        if self.busy {
            return;
        }
        let draft = editor.draft(cx);
        let id = self.editor_id(editor, &draft);
        let name = draft.name.trim().to_owned();
        let description = draft.description.trim();
        let body = draft.body.as_str();
        let error = if let Err(e) = templates::validate_id(&id) {
            Some(failure_text(
                "This ID can't be used.",
                &core_user_text(&e),
                "",
            ))
        } else if name.is_empty() {
            Some("Give the template a name.".to_owned())
        } else if body.trim().is_empty() {
            Some("Write the template's instructions.".to_owned())
        } else if body.chars().count() > templates::BODY_MAX_CHARS {
            Some("Use 8,000 characters or fewer for instructions.".into())
        } else {
            None
        };
        let generation = editor.generation;
        let baseline = editor.baseline.clone();
        let command = save_template_args(&id, editor.existing.is_some());
        if let Some(editor) = &mut self.editor {
            editor.error = error.clone();
            editor.conflict = None;
        }
        if error.is_some() {
            cx.notify();
            return;
        }
        let stdin = template_stdin(&name, description, body, baseline.as_ref());
        let (cli, data_dir) = {
            let s = self.state.read(cx);
            (s.cli().clone(), s.paths().data_dir.clone())
        };
        let task = cx.background_executor().spawn(async move {
            match cli.run_blocking_stdin(&command, ChildKind::Command, stdin) {
                // Refused as changed: show what is defined now.
                Err(e) if CONFLICT_CODES.contains(&e.code.as_str()) => {
                    match templates::get(&data_dir, &id) {
                        Ok(current) => SaveOutcome::Conflict(Conflict::Changed(current)),
                        Err(Error::NotFound(_)) => SaveOutcome::Conflict(Conflict::Deleted),
                        Err(e) => {
                            tracing::warn!(code = e.code(), "reading a template after a conflict");
                            SaveOutcome::Unreadable
                        }
                    }
                }
                result => SaveOutcome::Saved(result),
            }
        });
        self.busy = true;
        self.notice = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let close = this
                .update(cx, |this, cx| {
                    let mut close = None;
                    this.busy = false;
                    let now = this
                        .editor
                        .as_ref()
                        .filter(|e| e.generation == generation)
                        .map(|e| e.draft(cx));
                    let unchanged = now.as_ref() == Some(&draft);
                    let editor = this.editor.as_mut().filter(|e| e.generation == generation);
                    match (outcome, editor) {
                        (SaveOutcome::Saved(Ok(reply)), Some(editor)) if !unchanged => {
                            // Typed on during the save: the draft stays, now an
                            // edit of the version saved (a new template given
                            // another ID meanwhile is still a new one).
                            let same_id = now
                                .as_ref()
                                .is_some_and(|now| now.id == draft.id && now.name == draft.name);
                            if (editor.existing.is_some() || same_id)
                                && let Some(saved) = saved_template(&reply)
                            {
                                editor.existing = Some(saved.id.clone());
                                editor.baseline = Some(saved);
                            }
                            this.notice = Some((
                                format!("Saved {name}. Changes typed since are not saved yet."),
                                false,
                            ));
                        }
                        (SaveOutcome::Saved(Ok(_)), editor) => {
                            if editor.is_some() {
                                this.editor = None;
                                close = this.editor_modal.take();
                            }
                            this.notice = Some((format!("Saved {name}."), false));
                        }
                        (SaveOutcome::Saved(Err(e)), Some(editor)) => {
                            editor.error = Some(save_failure(&name, &e.user_text(), true));
                        }
                        (SaveOutcome::Saved(Err(e)), None) => {
                            this.notice = Some((save_failure(&name, &e.user_text(), false), true));
                        }
                        (SaveOutcome::Conflict(conflict), Some(editor)) => {
                            editor.conflict = Some(conflict);
                        }
                        (SaveOutcome::Conflict(_), None) => {
                            this.notice = Some((
                                save_failure(&name, "It was changed elsewhere.", false),
                                true,
                            ));
                        }
                        (SaveOutcome::Unreadable, Some(editor)) => {
                            editor.error =
                                Some(save_failure(&name, UNREADABLE_AFTER_CONFLICT, true));
                        }
                        (SaveOutcome::Unreadable, None) => {
                            this.notice =
                                Some((save_failure(&name, UNREADABLE_AFTER_CONFLICT, false), true));
                        }
                    }
                    // The list shows what is defined now (a save or an outside change).
                    this.load(cx);
                    cx.refresh_windows();
                    cx.notify();
                    close
                })
                .ok()
                .flatten();
            if let Some(close) = close {
                let _ = cx.update_window(close, |_, window, cx| window.close_dialog(cx));
            }
        })
        .detach();
    }

    /// After a conflict: saves the draft over what is defined now (a
    /// deleted template is created again), checked against that version.
    pub fn keep_mine(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        let Some(conflict) = editor.conflict.take() else {
            return;
        };
        match conflict {
            Conflict::Changed(current) => {
                editor.existing = Some(current.id.clone());
                editor.baseline = Some(current);
            }
            Conflict::Deleted => {
                editor.existing = None;
                editor.baseline = None;
            }
        }
        self.save(cx);
    }

    /// After a conflict: drops the draft for what is defined now (closes
    /// the editor when the template was deleted).
    pub fn take_theirs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conflict) = self.editor.as_mut().and_then(|e| e.conflict.take()) else {
            return;
        };
        match conflict {
            Conflict::Changed(current) => self.open_on(current, window, cx),
            Conflict::Deleted => {
                self.editor = None;
                if self.editor_modal.take().is_some() {
                    window.close_dialog(cx);
                }
                cx.notify();
            }
        }
    }

    /// Runs a write without stdin, then reloads the list and the config.
    /// `failed` is the failure's first sentence ("Couldn't delete Meeting
    /// notes.").
    fn row_busy(&self, id: &str) -> bool {
        self.row_status
            .get(id)
            .is_some_and(|(kind, _)| *kind == StatusKind::Pending)
    }

    fn run_write(
        &mut self,
        id: &str,
        command: Vec<OsString>,
        done: String,
        failed: String,
        cx: &mut Context<Self>,
    ) {
        if self.row_busy(id) {
            return;
        }
        let task = self.state.read(cx).run_cli(command, ChildKind::Command, cx);
        let id = id.to_owned();
        self.row_status
            .insert(id.clone(), (StatusKind::Pending, "Saving…".into()));
        cx.notify();
        let state = self.state.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            cx.update(|cx| reload_config(&state, cx)).await;
            let _ = this.update(cx, |this, cx| {
                this.row_status.insert(
                    id,
                    match result {
                        Ok(_) => (StatusKind::Done, done),
                        Err(e) => (
                            StatusKind::Failed,
                            failure_text(&failed, &e.user_text(), ""),
                        ),
                    },
                );
                this.load(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn confirm_template_change(
        &mut self,
        id: &str,
        reset: bool,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(template) = self
            .template(id)
            .filter(|t| !self.row_busy(id) && if reset { t.overridden } else { !t.builtin })
            .cloned()
        else {
            return;
        };
        let title = if reset {
            format!("Reset “{}” to the built-in text?", template.name)
        } else {
            format!("Delete “{}”?", template.name)
        };
        let edit_id = if reset {
            Some(id)
        } else {
            let list = self.templates.as_ref().and_then(|list| list.as_ref().ok());
            list.and_then(|list| {
                let index = list.iter().position(|row| row.id == id)?;
                list.get(index + 1).map(|row| row.id.as_str())
            })
        };
        let success = edit_id
            .and_then(|id| self.edit_focus.get(id))
            .unwrap_or(&self.new_focus)
            .clone();
        let view = cx.weak_entity();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |_| {
                use kit::confirm_line as line;
                let mut spec = kit::ConfirmSpec::new(
                    line("template-delete-title", title.clone()),
                    "template-delete-body",
                    "template-delete-footer",
                    "template-delete-cancel",
                    line(
                        "template-delete-confirm",
                        if reset {
                            "Reset template"
                        } else {
                            "Delete template"
                        },
                    ),
                );
                spec.success_focus = Some(success.clone());
                spec.goes.push(line(
                    "template-delete-goes",
                    if reset {
                        "Your edits to the template’s name, description and instructions."
                    } else {
                        "The template, from Templates in every meeting's About section"
                    },
                ));
                if reset {
                    spec.changes.push(line(
                        "template-reset-changes",
                        "The original built-in template returns.",
                    ));
                }
                spec.stays.push(line(
                    "template-delete-stays",
                    "Results it already produced, which you can still read, copy and export",
                ));
                Some(spec)
            },
            |_, _| true,
            move |_, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.remove_definition(&template, reset, cx);
                });
                true
            },
        );
    }

    fn remove_definition(&mut self, shown: &Template, reset: bool, cx: &mut Context<Self>) {
        let Template { id, name, .. } = shown;
        let expected = broscribe_core::confirmation::digest(shown).expect("a template serializes");
        let (command, done) = if reset {
            (
                "reset",
                format!("{name} is back to its built-in instructions."),
            )
        } else {
            (
                "delete",
                format!("Deleted {name}. Results it produced stay with their meetings."),
            )
        };
        self.run_write(
            id,
            args(["templates", command, id, "--expect", &expected]),
            done,
            format!("Couldn't {command} {name}."),
            cx,
        );
    }

    pub fn set_auto(&mut self, id: &str, on: bool, cx: &mut Context<Self>) {
        let name = self.template(id).map_or(id, |t| t.name.as_str()).to_owned();
        self.run_write(
            id,
            auto_args(id, on),
            if on {
                format!("{name} is set to run after automatic summaries.")
            } else {
                format!("{name} runs only on request.")
            },
            format!("Couldn't change when {name} runs."),
            cx,
        );
    }

    fn render_editor(&self, editor: &Editor, cx: &Context<Self>) -> impl IntoElement {
        let draft = editor.draft(cx);
        let count = draft.body.chars().count();
        let over_limit = count > templates::BODY_MAX_CHARS;
        let id = self.editor_id(editor, &draft);
        let count = format!("{count} / 8,000");
        let mut el = kit::stack().w_full().flex_none().id("template-editor")
            .role(Role::Group).aria_label("Template editor")
            .child(kit::field("template-name-label", "Name", None,
                |label| Input::new(&editor.name).aria_label(label), cx).w_full())
            .child(kit::field("template-description-label", "Description",
                Some(("template-description-optional".into(), "Optional".into())),
                |label| Input::new(&editor.description).aria_label(label), cx).w_full())
            .child(kit::field("template-instructions-label", "Instructions",
                Some(("template-editor-note".into(), "The transcript is sent with these instructions to the AI provider you choose when you run the template.".into())),
                |label| Textarea::new(&editor.body).h(gpui::rems(12.5)).aria_label(label), cx).w_full())
            .child(div().w_full().flex().justify_end().child(if over_limit {
                kit::status_line("template-instructions-count", StatusKind::Failed, count, cx)
            } else { muted("template-instructions-count", count, cx) }))
            .child(kit::Button::new("template-editor-advanced").label("Advanced").ghost()
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(editor) = &mut this.editor { editor.advanced = !editor.advanced; }
                    cx.refresh_windows();
                })))
            .when(editor.advanced, |el| el.child(muted("template-id-label", format!("ID: {id}"), cx)))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if event.keystroke.key == "enter" && event.keystroke.modifiers.secondary(cx)
                    && this.editor.as_ref().is_some_and(|editor| editor.conflict.is_none()) {
                    cx.stop_propagation();
                    this.save(cx);
                }
            }));
        if let Some(error) = &editor.error {
            el = el.child(kit::status_line(
                "template-editor-error",
                StatusKind::Failed,
                error.clone(),
                cx,
            ));
        }
        if let Some(conflict) = &editor.conflict {
            let (text, keep, take) = match conflict {
                Conflict::Changed(current) => (
                    format!(
                        "Not saved: \"{}\" was changed elsewhere after you opened it. Your text \
                         is kept here.",
                        current.name
                    ),
                    "Save mine over it",
                    "Use the other version",
                ),
                Conflict::Deleted => (
                    "Not saved: this template was deleted elsewhere after you opened it. Your \
                     text is kept here."
                        .to_owned(),
                    "Recreate with your text",
                    "Discard your changes",
                ),
            };
            el = el.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(kit::status_line(
                        "template-editor-conflict",
                        StatusKind::Failed,
                        text,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(button(
                                "template-keep-mine",
                                keep,
                                !self.busy,
                                cx,
                                |this: &mut Self, _, cx| this.keep_mine(cx),
                            ))
                            .child(button(
                                "template-take-theirs",
                                take,
                                !self.busy,
                                cx,
                                |this: &mut Self, window, cx| this.take_theirs(window, cx),
                            )),
                    ),
            );
        }
        let can_save = !self.busy
            && editor.conflict.is_none()
            && !over_limit
            && !draft.name.trim().is_empty()
            && !draft.body.trim().is_empty();
        el.child(kit::confirm_actions(
            button(
                "template-cancel",
                "Cancel",
                true,
                cx,
                |this: &mut Self, window, cx| {
                    this.close_editor(window, cx, None);
                },
            )
            .outline(),
            button(
                "template-save",
                "Save",
                can_save,
                cx,
                |this: &mut Self, _, cx| this.save(cx),
            )
            .map(|button| kit::primary(button, !can_save, cx))
            .accessibility_label("Save template"),
            cx,
        ))
    }
}

impl Render for TemplatesSettings {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = cx.theme().border;
        let idle = !self.busy;
        let create_focus = self.new_focus.clone();
        let new_opener = create_focus.clone();
        let mut el = div()
            .id("settings-templates")
            .flex()
            .flex_col()
            .min_w_0()
            .gap_2()
            .child(muted(
                "settings-templates-note",
                "Open Templates in the meeting's About section. You can edit built-in templates. \
                 Reset restores their original text.",
                cx,
            ))
            .child(
                button(
                    "template-new",
                    "New template…",
                    idle && self.editor.is_none(),
                    cx,
                    move |this: &mut Self, window, cx| {
                        this.new_template(window, cx);
                        this.mount_editor(new_opener.clone(), window, cx);
                    },
                )
                .track_focus(&create_focus)
                .small()
                .self_end()
                .icon(crate::ui::icons::ADD),
            );
        if let Some((text, error)) = &self.notice {
            el = el.child(kit::status_line(
                "templates-settings-notice",
                if *error {
                    StatusKind::Failed
                } else {
                    StatusKind::Done
                },
                text.clone(),
                cx,
            ));
        }
        if self.editor_modal.is_none()
            && let Some(editor) = &self.editor
        {
            el = el.child(self.render_editor(editor, cx));
        }
        let list = match &self.templates {
            None => {
                return el.child(kit::status_line(
                    "templates-settings-loading",
                    StatusKind::Pending,
                    "Reading the templates…",
                    cx,
                ));
            }
            Some(Err(e)) => {
                return el.child(kit::retry_line(
                    "templates-settings-error",
                    e.clone(),
                    cx,
                    |this, _, cx| this.load(cx),
                ));
            }
            Some(Ok(list)) => list.clone(),
        };
        for (ix, t) in list.iter().enumerate() {
            let auto = self.is_auto(&t.id, cx);
            let idle = !self.row_busy(&t.id)
                && (!self.busy
                    || self
                        .editor
                        .as_ref()
                        .is_none_or(|editor| editor.existing.as_deref() != Some(&t.id)));
            let kind = match (t.builtin, t.overridden) {
                (true, true) => "Built-in · edited",
                (true, false) => "Built-in",
                _ => "Yours",
            };
            let edit_id = t.id.clone();
            let edit_focus = self
                .edit_focus
                .entry(t.id.clone())
                .or_insert_with(|| cx.focus_handle())
                .clone();
            let edit_opener = edit_focus.clone();
            let more_focus = self
                .menu_focus
                .entry(t.id.clone())
                .or_insert_with(|| cx.focus_handle())
                .clone();
            let more_opener = more_focus.clone();
            let menu_view = cx.weak_entity();
            let definition = t.clone();
            let auto_id = t.id.clone();
            let actions = div()
                .flex()
                .flex_none()
                .justify_end()
                .gap_2()
                .child(
                    button(
                        ("template-edit", ix),
                        "Edit",
                        idle && self.editor.is_none(),
                        cx,
                        move |this: &mut Self, window, cx| {
                            this.edit(&edit_id, window, cx);
                            this.mount_editor(edit_opener.clone(), window, cx);
                        },
                    )
                    .track_focus(&edit_focus)
                    .accessibility_label(format!("Edit {}", t.name))
                    .small(),
                )
                .child(
                    crate::ui::kit::Button::new(("template-more", ix))
                        .label("More")
                        .icon(gpui::component::Icon::empty().path("icons/ellipsis.svg"))
                        .small()
                        .ghost()
                        .disabled(!idle)
                        .accessibility_label(format!("More actions for {}", t.name))
                        .opens_menu(format!("More actions for {}", t.name), move |menu, _, _| {
                            use gpui::assets::IconName;
                            let id = definition.id.clone();
                            let trigger = more_opener.clone();
                            let view = menu_view.clone();
                            let duplicate = crate::ui::kit::MenuItem::new("Duplicate")
                                .icon(IconName::Copy)
                                .on_click(move |window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.duplicate(&id, window, cx);
                                        this.mount_editor(trigger.clone(), window, cx);
                                    });
                                });
                            let menu = menu.item(duplicate);
                            if !definition.builtin || definition.overridden {
                                let reset = definition.builtin;
                                let id = definition.id.clone();
                                let trigger = more_opener.clone();
                                let view = menu_view.clone();
                                menu.item(
                                    crate::ui::kit::MenuItem::new(if reset {
                                        "Reset to built-in"
                                    } else {
                                        "Delete"
                                    })
                                    .icon(if reset {
                                        IconName::Undo
                                    } else {
                                        IconName::Trash
                                    })
                                    .on_click(
                                        move |window, cx| {
                                            let _ = view.update(cx, |this, cx| {
                                                this.confirm_template_change(
                                                    &id,
                                                    reset,
                                                    trigger.clone(),
                                                    window,
                                                    cx,
                                                )
                                            });
                                        },
                                    ),
                                )
                            } else {
                                menu
                            }
                        })
                        .align_end()
                        .opener(&more_focus),
                );
            let automatic = Checkbox::new(("template-auto", ix))
                .label("Run after automatic summaries")
                .accessibility_label(format!("Run after automatic summaries: {}", t.name))
                .checked(auto)
                .disabled(!idle)
                .on_change(
                    cx.listener(move |this, checked, _, cx| this.set_auto(&auto_id, *checked, cx)),
                );
            // The row's group is named apart from its name line, so no node
            // nests another with the same text.
            el = el.child(
                kit::list_row(("settings-template", ix), false, false, cx)
                    .tooltip(kit::title_tooltip(t.name.clone()))
                    .role(Role::Group)
                    .aria_label(SharedString::from(format!("Template: {}", t.name)))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .py_1()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .flex_1()
                                    .min_w_0()
                                    .child(
                                        text_line(
                                            format!("template-{ix}-name"),
                                            Role::Label,
                                            t.name.clone(),
                                        )
                                        .truncate()
                                        .flex_1()
                                        .min_w_0()
                                        .font_weight(FontWeight::SEMIBOLD),
                                    )
                                    .child(gpui::component::tag::Tag::secondary().small().child(
                                        muted(format!("template-{ix}-kind"), kind, cx).truncate(),
                                    )),
                            )
                            .child(actions),
                    )
                    .children((!t.description.is_empty()).then(|| {
                        use gpui::base::TestTextExt as _;
                        muted(
                            format!("template-{ix}-description"),
                            t.description.clone(),
                            cx,
                        )
                        .w_full()
                        .min_w_0()
                        .whitespace_normal()
                        .test_text(t.description.clone())
                    }))
                    .child(automatic)
                    .children(self.row_status.get(&t.id).map(|(kind, message)| {
                        kit::status_line(
                            format!("template-row-result-{}", t.id),
                            *kind,
                            message.clone(),
                            cx,
                        )
                    })),
            );
        }
        let config = self.state.read(cx).config();
        let reason =
            if config.templates.auto.is_empty() {
                None
            } else if config.auto_enrich == broscribe_core::config::AutoEnrich::Off {
                Some((
                    "Automatic summaries are off.",
                    SummarySettingsSection::AutomaticSummaries,
                    "Open automatic summaries",
                ))
            } else if !self.providers.as_ref().is_some_and(|providers| {
                providers.read(cx).summary_rows(config).iter().any(|row| {
                    config.profile.llm.is_empty() || config.profile.llm.contains(&row.id)
                })
            }) {
                Some((
                    "No AI provider is turned on for automatic summaries.",
                    SummarySettingsSection::Providers,
                    "Open AI providers",
                ))
            } else {
                None
            };
        let finished_deletions = self.row_status.iter().filter(|(id, (kind, _))| {
            *kind == StatusKind::Done && !list.iter().any(|template| &template.id == *id)
        });
        let el = el.children(finished_deletions.map(|(id, (kind, words))| {
            kit::status_line(
                format!("template-row-result-{id}"),
                *kind,
                words.clone(),
                cx,
            )
        }));
        el.when_some(reason, |el, (reason, section, label)| {
            el.child(kit::status_line(
                "settings-templates-auto-note",
                StatusKind::Attention,
                format!("Templates set to run after automatic summaries won’t run. {reason}"),
                cx,
            ))
            .child(
                crate::ui::kit::Button::new("templates-open-automatic-settings")
                    .label(label)
                    .ghost()
                    .self_start()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state
                            .update(cx, |_, cx| cx.emit(AppEvent::OpenSummarySettings(section)))
                    })),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use serde_json::json;

    use super::*;
    use crate::views::person_picker::fixtures;
    use crate::views::template_catalog::test_support::{fake_cli, log};
    #[test]
    fn helpers_build_stdin_args_and_free_ids() {
        let stdin: serde_json::Value =
            serde_json::from_slice(&template_stdin("Synthetic", "Short", "Write it.", None))
                .unwrap();
        assert_eq!(
            stdin,
            json!({"name": "Synthetic", "description": "Short", "body": "Write it."})
        );
        assert_eq!(
            save_template_args("synthetic", false),
            args(["templates", "new", "synthetic", "--stdin"])
        );
        assert_eq!(
            save_template_args("bant", true),
            args(["templates", "edit", "bant", "--stdin"])
        );
        assert_eq!(
            auto_args("bant", true),
            args(["templates", "auto", "add", "bant"])
        );
        assert_eq!(
            auto_args("bant", false),
            args(["templates", "auto", "remove", "bant"])
        );
        let taken = vec!["bant-copy".to_owned()];
        assert_eq!(duplicate_id("bant", &taken), "bant-copy-2");
        assert_eq!(duplicate_id("meddic", &taken), "meddic-copy");
        assert!(duplicate_id(&"x".repeat(40), &[]).len() <= 40);
    }

    #[gpui::test]
    fn template_delete_dialog_cancel_returns_to_the_same_template(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{Expected, cancel_both_ways, click, draw};

        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        templates::save_user(
            &data_dir,
            "synthetic-recap",
            "Synthetic recap",
            "",
            "List it.",
        )
        .unwrap();
        cx.update(crate::ui::theme::init);
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| TemplatesSettings::new(state, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        cx.run_until_parked();
        let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        draw(vcx);
        let index = view.read_with(vcx, |view, _| {
            view.templates()
                .unwrap()
                .as_ref()
                .unwrap()
                .iter()
                .position(|template| template.id == "synthetic-recap")
                .unwrap()
        });
        let opener_id = format!("template-more-{index}");
        let open = |vcx: &mut gpui::VisualTestContext| {
            click(vcx, &opener_id, Role::Button);
            let point = vcx.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.role() == Some(Role::MenuItem) && node.label() == Some("Delete")
                    })
                    .expect("Delete in More menu")
                    .bounds()
                    .center()
            });
            vcx.simulate_click(point, Default::default());
            vcx.run_until_parked();
            draw(vcx);
        };
        cancel_both_ways(
            vcx,
            &opener_id,
            Expected {
                title: "Delete “Synthetic recap”?",
                cancel_id: "template-delete-cancel",
                action_id: "template-delete-confirm",
                action: "Delete template",
                lines: &[
                    (
                        "template-delete-goes",
                        "The template, from Templates in every meeting's About section",
                    ),
                    (
                        "template-delete-stays",
                        "Results it already produced, which you can still read, copy and export",
                    ),
                ],
                headings: &["What goes", "What stays"],
            },
            open,
        );
        open(vcx);
        click(vcx, "template-delete-confirm", Role::Button);
        assert!(
            log(dir.path(), "args.log").contains(" templates delete synthetic-recap --expect ")
        );
    }

    #[gpui::test]
    fn resetting_an_edited_template_confirms_the_original_returns_and_results_stay(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::{click, draw};
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        templates::save_user(&data_dir, "bant", "Acorn recap", "", "List the risks.").unwrap();
        cx.update(crate::ui::theme::init);
        let mut entity = None;
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|cx| TemplatesSettings::new(state, cx));
            entity = Some(view.clone());
            gpui::component::Root::new(view, window, cx)
        });
        let view = entity.unwrap();
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let open = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                view.update(cx, |this, cx| {
                    this.confirm_template_change("bant", true, cx.focus_handle(), window, cx);
                })
            })
        };
        open(&mut visual);
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.name == "Reset “Acorn recap” to the built-in text?")
            );
            tree.find("template-reset-changes");
            assert!(
                tree.read(tree.find("template-delete-stays"))
                    .1
                    .contains("Results it already produced")
            );
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(!log(dir.path(), "args.log").contains("templates reset bant"));
        open(&mut visual);
        click(&mut visual, "template-delete-confirm", Role::Button);
        assert!(log(dir.path(), "args.log").contains("templates reset bant --expect "));
    }

    #[gpui::test]
    fn settings_editors_write_through_the_cli_with_stdin(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, _lib, _s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        templates::save_user(
            &data_dir,
            "synthetic-retro",
            "Synthetic retro",
            "",
            "List it.",
        )
        .unwrap();
        templates::save_user(&data_dir, "bant", "BANT, mine", "", "My own BANT.").unwrap();
        let window = cx.add_window({
            let app = app.clone();
            move |_, cx| TemplatesSettings::new(app, cx)
        });
        cx.run_until_parked();
        window
            .update(cx, |t, window, cx| {
                let list = t.templates().unwrap().as_ref().unwrap();
                let bant = list.iter().find(|x| x.id == "bant").unwrap();
                assert!(bant.builtin && bant.overridden);
                // New: invalid input is refused before anything runs.
                t.new_template(window, cx);
                t.save(cx);
                assert!(t.editor_error().is_some());
                let editor = t.editor.as_ref().unwrap();
                let (id, name, body) =
                    (editor.id.clone(), editor.name.clone(), editor.body.clone());
                id.update(cx, |i, cx| i.set_value("synthetic-new", window, cx));
                name.update(cx, |i, cx| i.set_value("Synthetic new", window, cx));
                body.update(cx, |i, cx| {
                    i.set_value("Summarise the synthetic risks.", window, cx)
                });
                t.save(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let args_log = log(dir.path(), "args.log");
        assert!(
            args_log.contains(" templates new synthetic-new --stdin\n"),
            "{args_log}"
        );
        assert!(
            !args_log.contains("synthetic risks"),
            "instructions leaked into argv"
        );
        let stdin: serde_json::Value =
            serde_json::from_str(log(dir.path(), "stdin.log").lines().next().unwrap()).unwrap();
        assert_eq!(
            stdin,
            json!({"name": "Synthetic new", "description": "", "body": "Summarise the synthetic risks."})
        );
        window
            .update(cx, |t, window, cx| {
                assert!(t.editing().is_none());
                // Edit keeps the ID and sends `edit`.
                t.edit("synthetic-retro", window, cx);
                assert_eq!(t.editing(), Some(Some("synthetic-retro")));
                t.save(cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert!(log(dir.path(), "args.log").contains(" templates edit synthetic-retro --stdin\n"));
        window
            .update(cx, |t, window, cx| {
                // Duplicate opens a new one with a free ID.
                t.duplicate("synthetic-retro", window, cx);
                assert_eq!(t.editing(), Some(None));
                let id = t.editor.as_ref().unwrap().id.read(cx).value().to_string();
                assert_eq!(id, "synthetic-retro-copy");
                t.cancel_edit(cx);
                // Exercise the accepted write after the dialog-specific gate.
                let shown = t.template("synthetic-retro").unwrap().clone();
                t.remove_definition(&shown, false, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |t, _, cx| {
                let shown = t.template("bant").unwrap().clone();
                t.remove_definition(&shown, true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |t, _, cx| t.set_auto("bant", true, cx))
            .unwrap();
        cx.run_until_parked();
        let commands: Vec<String> = log(dir.path(), "args.log")
            .lines()
            .filter_map(|l| l.split(" --json ").nth(1).map(str::to_owned))
            .collect();
        assert_eq!(
            commands
                .iter()
                .filter(|c| c.starts_with("templates delete synthetic-retro --expect "))
                .count(),
            1
        );
        assert!(
            commands
                .iter()
                .any(|c| c.starts_with("templates reset bant --expect "))
        );
        assert!(commands.contains(&"templates auto add bant".to_owned()));
    }

    /// R13B-1 and section K: in the mounted editor at Largest in a 960×640
    /// window, Tab and Shift+Tab reveal every control of the dialog's
    /// scrolling body, and the multi-line Instructions field passes Tab on
    /// instead of indenting.
    #[gpui::test]
    fn r13_template_editor_tab_reveals_every_control_and_leaves_the_instructions(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let (view, visual) = crate::ui::kit::root_window(cx, 960., 640., |_, cx| {
            cx.new(|cx| TemplatesSettings::new(state, cx))
        });
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.new_template(window, cx);
                this.mount_editor(cx.focus_handle(), window, cx);
            })
        });
        let body = view.read_with(visual, |this, _| this.editor.as_ref().unwrap().body.clone());
        visual.update(|window, cx| {
            body.update(cx, |input, cx| {
                input.set_value("Line one\nLine two", window, cx);
            });
        });
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Template editor",
            "template-editor-body",
            &[
                "Name",
                "Description",
                "Instructions",
                "Advanced",
                "Cancel",
                "Save template",
            ],
        );
        visual.update(|_, cx| assert_eq!(body.read(cx).value(), "Line one\nLine two"));
    }

    /// R13N: editing an existing template, Tab and Shift+Tab reveal every
    /// control of the mounted editor in a short window at both text sizes.
    #[gpui::test]
    fn mounted_template_editor_reveals_tab_targets_in_both_directions(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let (view, visual) = crate::ui::kit::root_window(cx, 960., 640., |_, cx| {
            cx.new(|cx| TemplatesSettings::new(state, cx))
        });
        view.update_in(visual, |this, window, cx| {
            this.edit("meeting-notes", window, cx);
            assert!(this.editor.is_some());
            this.mount_editor(this.new_focus.clone(), window, cx);
        });
        kit::dialog_gate::draw(visual);
        kit::assert_tab_region_at_both_sizes(
            visual,
            "mounted template editor",
            "template-editor-body",
            &[
                "Name",
                "Description",
                "Instructions",
                "Advanced",
                "Cancel",
                "Save template",
            ],
        );
    }

    /// SET-05: every text of Settings → Templates is its own named node with a
    /// stable ID (`template-<ix>-name`); the wait for the list is a status,
    /// failures (list, save, conflict) are alerts, and no node nests another
    /// with the same text.
    #[gpui::test]
    fn template_editor_fields_fit_at_largest(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let (view, visual) = kit::root_window(cx, 1440., 900., |_, cx| {
            cx.new(|cx| TemplatesSettings::new(state, cx))
        });
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        view.update_in(visual, |this, window, cx| {
            this.edit("meeting-notes", window, cx);
            this.mount_editor(this.new_focus.clone(), window, cx);
        });
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| {
            let editor = view.read(cx).editor.as_ref().unwrap();
            for input in [&editor.name, &editor.description] {
                let input = input.read(cx);
                let bounds = input.input_bounds();
                let line_height = input.line_height().unwrap();
                assert!(
                    bounds.size.width >= window.rem_size() * 36.,
                    "{bounds:?} in the 40 rem dialog"
                );
                assert!(
                    bounds.size.height >= line_height,
                    "{bounds:?}, line height {line_height:?}"
                );
            }
        });
    }

    #[gpui::test]
    fn template_editor_dialog_generates_the_id_and_counts_unicode_instructions(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit::dialog_gate::draw;
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        cx.update(crate::ui::theme::init);
        let mut view = None;
        let window = cx.add_window(|window, cx| {
            let settings = cx.new(|cx| TemplatesSettings::new(state, cx));
            view = Some(settings.clone());
            gpui::component::Root::new(settings, window, cx)
        });
        let view = view.unwrap();
        cx.run_until_parked();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.assert_button_label("template-new", "New template…");
            view.update(cx, |this, cx| {
                this.new_template(window, cx);
                this.mount_editor(cx.focus_handle(), window, cx);
            })
        });
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.nodes.iter().any(|node| node.role == "Dialog"));
            for id in [
                "template-name-label",
                "template-description-label",
                "template-instructions-label",
            ] {
                tree.find(id);
            }
            assert!(tree.nodes.iter().all(|node| !node.name.starts_with("ID:")));
            view.update(cx, |this, cx| {
                let editor = this.editor.as_mut().unwrap();
                assert!(editor.name.focus_handle(cx).is_focused(window));
                editor
                    .name
                    .update(cx, |input, cx| input.set_value("Réunion Notes", window, cx));
                editor
                    .body
                    .update(cx, |input, cx| input.set_value("Aç", window, cx));
                editor.advanced = true;
            });
        });
        draw(&mut visual);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("template-id-label")).1,
                "ID: reunion-notes"
            );
            assert_eq!(
                tree.read(tree.find("template-instructions-count")).1,
                "2 / 8,000"
            );
        });
        view.update(&mut visual, |this, cx| this.save(cx));
        visual.run_until_parked();
        assert!(log(dir.path(), "args.log").contains("templates new reunion-notes --stdin"));
        assert!(view.read_with(&visual, |this, _| this.editor.is_none()));
    }

    #[gpui::test]
    fn template_automatic_checkbox_explains_missing_summary_prerequisites(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let window = cx.add_window({
            let state = state.clone();
            move |_, cx| TemplatesSettings::new(state, cx)
        });
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.auto_enrich = broscribe_core::config::AutoEnrich::Off;
            config.templates.auto.push("bant".into());
            state.set_config(config, cx);
        });
        cx.run_until_parked();
        let read = |cx: &mut TestAppContext, reason: &str| {
            cx.update_window(window.into(), |_, window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.read(tree.find("settings-templates-auto-note"))
                        .1
                        .ends_with(reason)
                );
                assert!(tree.nodes.iter().any(|node| node.role == "CheckBox"
                    && node.name.starts_with("Run after automatic summaries")));
            })
            .unwrap();
        };
        read(cx, "Automatic summaries are off.");
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.auto_enrich = broscribe_core::config::AutoEnrich::New;
            state.set_config(config, cx);
        });
        read(cx, "No AI provider is turned on for automatic summaries.");
    }

    #[gpui::test]
    fn builtin_template_descriptions_wrap_at_largest(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;

        let dir = tempfile::tempdir().unwrap();
        let (app, _, _) = fixtures::state(cx, dir.path());
        let (view, visual) = kit::root_window(cx, 420., 1400., |_, cx| {
            cx.new(|cx| TemplatesSettings::new(app, cx))
        });
        let descriptions = view.read_with(visual, |view, _| {
            view.templates()
                .unwrap()
                .as_ref()
                .unwrap()
                .iter()
                .enumerate()
                .filter(|(_, t)| t.name == "Meeting outline" || t.id == "bant")
                .map(|(index, t)| (index, t.name.clone(), t.description.clone()))
                .collect::<Vec<_>>()
        });
        assert_eq!(descriptions.len(), 2);

        kit::use_text_size(visual, ReadingSize::Largest);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let texts = gpui::base::test_support::texts(window);
            for (index, name, description) in &descriptions {
                let id = format!("template-{index}-description");
                assert_eq!(tree.read(tree.find(&id)), ("Label", description.as_str()));
                let text = texts
                    .iter()
                    .find(|text| text.text() == description)
                    .expect("the full description is drawn");
                assert!(
                    text.visible() && text.bounds().size.height > window.rem_size(),
                    "{text:?} in a {:?} viewport",
                    window.viewport_size()
                );
                assert_eq!(
                    tree.read(tree.find(&format!("template-more-{index}"))),
                    ("Button", format!("More actions for {name}").as_str())
                );
            }
        });
    }

    #[gpui::test]
    fn settings_template_texts_are_named_nodes(cx: &mut TestAppContext) {
        use crate::ui::spoken_log::{self, assert_distinct, node};

        let dir = tempfile::tempdir().unwrap();
        let (app, _lib, _s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        templates::save_user(
            &data_dir,
            "synthetic-retro",
            "Synthetic retro",
            "Invented retro notes.",
            "List it.",
        )
        .unwrap();
        let window = cx.add_window({
            let app = app.clone();
            move |_, cx| TemplatesSettings::new(app, cx)
        });
        cx.run_until_parked();
        let named = |cx: &mut TestAppContext, change: &dyn Fn(&mut TemplatesSettings)| {
            window
                .update(cx, |t, window, cx| {
                    change(t);
                    spoken_log::while_building(|| Render::render(t, window, cx)).1
                })
                .unwrap()
        };

        let loaded = named(cx, &|_| {});
        assert_distinct(&loaded, &["template-*-kind"]);
        assert_eq!(
            node(&loaded, "settings-templates-note"),
            (
                Role::Label,
                "Open Templates in the meeting's About section. You can edit built-in templates. Reset restores their original text."
            ),
        );
        assert!(
            !loaded
                .iter()
                .any(|(id, _, _)| id == "settings-templates-auto-note")
        );
        let (name_id, ..) = loaded
            .iter()
            .find(|(id, role, name)| {
                id.starts_with("template-")
                    && id.ends_with("-name")
                    && *role == Role::Label
                    && name == "Synthetic retro"
            })
            .unwrap_or_else(|| panic!("no name line for the user template: {loaded:?}"));
        let row = name_id.trim_end_matches("-name");
        assert_eq!(
            node(&loaded, &format!("{row}-kind")),
            (Role::Label, "Yours")
        );
        assert_eq!(
            node(&loaded, &format!("{row}-description")),
            (Role::Label, "Invented retro notes.")
        );

        let done = named(cx, &|t| {
            t.notice = Some(("Synthetic retro runs only on request.".into(), false))
        });
        assert_eq!(
            node(&done, "templates-settings-notice"),
            (Role::Status, "Synthetic retro runs only on request.")
        );
        let failed = named(cx, &|t| t.notice = Some(("synthetic failure".into(), true)));
        assert_eq!(
            node(&failed, "templates-settings-notice"),
            (Role::Alert, "synthetic failure")
        );

        window
            .update(cx, |t, window, cx| {
                t.notice = None;
                t.edit("synthetic-retro", window, cx);
            })
            .unwrap();
        let editing = named(cx, &|_| {});
        assert_distinct(&editing, &["template-*-kind"]);
        assert_eq!(node(&editing, "template-name-label"), (Role::Label, "Name"));
        assert_eq!(node(&editing, "template-editor-note").0, Role::Label);
        let refused = named(cx, &|t| {
            t.editor.as_mut().unwrap().error = Some("Give the template a name.".into())
        });
        assert_eq!(
            node(&refused, "template-editor-error"),
            (Role::Alert, "Give the template a name.")
        );
        let conflicted = named(cx, &|t| {
            let editor = t.editor.as_mut().unwrap();
            editor.error = None;
            editor.conflict = Some(Conflict::Deleted);
        });
        let (role, text) = node(&conflicted, "template-editor-conflict");
        assert_eq!(role, Role::Alert);
        assert!(
            text.starts_with("Not saved: this template was deleted"),
            "{text}"
        );
        assert_eq!(
            conflicted
                .iter()
                .filter(|(_, _, name)| name == text)
                .count(),
            1,
            "the conflict's words are one node: {conflicted:?}"
        );

        // Waits and read failures of the list.
        let waiting = named(cx, &|t| {
            t.editor = None;
            t.templates = None;
        });
        assert_eq!(
            node(&waiting, "templates-settings-loading"),
            (Role::Status, "Reading the templates…")
        );
        let unreadable = named(cx, &|t| {
            t.templates = Some(Err("synthetic read failure".into()))
        });
        assert_eq!(
            node(&unreadable, "templates-settings-error"),
            (Role::Alert, "synthetic read failure")
        );
    }

    /// The body typed into the open editor.
    fn type_body(t: &TemplatesSettings, text: &str, window: &mut Window, cx: &mut gpui::App) {
        let body = t.editor.as_ref().unwrap().body.clone();
        body.update(cx, |i, cx| i.set_value(text.to_owned(), window, cx));
    }

    fn editor_body(t: &TemplatesSettings, cx: &gpui::App) -> String {
        t.editor.as_ref().unwrap().body.read(cx).value().to_string()
    }

    #[gpui::test]
    fn r21_settings_close_respects_the_dirty_template_modal(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (handle, settings) = super::super::tests::open_settings_for_close_tests(dir.path(), cx);
        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        let templates = visual.update(|window, cx| {
            let templates = settings.read(cx).templates.clone();
            templates.update(cx, |editor, cx| {
                editor.new_template(window, cx);
                editor.mount_editor(editor.new_focus.clone(), window, cx);
                type_body(editor, "Unsaved synthetic template", window, cx);
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("template-editor-title");
            templates
        });
        visual.simulate_keystrokes("secondary-w");
        assert!(
            cx.windows().contains(&handle),
            "the shortcut must close only the dialog"
        );
        assert!(templates.read_with(cx, |editor, _| editor.discard_prompt));
        visual.update(|window, cx| window.draw(cx).clear(cx));
        visual.simulate_keystrokes("secondary-w");
        assert!(templates.read_with(cx, |editor, cx| !editor.discard_prompt
            && editor_body(editor, cx) == "Unsaved synthetic template"));
        cx.update(crate::menu::select_file_close);
        assert!(
            cx.windows().contains(&handle),
            "File → Close must ask about the draft"
        );
        assert!(templates.read_with(cx, |editor, _| editor.discard_prompt));
        visual.update(|window, cx| window.draw(cx).clear(cx));
        visual.simulate_keystrokes("escape");
        assert!(!cx.update(|cx| crate::ui::settings_window::prepare_to_quit(
            crate::ui::windows::close_window_checked,
            cx,
        )));
        let mut visual = gpui::VisualTestContext::from_window(handle, cx);
        crate::ui::kit::dialog_gate::draw(&mut visual);
        let discard = visual
            .debug_bounds("template-discard-confirm")
            .unwrap()
            .center();
        visual.simulate_click(discard, gpui::Modifiers::none());
        assert!(!cx.windows().contains(&handle), "discard resumes exit");
    }

    #[gpui::test]
    fn an_outside_change_is_a_conflict_that_keeps_the_draft(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, _lib, _s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        templates::save_user(
            &data_dir,
            "synthetic-retro",
            "Synthetic retro",
            "",
            "List it.",
        )
        .unwrap();
        let window = cx.add_window({
            let app = app.clone();
            move |_, cx| TemplatesSettings::new(app, cx)
        });
        cx.run_until_parked();
        window
            .update(cx, |t, window, cx| {
                t.edit("synthetic-retro", window, cx);
                type_body(t, "My synthetic draft.", window, cx);
            })
            .unwrap();
        // Another surface (the CLI) edits the template meanwhile; the CLI's
        // baseline check refuses the stale save.
        templates::save_user(
            &data_dir,
            "synthetic-retro",
            "Synthetic retro",
            "",
            "Their synthetic text.",
        )
        .unwrap();
        std::fs::write(dir.path().join("template-changed"), "").unwrap();
        window.update(cx, |t, _, cx| t.save(cx)).unwrap();
        cx.run_until_parked();
        // The edit carried the definition the editor opened on.
        let sent: serde_json::Value =
            serde_json::from_str(log(dir.path(), "stdin.log").lines().next().unwrap()).unwrap();
        assert_eq!(sent["body"], "My synthetic draft.");
        assert_eq!(sent["baseline"]["body"], "List it.");
        assert_eq!(sent["baseline"]["id"], "synthetic-retro");
        std::fs::remove_file(dir.path().join("template-changed")).unwrap();
        window
            .update(cx, |t, window, cx| {
                match t.editor_conflict() {
                    Some(Conflict::Changed(current)) => {
                        assert_eq!(current.body, "Their synthetic text.")
                    }
                    other => panic!("expected a conflict, got {other:?}"),
                }
                assert_eq!(editor_body(t, cx), "My synthetic draft.");
                // Taking theirs replaces the draft with the version on disk.
                t.take_theirs(window, cx);
                assert!(t.editor_conflict().is_none());
                assert_eq!(editor_body(t, cx), "Their synthetic text.");
                type_body(t, "My synthetic draft, again.", window, cx);
                t.save(cx);
            })
            .unwrap();
        cx.run_until_parked();
        // Against the version it now knows, the save goes through.
        assert!(log(dir.path(), "args.log").contains(" templates edit synthetic-retro --stdin\n"));
        let resent: serde_json::Value =
            serde_json::from_str(log(dir.path(), "stdin.log").lines().nth(1).unwrap()).unwrap();
        assert_eq!(resent["body"], "My synthetic draft, again.");
        assert_eq!(resent["baseline"]["body"], "Their synthetic text.");
        window
            .update(cx, |t, _, _| assert!(t.editing().is_none()))
            .unwrap();
    }

    #[gpui::test]
    fn a_late_save_never_closes_or_fills_a_newer_editor(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, _lib, _s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        templates::save_user(
            &data_dir,
            "synthetic-retro",
            "Synthetic retro",
            "",
            "List it.",
        )
        .unwrap();
        let window = cx.add_window({
            let app = app.clone();
            move |_, cx| TemplatesSettings::new(app, cx)
        });
        cx.run_until_parked();
        window
            .update(cx, |t, window, cx| {
                t.edit("synthetic-retro", window, cx);
                t.save(cx);
                // Cancelled while the save runs; a new draft is started.
                t.cancel_edit(cx);
                t.new_template(window, cx);
                type_body(t, "A newer synthetic draft.", window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |t, _, cx| {
                assert_eq!(t.editing(), Some(None), "the newer editor stays open");
                assert_eq!(editor_body(t, cx), "A newer synthetic draft.");
                assert!(t.editor_error().is_none() && t.editor_conflict().is_none());
                let (text, error) = t.notice().unwrap();
                assert!(!error && text.starts_with("Saved "), "{text}");
            })
            .unwrap();
    }

    /// Text typed into the editor while its own save runs stays: the editor
    /// closes only while its fields still hold what was sent, and the kept
    /// draft is from then on an edit of the version that save wrote.
    #[gpui::test]
    fn text_typed_during_its_save_stays_against_the_saved_version(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, _lib, _s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        templates::save_user(
            &data_dir,
            "synthetic-retro",
            "Synthetic retro",
            "",
            "List it.",
        )
        .unwrap();
        // The CLI's answer to the first save: the definition it wrote.
        let written = json!({"template": {
            "id": "synthetic-retro", "name": "Synthetic retro", "description": "",
            "body": "First synthetic draft.", "builtin": false, "overridden": false, "auto": false
        }});
        std::fs::write(dir.path().join("edit-reply.json"), written.to_string()).unwrap();
        let window = cx.add_window({
            let app = app.clone();
            move |_, cx| TemplatesSettings::new(app, cx)
        });
        cx.run_until_parked();
        window
            .update(cx, |t, window, cx| {
                t.edit("synthetic-retro", window, cx);
                type_body(t, "First synthetic draft.", window, cx);
                t.save(cx);
                // Typed on before the save answers.
                type_body(t, "Second synthetic draft.", window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |t, _, cx| {
                assert_eq!(
                    t.editing(),
                    Some(Some("synthetic-retro")),
                    "the draft stays"
                );
                assert_eq!(editor_body(t, cx), "Second synthetic draft.");
                assert!(t.editor_error().is_none() && t.editor_conflict().is_none());
                let (text, error) = t.notice().unwrap();
                assert!(!error && text.starts_with("Saved "), "{text}");
                t.save(cx);
            })
            .unwrap();
        cx.run_until_parked();
        let sent: Vec<serde_json::Value> = log(dir.path(), "stdin.log")
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0]["body"], "First synthetic draft.");
        assert_eq!(sent[0]["baseline"]["body"], "List it.");
        assert_eq!(sent[1]["body"], "Second synthetic draft.");
        assert_eq!(sent[1]["baseline"]["body"], "First synthetic draft.");
        window
            .update(cx, |t, _, _| {
                assert!(t.editing().is_none(), "unchanged since its own save");
            })
            .unwrap();
    }
}
