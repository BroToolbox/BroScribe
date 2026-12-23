use super::*;
use crate::i18n::{self, Key, Locale};
use broscribe_core::names;

// ---- people: editing ----

/// The edit form's text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PersonForm {
    pub name: String,
    /// Comma- or newline-separated.
    pub aliases: String,
    /// Separated by commas, semicolons, spaces or newlines.
    pub emails: String,
    pub company: String,
    pub role: String,
    pub notes: String,
}

impl PersonForm {
    /// The other names in the field. A `stored` name can contain a comma, for
    /// example from a directory: it stays whole while it is still there.
    fn aliases(&self, stored: &[String]) -> Vec<String> {
        let words = |text: &str| -> Vec<String> {
            let words = text.split([',', '\n']).map(|word| word.trim().to_owned());
            words.filter(|word| !word.is_empty()).collect()
        };
        let key = |words: &[String]| words.join(",").to_lowercase();
        let typed = words(&self.aliases);
        let mut rest = &typed[..];
        let mut out: Vec<String> = Vec::new();
        while let Some(first) = rest.first() {
            let starts_here = |name: &&String| {
                let name = words(name);
                let typed = rest.get(..name.len());
                !name.is_empty() && typed.is_some_and(|typed| key(typed) == key(&name))
            };
            // The longest one, but each only once while another fits.
            let fitting = stored.iter().filter(starts_here);
            let name = fitting.max_by_key(|name| (!out.contains(name), words(name).len()));
            let name = name.unwrap_or(first);
            let seen = |o: &String| o.to_lowercase() == name.to_lowercase();
            if !out.iter().any(seen) {
                out.push(name.clone());
            }
            rest = &rest[words(name).len()..];
        }
        out
    }

    fn emails(&self) -> Vec<String> {
        split_list(&self.emails, &[',', ';', ' ', '\t', '\n'])
    }

    fn validate(&self, before: Option<&Person>) -> std::result::Result<(), (PersonField, Key)> {
        if before.is_none_or(|person| person.name.trim() != self.name.trim()) {
            if self.name.trim().is_empty() {
                return Err((PersonField::Name, Key::PeopleEditNameEmpty));
            }
            names::validate_name(&self.name)
                .map_err(|_| (PersonField::Name, Key::PeopleEditNameInvalid))?;
        }
        for (field, text, original) in [
            (
                PersonField::Company,
                &self.company,
                before.and_then(|p| p.company.as_deref()),
            ),
            (
                PersonField::Role,
                &self.role,
                before.and_then(|p| p.role.as_deref()),
            ),
        ] {
            if text.trim() != original.unwrap_or_default().trim() {
                names::validate_optional_person_field(field.as_str(), Some(text))
                    .map_err(|_| (field, Key::PeopleEditFieldInvalid))?;
            }
        }
        Ok(())
    }

    fn into_new_person(self) -> std::result::Result<ops::NewPersonSpec, (PersonField, Key)> {
        self.validate(None)?;
        Ok(ops::NewPersonSpec {
            name: self.name.trim().to_owned(),
            aliases: self.aliases(&[]),
            emails: self.emails(),
            company: changed_value(&self.company, None),
            role: changed_value(&self.role, None),
            notes: self.notes,
        })
    }
}

/// Omission leaves a field alone. An explicit empty string clears its value.
fn changed_value(value: &str, before: Option<&str>) -> Option<String> {
    let value = value.trim();
    (value != before.unwrap_or_default().trim()).then(|| value.to_owned())
}

fn split_list(text: &str, separators: &[char]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in text.split(|c: char| separators.contains(&c)) {
        let item = item.trim();
        if !item.is_empty() && !out.iter().any(|o| o.to_lowercase() == item.to_lowercase()) {
            out.push(item.to_owned());
        }
    }
    out
}

fn diff_lists(before: &[String], after: &[String]) -> (Vec<String>, Vec<String>) {
    let has = |list: &[String], x: &str| list.iter().any(|y| y.to_lowercase() == x.to_lowercase());
    let add = after.iter().filter(|a| !has(before, a)).cloned().collect();
    let remove = before.iter().filter(|b| !has(after, b)).cloned().collect();
    (add, remove)
}

/// The user's changes from `baseline` (the person as read when the editor
/// opened) to `form`, fenced by the baseline's revision. Only fields the
/// user changed are sent, lists as additions and removals, so a field
/// changed elsewhere meanwhile is left alone, or refused (`stale_person`)
/// when the user changed it too: never overwritten.
pub fn edit_spec(
    baseline: &PersonState,
    form: &PersonForm,
) -> std::result::Result<PersonEditSpec, (PersonField, Key)> {
    form.validate(Some(&baseline.person))?;
    Ok(changes(baseline, form))
}

fn changes(baseline: &PersonState, form: &PersonForm) -> PersonEditSpec {
    let person = &baseline.person;
    // A name imported from a directory can contain a comma. Only interpret
    // separators in a field that the user actually edited.
    let (add_aliases, remove_aliases) = if form.aliases == person.aliases.join(", ") {
        Default::default()
    } else {
        diff_lists(&person.aliases, &form.aliases(&person.aliases))
    };
    let (add_emails, remove_emails) = if form.emails == person.emails.join(", ") {
        Default::default()
    } else {
        diff_lists(&person.emails, &form.emails())
    };
    PersonEditSpec {
        expected: Some(baseline.revision.clone()),
        name: changed_value(&form.name, Some(&person.name)),
        add_aliases,
        remove_aliases,
        add_emails,
        remove_emails,
        company: changed_value(&form.company, person.company.as_deref()),
        role: changed_value(&form.role, person.role.as_deref()),
        notes: (form.notes.trim_end() != baseline.notes.trim_end()).then(|| form.notes.clone()),
        ..PersonEditSpec::default()
    }
}

/// Every field an editor shows.
pub const EDIT_FIELDS: [PersonField; 6] = [
    PersonField::Name,
    PersonField::Aliases,
    PersonField::Emails,
    PersonField::Company,
    PersonField::Role,
    PersonField::Notes,
];

/// The fields whose persisted value differs between two reads.
pub fn changed_fields(before: &PersonRevision, after: &PersonRevision) -> Vec<PersonField> {
    EDIT_FIELDS
        .into_iter()
        .filter(|f| before.field(*f) != after.field(*f))
        .collect()
}

fn field_label(field: PersonField) -> Key {
    match field {
        PersonField::Name => Key::PeopleEditName,
        PersonField::Aliases => Key::PeopleEditAliases,
        PersonField::Emails => Key::PeopleEditEmails,
        PersonField::Company => Key::PeopleEditCompany,
        PersonField::Role => Key::PeopleEditRole,
        PersonField::Notes => Key::PeopleEditNotes,
    }
}

fn field_list(fields: &[PersonField], locale: Locale) -> String {
    let names = fields
        .iter()
        .map(|&field| i18n::t_in(locale, field_label(field)).to_lowercase())
        .collect::<Vec<_>>();
    match names.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, before)) => i18n::fmt_in(
            locale,
            Key::PeopleEditAnd,
            &[("before", &before.join(", ")), ("last", last)],
        ),
    }
}

/// The editor's notice about changes made elsewhere while it is open.
pub fn external_change_notice(fields: &[PersonField], locale: Locale) -> Option<String> {
    if fields.is_empty() {
        return None;
    }
    let mut subject = field_list(fields, locale);
    if locale == Locale::EnUs
        && let Some(first) = subject.get_mut(..1)
    {
        first.make_ascii_uppercase();
    }
    Some(i18n::fmt_in(
        locale,
        Key::PeopleEditExternal,
        &[("fields", &subject)],
    ))
}

/// Why a save was refused because the same fields changed elsewhere.
pub fn conflict_message(fields: &[PersonField], locale: Locale) -> String {
    i18n::fmt_in(
        locale,
        Key::PeopleEditConflict,
        &[("fields", &field_list(fields, locale))],
    )
}

/// `people edit <person> --spec-stdin`: the spec, notes included, goes on
/// stdin ([`spec_stdin`]), never in argv.
pub fn edit_args(person: &PersonId) -> Vec<OsString> {
    crate::views::settings::args(["people", "edit", person.as_str(), "--spec-stdin"])
}

pub fn spec_stdin(spec: &PersonEditSpec) -> Vec<u8> {
    serde_json::to_vec(spec).expect("a person edit serializes")
}

/// `people undo-edit <person> --undo-id <id>` (the ID is opaque, not data).
pub fn undo_args(person: &PersonId, undo_id: &str) -> Vec<OsString> {
    crate::views::settings::args(["people", "undo-edit", person.as_str(), "--undo-id", undo_id])
}

/// Why a person edit was not saved.
#[derive(Clone, Debug, PartialEq)]
pub enum SaveRefusal {
    /// Fields the user changed were changed elsewhere too; nothing was written.
    Conflict(Vec<PersonField>),
    /// The person was forgotten or deleted meanwhile; nothing is re-created.
    Gone,
    /// Keep the cause until the editor displays it in the active locale.
    Failed(CliError),
    AddFailed(CliError),
}

fn edit_failure(heading: Key, error: &CliError, cx: &App) -> String {
    failure_text(
        i18n::t(heading, cx),
        &error.user_text_in(i18n::locale(cx)),
        "",
    )
}

impl SaveRefusal {
    pub fn message(&self, cx: &App) -> String {
        match self {
            SaveRefusal::Conflict(fields) => conflict_message(fields, i18n::locale(cx)),
            SaveRefusal::Gone => i18n::t(Key::PeopleEditGone, cx).to_owned(),
            SaveRefusal::Failed(error) => edit_failure(Key::PeopleEditSaveFailed, error, cx),
            SaveRefusal::AddFailed(error) => edit_failure(Key::PeopleEditAddFailed, error, cx),
        }
    }
}

/// Saves `spec` on `person` through `broscribe people edit --spec-stdin`
/// and returns the edit's Undo ID (`None` when nothing changed). A
/// `stale_person` refusal is explained by the fields of `spec` whose
/// persisted value no longer matches `spec.expected` (blocking: background
/// executor only).
fn save_person_edit(
    cli: &CliRunner,
    lib: &Library,
    person: &PersonId,
    spec: &PersonEditSpec,
) -> std::result::Result<Option<String>, SaveRefusal> {
    match cli.run_blocking_stdin(&edit_args(person), ChildKind::Command, spec_stdin(spec)) {
        Ok(out) => Ok(out["undo_id"].as_str().map(str::to_owned)),
        Err(e) => Err(match e.code.as_str() {
            "not_found" => SaveRefusal::Gone,
            "stale_person" => match ops::person_state(lib, person) {
                Err(Error::NotFound(_)) => SaveRefusal::Gone,
                now => {
                    let addressed = spec.fields();
                    let mut fields: Vec<PersonField> = match (&spec.expected, now) {
                        (Some(expected), Ok(now)) => changed_fields(expected, &now.revision)
                            .into_iter()
                            .filter(|f| addressed.contains(f))
                            .collect(),
                        _ => Vec::new(),
                    };
                    if fields.is_empty() {
                        fields = addressed.into_iter().collect();
                    }
                    SaveRefusal::Conflict(fields)
                }
            },
            _ => SaveRefusal::Failed(e),
        }),
    }
}

/// What a refused Undo tells the user: by its code, else why in words.
pub fn undo_refusal(error: &CliError, cx: &App) -> String {
    let key = match error.code.as_str() {
        "stale_person" => Key::PeopleEditUndoStale,
        "undo_unavailable" => Key::PeopleEditUndoExpired,
        "not_found" => Key::PeopleEditUndoGone,
        _ => return edit_failure(Key::PeopleEditUndoFailed, error, cx),
    };
    i18n::t(key, cx).to_owned()
}

/// Undoes the edit `undo_id` of `person` (blocking: background executor only).
fn undo_person_edit(
    cli: &CliRunner,
    person: &PersonId,
    undo_id: &str,
) -> std::result::Result<(), CliError> {
    cli.run_blocking(&undo_args(person, undo_id), ChildKind::Command)
        .map(|_| ())
}

pub(super) struct Editor {
    /// Distinguishes this editor from later ones; a save's completion only
    /// touches the editor (and person) it was started from.
    pub(super) generation: u64,
    /// The person as read when editing started (values and revision);
    /// reloads never move it, and saves are fenced by its revision.
    pub(super) baseline: Option<PersonState>,
    /// Fields the latest read found changed elsewhere since `baseline`.
    pub(super) external: Vec<PersonField>,
    pub(super) merged: bool,
    pub(super) name: Entity<InputState>,
    pub(super) aliases: Entity<InputState>,
    pub(super) emails: Entity<InputState>,
    pub(super) company: Entity<InputState>,
    pub(super) role: Entity<InputState>,
    pub(super) notes: Entity<TextareaState>,
    pub(super) saving: bool,
    validation_error: Option<(PersonField, Key)>,
    pub(super) last_field: FocusHandle,
    pub(super) _subscriptions: Vec<Subscription>,
    pub(super) error: Option<SaveRefusal>,
}

impl Editor {
    fn saving_name(&self, cx: &App) -> PersonLabel {
        let value = self.name.read(cx).value();
        let name = value.trim();
        if name.is_empty()
            && let Some(before) = &self.baseline
        {
            return person_label(&before.person);
        }
        PersonLabel::Name(name.to_owned())
    }

    pub(super) fn form(&self, cx: &App) -> PersonForm {
        PersonForm {
            name: self.name.read(cx).value().to_string(),
            aliases: self.aliases.read(cx).value().to_string(),
            emails: self.emails.read(cx).value().to_string(),
            company: self.company.read(cx).value().to_string(),
            role: self.role.read(cx).value().to_string(),
            notes: self.notes.read(cx).value().to_string(),
        }
    }

    pub(super) fn dirty_fields(&self, cx: &App) -> Vec<PersonField> {
        let form = self.form(cx);
        if let Some(baseline) = &self.baseline {
            return changes(baseline, &form).fields().into_iter().collect();
        }
        // A new person only becomes a draft worth keeping once named.
        if form.name.trim().is_empty() {
            return Vec::new();
        }
        [
            (PersonField::Name, form.name),
            (PersonField::Aliases, form.aliases),
            (PersonField::Emails, form.emails),
            (PersonField::Company, form.company),
            (PersonField::Role, form.role),
            (PersonField::Notes, form.notes),
        ]
        .into_iter()
        .filter_map(|(field, text)| (!text.trim().is_empty()).then_some(field))
        .collect()
    }
}

impl PeopleView {
    // ---- editing ----

    pub(super) fn start_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.detail.as_ref().filter(|_| self.editor.is_none()) else {
            return;
        };
        let person = &detail.person;
        if self.forgetting.contains(&person.id) {
            return;
        }
        let baseline = PersonState {
            person: person.clone(),
            notes: detail.notes.clone(),
            revision: detail.revision.clone(),
        };
        self.open_editor(Some(baseline), window, cx);
    }

    pub(super) fn adding_person(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|editor| editor.baseline.is_none())
    }

    pub(super) fn start_add(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.is_some() {
            return;
        }
        // The new draft has no route ID, even when opened from a highlighted row.
        self.clear_selection(cx);
        cx.emit(OpenedFromList);
        self.single_detail = true;
        self.open_editor(None, window, cx);
    }

    pub(super) fn open_editor(
        &mut self,
        baseline: Option<PersonState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let person = baseline.as_ref().map(|state| &state.person);
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::PeopleEditFullName, cx))
                .default_value(person.map(|p| p.name.clone()).unwrap_or_default())
        });
        let emails = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::PeopleEditEmailExample, cx))
                .default_value(person.map(|p| p.emails.join(", ")).unwrap_or_default())
        });
        let company = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(person.and_then(|p| p.company.clone()).unwrap_or_default())
        });
        let role = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(person.and_then(|p| p.role.clone()).unwrap_or_default())
        });
        let aliases = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(i18n::t(Key::PeopleEditAliasExamples, cx))
                .default_value(person.map(|p| p.aliases.join(", ")).unwrap_or_default())
        });
        let notes = cx.new(|cx| {
            TextareaState::new(window, cx).default_value(
                baseline
                    .as_ref()
                    .map(|b| b.notes.clone())
                    .unwrap_or_default(),
            )
        });
        name.update(cx, |input, cx| input.focus(window, cx));
        self.confirm = None;
        self.message = None;
        self.record_after_forget = false;
        self.undo = None;
        self.identity_undo = None;
        self.action_outcome = None;
        self.editor_generation += 1;
        let mut subscriptions: Vec<_> = [&name, &emails, &company, &role, &aliases]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.save_edit(cx);
                    }
                })
            })
            .collect();
        let name_focus = name.focus_handle(cx);
        for focus in [
            name_focus.clone(),
            emails.focus_handle(cx),
            company.focus_handle(cx),
            role.focus_handle(cx),
            aliases.focus_handle(cx),
            notes.focus_handle(cx),
        ] {
            let handle = focus.clone();
            subscriptions.push(cx.on_focus(&focus, window, move |this, _, _| {
                if let Some(editor) = &mut this.editor {
                    editor.last_field = handle.clone();
                }
            }));
        }
        let focus = name_focus.clone();
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        self.editor = Some(Editor {
            generation: self.editor_generation,
            baseline,
            external: Vec::new(),
            merged: false,
            name,
            aliases,
            emails,
            company,
            role,
            notes,
            saving: false,
            validation_error: None,
            last_field: name_focus,
            _subscriptions: subscriptions,
            error: None,
        });
        cx.notify();
    }

    pub(super) fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.as_ref().is_some_and(|editor| !editor.saving) {
            let adding = self.adding_person();
            self.pending_selection = None;
            if self.editor.as_ref().is_some_and(|editor| editor.merged) {
                self.show_list(ListReturn::Back, window, cx);
                return;
            }
            self.editor = None;
            let focus = if adding {
                self.single_detail = false;
                self.add_focus.clone()
            } else {
                self.edit_focus.clone()
            };
            window.on_next_frame(move |window, cx| focus.focus(window, cx));
            cx.notify();
        }
    }

    pub(super) fn dismiss_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.pending_selection.is_some() {
            self.resolve_selection(false, window, cx);
        } else {
            self.cancel_edit(window, cx);
        }
        cx.stop_propagation();
    }

    pub(super) fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            return;
        };
        if editor.saving || editor.merged || self.pending_selection.is_some() {
            return;
        }
        let form = editor.form(cx);
        // The user's changes from what they started editing, never from a
        // reload meanwhile (that would revert changes made elsewhere).
        let Some(baseline) = editor.baseline.clone() else {
            self.save_new_person(form, cx);
            return;
        };
        let spec = match edit_spec(&baseline, &form) {
            Ok(spec) => spec,
            Err(error) => {
                if let Some(editor) = self.editor.as_mut() {
                    editor.validation_error = Some(error);
                    editor.error = None;
                }
                cx.notify();
                return;
            }
        };
        if spec.fields().is_empty() {
            self.editor = None;
            cx.notify();
            return;
        }
        let cli = self.state.read(cx).cli().clone();
        let lib = self.state.read(cx).library().clone();
        let saved_name = editor.saving_name(cx);
        let generation = editor.generation;
        if let Some(editor) = self.editor.as_mut() {
            editor.saving = true;
            editor.validation_error = None;
            editor.error = None;
        }
        cx.notify();
        let person = baseline.person.id;
        let task = cx.background_executor().spawn({
            let person = person.clone();
            async move { save_person_edit(&cli, &lib, &person, &spec) }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                view.finish_save(&person, generation, saved_name, result, cx)
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn save_new_person(&mut self, form: PersonForm, cx: &mut Context<Self>) {
        let Some(editor) = self
            .editor
            .as_mut()
            .filter(|editor| editor.baseline.is_none())
        else {
            return;
        };
        let spec = match form.into_new_person() {
            Ok(spec) => spec,
            Err(error) => {
                editor.validation_error = Some(error);
                editor.error = None;
                cx.notify();
                return;
            }
        };
        let cli = self.state.read(cx).cli().clone();
        let generation = editor.generation;
        editor.saving = true;
        editor.validation_error = None;
        editor.error = None;
        let task = cli.run_with_stdin(
            crate::views::settings::args(["people", "add", "--spec-stdin"]),
            ChildKind::Command,
            serde_json::to_vec(&spec).expect("the person spec is serializable"),
            cx.background_executor(),
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await.and_then(|v| {
                serde_json::from_value::<Person>(v["person"].clone()).map_err(|_| {
                    CliError::new("bad_output", "The CLI did not return the saved person.")
                })
            });
            this.update(cx, |view, cx| {
                let current = view
                    .editor
                    .as_ref()
                    .is_some_and(|e| e.generation == generation && e.baseline.is_none());
                match result {
                    Ok(person) => {
                        if current {
                            view.select(person.id, cx);
                            view.message = Some(PeopleMessage::Added(person.name));
                            view.message_kind = StatusKind::Done;
                        }
                        view.state.update(cx, |state, cx| {
                            state.library_changed(
                                &crate::watch::Changes {
                                    people: true,
                                    ..Default::default()
                                },
                                cx,
                            )
                        });
                        view.reload(cx);
                    }
                    Err(error) if current => {
                        if let Some(editor) = &mut view.editor {
                            editor.saving = false;
                            editor.error = Some(SaveRefusal::AddFailed(error));
                        }
                    }
                    Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// A save of `person` from editor `generation` finished. Only that editor,
    /// still open for that person, is closed or shown the refusal; another
    /// person's (or a newer) editor and its unsaved changes are left alone.
    pub(super) fn finish_save(
        &mut self,
        person: &PersonId,
        generation: u64,
        saved_name: PersonLabel,
        result: std::result::Result<Option<String>, SaveRefusal>,
        cx: &mut Context<Self>,
    ) {
        let current = self.selected.as_ref() == Some(person)
            && self
                .editor
                .as_ref()
                .is_some_and(|e| e.generation == generation);
        match result {
            Ok(undo_id) => {
                if current {
                    self.editor = None;
                    self.message = Some(PeopleMessage::Saved(saved_name));
                    self.message_kind = StatusKind::Done;
                    if let Some(undo_id) = undo_id {
                        self.drop_undo_offers();
                        self.undo = Some(Self::offer_undo(person.clone(), undo_id, cx));
                    }
                }
                self.reload(cx);
            }
            Err(refusal) => {
                if current && let Some(editor) = self.editor.as_mut() {
                    editor.saving = false;
                    if let SaveRefusal::Conflict(fields) = &refusal {
                        for field in fields {
                            if !editor.external.contains(field) {
                                editor.external.push(*field);
                            }
                        }
                    }
                    editor.error = Some(refusal);
                }
            }
        }
        cx.notify();
    }

    /// Offers Undo for the edit `undo_id` for [`UNDO_WINDOW`].
    pub(super) fn offer_undo(
        person: PersonId,
        undo_id: String,
        cx: &mut Context<Self>,
    ) -> PersonUndo {
        let expiry = cx.spawn({
            let undo_id = undo_id.clone();
            async move |this, cx| {
                cx.background_executor().timer(UNDO_WINDOW).await;
                this.update(cx, |view, cx| {
                    view.expire_undo(&undo_id, cx);
                })
                .ok();
            }
        });
        PersonUndo {
            person,
            undo_id,
            running: false,
            expiry,
        }
    }

    pub(super) fn expire_undo(&mut self, undo_id: &str, cx: &mut Context<Self>) {
        // A newer change can have ended the offer before its time.
        if self
            .undo
            .as_ref()
            .is_some_and(|undo| undo.undo_id != undo_id || undo.running)
        {
            return;
        }
        if matches!(self.message, Some(PeopleMessage::Saved(_))) {
            self.message = None;
        }
        self.undo = None;
        cx.notify();
    }

    /// Restores the values the last saved edit replaced, through `people
    /// undo-edit`; core refuses once those fields changed again or the
    /// person was forgotten, and never touches voice evidence.
    pub(super) fn undo_edit(&mut self, cx: &mut Context<Self>) {
        if self.identity_busy() {
            return;
        }
        let Some(undo) = self.undo.as_mut() else {
            return;
        };
        if undo.running {
            return;
        }
        undo.running = true;
        let person = undo.person.clone();
        let undo_id = undo.undo_id.clone();
        let cli = self.state.read(cx).cli().clone();
        let task = cx.background_executor().spawn({
            let person = person.clone();
            let undo_id = undo_id.clone();
            async move { undo_person_edit(&cli, &person, &undo_id) }
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |view, cx| {
                view.finish_undo(&person, &undo_id, result, cx)
            })
            .ok();
        })
        .detach();
    }

    /// The Undo `undo_id` of `person` finished. Its offer ends, unless it
    /// failed and can be tried again. The outcome shows only while that person
    /// is still shown.
    pub(super) fn finish_undo(
        &mut self,
        person: &PersonId,
        undo_id: &str,
        result: std::result::Result<(), CliError>,
        cx: &mut Context<Self>,
    ) {
        let current = self
            .undo
            .as_ref()
            .is_some_and(|undo| undo.undo_id == undo_id && &undo.person == person);
        if current {
            let retry = result.as_ref().is_err_and(|error| {
                // Core refuses these for good.
                !matches!(
                    error.code.as_str(),
                    "stale_person" | "undo_unavailable" | "not_found"
                )
            });
            // With its full time: the first timer can have run out meanwhile.
            self.undo = retry.then(|| Self::offer_undo(person.clone(), undo_id.to_owned(), cx));
        }
        let restored = result.is_ok();
        let stale = matches!(&result, Err(e) if e.code == "stale_person");
        if current && self.selected.as_ref() == Some(person) {
            self.message_kind = if restored {
                StatusKind::Done
            } else {
                StatusKind::Failed
            };
            self.message = Some(match result {
                Ok(()) => Key::PeopleEditUndone.into(),
                Err(error) => PeopleMessage::UndoFailed(error),
            });
        }
        if restored || stale {
            self.reload(cx);
        }
        cx.notify();
    }

    pub(super) fn render_editor(&self, cx: &Context<Self>) -> impl IntoElement {
        let Some(editor) = &self.editor else {
            return div().into_any_element();
        };
        let enabled = !editor.saving && self.pending_selection.is_none();
        let can_save = enabled && !editor.merged;
        let row = || {
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_start()
                .gap(kit::SPACE_3)
        };
        let input = |field: PersonField,
                     label_id: &'static str,
                     state: &Entity<InputState>,
                     help_id: Option<&'static str>| {
            kit::field(
                label_id,
                i18n::t(field_label(field), cx),
                help_id.map(|id| (id.into(), i18n::t(Key::PeopleEditSeparate, cx).into())),
                |label| Input::new(state).aria_label(label).disabled(!enabled),
                cx,
            )
            .flex_grow(1.)
            .flex_basis(gpui::rems(13.75))
            .min_w_0()
            .children(
                editor
                    .validation_error
                    .filter(|(target, _)| *target == field)
                    .map(|(_, key)| {
                        let limit = names::NAME_MAX_CHARS.to_string();
                        let message = match key {
                            Key::PeopleEditNameEmpty => i18n::t(key, cx).to_owned(),
                            Key::PeopleEditNameInvalid => i18n::fmt(key, &[("limit", &limit)], cx),
                            _ => i18n::fmt(
                                key,
                                &[
                                    ("field", i18n::t(field_label(field), cx)),
                                    ("limit", &limit),
                                ],
                                cx,
                            ),
                        };
                        kit::status_line(
                            SharedString::from(format!("person-{}-error", field.as_str())),
                            StatusKind::Failed,
                            message,
                            cx,
                        )
                    }),
            )
        };
        let actions = kit::confirm_actions(
            button(
                "person-cancel-edit",
                i18n::t(Key::CommonCancel, cx),
                enabled,
                cx,
                |this: &mut Self, window, cx| this.cancel_edit(window, cx),
            )
            .outline(),
            button(
                "person-save",
                i18n::t(
                    if editor.saving {
                        Key::PeopleEditSaving
                    } else {
                        Key::PeopleEditSave
                    },
                    cx,
                ),
                can_save,
                cx,
                |this: &mut Self, _, cx| this.save_edit(cx),
            )
            .map(|button| kit::primary(button, !can_save, cx)),
            cx,
        );
        div()
            .id("person-editor")
            .debug_selector(|| "person-editor".into())
            .role(Role::Form)
            .aria_label(i18n::t(
                if editor.baseline.is_some() {
                    Key::PeopleEditEdit
                } else {
                    Key::PeopleEditAdd
                },
                cx,
            ))
            .key_context("PersonEditor")
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(kit::SPACE_3)
            .on_action(cx.listener(|this, _: &SavePerson, _, cx| {
                this.save_edit(cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &CancelPersonEdit, window, cx| {
                this.dismiss_editor(window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &gpui::base::actions::Cancel, window, cx| {
                    this.dismiss_editor(window, cx);
                }),
            )
            .child(
                row()
                    .child(input(
                        PersonField::Name,
                        "person-name-label",
                        &editor.name,
                        None,
                    ))
                    .child(input(
                        PersonField::Emails,
                        "person-emails-label",
                        &editor.emails,
                        Some("person-emails-help"),
                    )),
            )
            .child(
                row()
                    .child(input(
                        PersonField::Company,
                        "person-company-label",
                        &editor.company,
                        None,
                    ))
                    .child(input(
                        PersonField::Role,
                        "person-role-label",
                        &editor.role,
                        None,
                    )),
            )
            .child(row().child(input(
                PersonField::Aliases,
                "person-aliases-label",
                &editor.aliases,
                Some("person-aliases-help"),
            )))
            .child(kit::field(
                "person-notes-label",
                i18n::t(Key::PeopleEditNotes, cx),
                None,
                |label| {
                    Textarea::new(&editor.notes)
                        .h(gpui::rems(5.5))
                        .aria_label(label)
                        .disabled(!enabled)
                },
                cx,
            ))
            .when(editor.merged, |pane| {
                pane.child(kit::status_line(
                    "person-edit-merged",
                    StatusKind::Attention,
                    i18n::t(Key::PeopleEditMerged, cx),
                    cx,
                ))
            })
            .children(
                external_change_notice(&editor.external, i18n::locale(cx)).map(|notice| {
                    kit::status_line("person-edit-external", StatusKind::Attention, notice, cx)
                }),
            )
            .child(kit::focus_target(actions))
            .when(editor.saving, |form| {
                form.child(kit::status_line(
                    "person-save-status",
                    StatusKind::Pending,
                    i18n::fmt(
                        Key::PeopleEditSavingPerson,
                        &[("name", editor.saving_name(cx).text_in(i18n::locale(cx)))],
                        cx,
                    ),
                    cx,
                ))
            })
            .children(editor.error.as_ref().map(|refusal| {
                kit::status_line(
                    "person-edit-error",
                    StatusKind::Failed,
                    refusal.message(cx),
                    cx,
                )
            }))
            .when(self.pending_selection.is_some(), |form| {
                let words = editor.baseline.as_ref().map_or_else(
                    || i18n::t(Key::PeopleEditDiscardNew, cx).to_owned(),
                    |baseline| {
                        i18n::fmt(
                            Key::PeopleEditDiscardEdits,
                            &[("name", &display_name(&baseline.person, cx))],
                            cx,
                        )
                    },
                );
                let fields = field_list(&editor.dirty_fields(cx), i18n::locale(cx));
                form.child(kit::focus_context(
                    div()
                        .id("person-discard")
                        .debug_selector(|| "person-discard".into())
                        .role(Role::AlertDialog)
                        .aria_label(words.clone())
                        .child(
                            kit::confirm_box(kit::ConfirmTone::Warning, cx)
                                .child(heading("person-discard-heading", words))
                                .child(text_line(
                                    "person-discard-fields",
                                    Role::Label,
                                    i18n::fmt(Key::PeopleEditUnsaved, &[("fields", &fields)], cx),
                                ))
                                .child(kit::focus_target(kit::confirm_actions(
                                    button(
                                        "person-keep-editing",
                                        i18n::t(Key::PeopleEditKeep, cx),
                                        true,
                                        cx,
                                        |this: &mut Self, window, cx| {
                                            this.resolve_selection(false, window, cx)
                                        },
                                    )
                                    .key_context("PersonDiscard")
                                    .on_action(cx.listener(
                                        |this, _: &KeepEditingPerson, window, cx| {
                                            this.resolve_selection(false, window, cx);
                                            cx.stop_propagation();
                                        },
                                    ))
                                    .track_focus(&self.discard_focus)
                                    .map(|button| kit::primary(button, false, cx)),
                                    button(
                                        "person-discard-changes",
                                        i18n::t(Key::PeopleEditDiscard, cx),
                                        true,
                                        cx,
                                        |this: &mut Self, window, cx| {
                                            this.resolve_selection(true, window, cx)
                                        },
                                    )
                                    .outline(),
                                    cx,
                                ))),
                        ),
                ))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_contact_splits_aliases_and_addresses_and_validates_the_optional_details() {
        let mut form = PersonForm {
            name: "  Ana Lima  ".into(),
            aliases: "Ana, ANa, Ana L.".into(),
            emails: "ana@example.org; lima@example.org".into(),
            company: "  Example Co ".into(),
            role: "Lead\nDesigner".into(),
            notes: "Prefers mornings.".into(),
        };
        assert_eq!(
            form.clone().into_new_person().unwrap_err().0,
            PersonField::Role
        );
        form.role = " Lead ".into();
        let spec = form.into_new_person().unwrap();
        assert_eq!(spec.name, "Ana Lima");
        assert_eq!(spec.aliases, ["Ana", "Ana L."]);
        assert_eq!(spec.emails, ["ana@example.org", "lima@example.org"]);
        assert_eq!(spec.company.as_deref(), Some("Example Co"));
        assert_eq!(spec.role.as_deref(), Some("Lead"));
        assert_eq!(spec.notes, "Prefers mornings.");
    }
}
