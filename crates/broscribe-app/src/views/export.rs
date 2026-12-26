//! The meeting view's Export… form (design §4 meeting view, §6): which
//! sections (transcript, summary, decisions, action items, each template
//! result), timestamps on or off, and the format (Markdown, plain text,
//! JSON or SRT), and for Markdown and SRT the transcript's language: the
//! original or a saved translation. A section the meeting does not have is
//! shown disabled; a stale one is marked, and the export marks it too. When
//! lines changed after the translation, the form says how many and does not
//! export. Export asks for a file with the
//! native save dialog and runs `broscribe export <m> --include … --format …
//! [--no-timestamps] --spec-stdin` with `{"out": <path>}` on stdin, so the
//! chosen path (often the meeting's title) never reaches argv; the CLI
//! writes it atomically with mode 0600 (it holds a transcript). The CLI
//! renders; the app never assembles the text itself.
//!
//! Mounting: [`crate::views::meeting::MeetingView`] creates the form when
//! Export… is pressed and presents it as a modal dialog.

use crate::ui::kit::{StatusKind, button, status_line};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::ui::kit::Button;
use crate::ui::kit::Checkbox;
use broscribe_core::MeetingId;
use broscribe_core::config::Config;
use broscribe_core::export::{
    ExportFormat, ExportSection, available_sections, exports_translation, outside_library_parent,
};
use broscribe_core::ops;
use broscribe_core::schema::Meeting;
use broscribe_core::translation::View;
use broscribe_platform::paths::{AppPaths, FileActions, SavePath};
use broscribe_platform_native::NativePlatform;
use gpui::component::{ActiveTheme as _, Disableable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, EventEmitter, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    Role, StatefulInteractiveElement as _, Styled as _, Task, Window, div,
};

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::jobs::{ChildKind, CliError, failure_text};
use crate::state::AppState;
use crate::ui::format::language_display_name_in;
use crate::ui::select::{OptionItem, Picker};
use crate::ui::text_line;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};

/// One section the form offers.
#[derive(Clone, Debug, PartialEq)]
pub struct SectionChoice {
    pub section: ExportSection,
    label: SectionLabel,
    /// The meeting has it (absent ones are shown disabled).
    pub available: bool,
    /// It predates transcript or name changes.
    pub stale: bool,
    pub checked: bool,
    /// Opt-in Saved Notes row (`notes_body`); false for timed bookmarks/notes
    /// and every other section.
    pub saved_notes_only: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum SectionLabel {
    BuiltIn(Key),
    Template(String),
}

impl SectionChoice {
    pub fn label_in(&self, locale: Locale) -> &str {
        match &self.label {
            SectionLabel::BuiltIn(key) => i18n::t_in(locale, *key),
            SectionLabel::Template(name) => name,
        }
    }

    fn caption_in(&self, locale: Locale) -> String {
        let label = self.label_in(locale);
        // Saved notes are listed only when there are some: turned off, they changed.
        let key = if !self.available && !self.saved_notes_only {
            Key::ExportUnavailable
        } else if self.stale {
            Key::ExportStale
        } else {
            return label.to_owned();
        };
        i18n::fmt_in(locale, key, &[("section", label)])
    }
}

/// Optional per-notes-subset overrides passed on stdin via `export --spec-stdin`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ExportNotesOptions {
    pub include_saved_notes: Option<bool>,
    pub include_timed_notes: Option<bool>,
    /// The Saved Notes the user agreed to include; the CLI refuses others.
    pub saved_notes_revision: Option<String>,
}

/// The sections of `meeting`: transcript, summary, decisions, action items,
/// bookmarks/notes, optional unchecked Saved notes (when `notes_body` is set),
/// then each template result.
pub fn section_choices(meeting: &Meeting) -> Vec<SectionChoice> {
    let available = available_sections(meeting);
    let staleness = ops::Staleness::new(meeting);
    let enrichment_stale = staleness.enrichment();
    let mut out: Vec<SectionChoice> = [
        (
            ExportSection::Transcript,
            Key::ShortcutsGroupTranscript,
            false,
        ),
        (
            ExportSection::Summary,
            Key::MeetingAboutSummary,
            enrichment_stale,
        ),
        (
            ExportSection::Decisions,
            Key::ActionsDecisions,
            enrichment_stale,
        ),
        (
            ExportSection::Actions,
            Key::MeetingAboutActions,
            enrichment_stale,
        ),
    ]
    .into_iter()
    .map(|(section, label, stale)| {
        let has = available.contains(&section);
        SectionChoice {
            section,
            label: SectionLabel::BuiltIn(label),
            available: has,
            stale: has && stale,
            checked: has,
            saved_notes_only: false,
        }
    })
    .collect();
    let has_timed_notes = !meeting.bookmarks.is_empty() || !meeting.notes.is_empty();
    out.push(SectionChoice {
        section: ExportSection::Notes,
        label: SectionLabel::BuiltIn(Key::MeetingAboutTimeline),
        available: has_timed_notes,
        stale: false,
        checked: has_timed_notes,
        saved_notes_only: false,
    });
    if meeting.notes_body.is_some() {
        out.push(SectionChoice {
            section: ExportSection::Notes,
            label: SectionLabel::BuiltIn(Key::ExportSavedNotes),
            available: true,
            stale: false,
            checked: false,
            saved_notes_only: true,
        });
    }
    for result in &meeting.template_results {
        let section = ExportSection::Template(result.template_id.clone());
        let has = available.contains(&section);
        out.push(SectionChoice {
            section,
            label: SectionLabel::Template(result.template_name.clone()),
            available: has,
            stale: has && staleness.is_stale(result),
            checked: has,
            saved_notes_only: false,
        });
    }
    out
}

/// `export <meeting> --include a,b,… --format md|txt|json|srt [--no-timestamps]
/// --spec-stdin` (the runner adds `--library <lib> --json`); the
/// destination goes on stdin ([`export_spec_with_notes`]), never in argv.
pub fn export_args(
    meeting: &MeetingId,
    sections: &[ExportSection],
    format: ExportFormat,
    timestamps: bool,
) -> Vec<OsString> {
    let include = sections
        .iter()
        .map(ExportSection::name)
        .collect::<Vec<_>>()
        .join(",");
    let mut args = super::settings::args([
        "export",
        meeting.as_str(),
        "--include",
        &include,
        "--format",
        format.extension(),
    ]);
    if !timestamps {
        args.push("--no-timestamps".into());
    }
    args.push("--spec-stdin".into());
    args
}

#[derive(serde::Serialize)]
struct ExportSpecPayload<'a> {
    out: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_saved_notes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_timed_notes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved_notes_revision: Option<String>,
}

/// The stdin of [`export_args`]: `{"out": <path>, ...}`. A path that is not
/// UTF-8 cannot travel in the JSON spec and is refused.
pub(crate) fn export_spec_with_notes(
    out: &Path,
    notes: ExportNotesOptions,
) -> std::result::Result<Vec<u8>, String> {
    let out = out
        .to_str()
        .ok_or_else(|| crate::jobs::unsendable_path(out, "used"))?;
    Ok(serde_json::to_vec(&ExportSpecPayload {
        out,
        include_saved_notes: notes.include_saved_notes,
        include_timed_notes: notes.include_timed_notes,
        saved_notes_revision: notes.saved_notes_revision,
    })
    .expect("a spec serializes"))
}

/// Store the cause so an open form can relabel a failure after a language change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportError {
    SaveDialog,
    NoFolder,
    OutsideLibrary,
    InvalidName,
    NotesChanged,
    Command(CliError),
}

impl ExportError {
    pub(super) fn message_in(&self, locale: Locale) -> String {
        let text = |key| i18n::t_in(locale, key);
        let cause = match self {
            Self::SaveDialog => text(Key::ExportSaveDialog),
            Self::NoFolder => text(Key::ExportNoFolder),
            Self::OutsideLibrary => text(Key::ExportOutsideLibrary),
            Self::InvalidName => text(Key::ExportInvalidName),
            Self::NotesChanged => text(Key::ExportNotesChanged),
            Self::Command(error) => {
                return failure_text(
                    text(Key::ExportFailed),
                    &error.user_text_in(locale),
                    text(Key::ExportRetry),
                );
            }
        };
        failure_text(text(Key::ExportFailed), cause, "")
    }
}

#[cfg(test)]
pub fn export_failure(error: &CliError) -> String {
    ExportError::Command(error.clone()).message_in(Locale::EnUs)
}

/// Starts the export of `sections` of `meeting` to `out` through the CLI
/// (destination on stdin); `Err` when `out` cannot travel in the spec.
pub fn run_export(
    state: &AppState,
    meeting: &MeetingId,
    sections: &[ExportSection],
    format: ExportFormat,
    timestamps: bool,
    out: &Path,
    cx: &gpui::App,
) -> std::result::Result<Task<std::result::Result<serde_json::Value, CliError>>, ExportError> {
    run_export_with_notes(
        state,
        meeting,
        sections,
        format,
        timestamps,
        None,
        ExportNotesOptions::default(),
        out,
        cx,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_export_with_notes(
    state: &AppState,
    meeting: &MeetingId,
    sections: &[ExportSection],
    format: ExportFormat,
    timestamps: bool,
    translation: Option<&str>,
    notes: ExportNotesOptions,
    out: &Path,
    cx: &gpui::App,
) -> std::result::Result<Task<std::result::Result<serde_json::Value, CliError>>, ExportError> {
    if outside_library_parent(state.library().root(), out).is_none() {
        return Err(ExportError::OutsideLibrary);
    }
    let spec = export_spec_with_notes(out, notes).map_err(|_| ExportError::InvalidName)?;
    let mut args = export_args(meeting, sections, format, timestamps);
    if let Some(language) = translation {
        args.push("--translation".into());
        args.push(language.into());
    }
    Ok(state
        .cli()
        .run_with_stdin(args, ChildKind::Command, spec, cx.background_executor()))
}

/// The file name the save dialog suggests: the meeting's title (or ID)
/// without path separators, with the format's extension.
pub fn suggested_file_name(meeting: &Meeting, format: ExportFormat) -> String {
    let base = meeting
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(meeting.id.as_str());
    export_file_name(base, format)
}

pub(super) fn export_file_name_ext(base: &str, ext: &str) -> String {
    let base: String = base
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*' => '-',
            c if c.is_control() => '-',
            c => c,
        })
        .collect();
    format!("{base}.{ext}")
}

pub(super) fn export_file_name(base: &str, format: ExportFormat) -> String {
    export_file_name_ext(base, format.extension())
}

fn save_dir(library: &Path, last_dir: Option<&Path>, paths: &dyn AppPaths) -> Option<PathBuf> {
    let library = library.canonicalize().ok()?;
    let accept = |path: &Path| {
        if !path.is_dir() {
            return None;
        }
        let canon = path.canonicalize().ok()?;
        (canon.is_dir() && !canon.starts_with(&library)).then_some(canon)
    };
    if let Some(dir) = last_dir.and_then(accept) {
        return Some(dir);
    }
    if let Some(dir) = accept(&paths.documents_dir()) {
        return Some(dir);
    }
    if let Some(dir) = library.parent().and_then(accept) {
        return Some(dir);
    }
    accept(&std::env::temp_dir())
}

struct GpuiFileActions;

impl FileActions<App> for GpuiFileActions {
    fn choose_save_path(&self, cx: &App, dir: &Path, name: &str) -> SavePath {
        let picked = cx.prompt_for_new_path(dir, Some(name));
        let error = i18n::t(Key::ExportSaveDialog, cx);
        Box::pin(async move {
            match picked.await {
                Ok(Ok(path)) => Ok(path),
                Ok(Err(_)) => Err(error.to_owned()),
                Err(_) => Ok(None),
            }
        })
    }

    fn reveal(&self, cx: &App, path: &Path) {
        cx.reveal_path(path);
    }
}

pub(super) fn choose_export_path(
    state: &AppState,
    name: &str,
    cx: &App,
) -> impl std::future::Future<Output = Result<Option<PathBuf>, ExportError>> + 'static {
    let dir = save_dir(
        state.library().root(),
        state.config().export.last_dir.as_deref(),
        NativePlatform::paths().as_ref(),
    );
    let picked = dir.map(|dir| GpuiFileActions.choose_save_path(cx, &dir, name));
    async move {
        picked
            .ok_or(ExportError::NoFolder)?
            .await
            .map_err(|_| ExportError::SaveDialog)
    }
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LastFileAction {
    Reveal(PathBuf),
    OpenWithSystem(PathBuf),
}

#[cfg(test)]
thread_local! {
    static LAST_FILE_ACTION: std::cell::RefCell<Option<LastFileAction>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn take_last_file_action() -> Option<LastFileAction> {
    LAST_FILE_ACTION.with(|slot| slot.borrow_mut().take())
}

pub(super) fn reveal_file(path: &Path, cx: &App) {
    #[cfg(test)]
    {
        let _ = cx;
        LAST_FILE_ACTION
            .with(|slot| *slot.borrow_mut() = Some(LastFileAction::Reveal(path.to_path_buf())));
    }
    #[cfg(not(test))]
    GpuiFileActions.reveal(cx, path);
}

pub(super) fn open_folder(path: &Path, cx: &App) {
    #[cfg(test)]
    {
        let _ = cx;
        LAST_FILE_ACTION.with(|slot| {
            *slot.borrow_mut() = Some(LastFileAction::OpenWithSystem(path.to_path_buf()));
        });
    }
    #[cfg(not(test))]
    cx.open_with_system(path);
}

pub(super) async fn remember_export_dir(
    data_dir: PathBuf,
    library: PathBuf,
    file: PathBuf,
    executor: gpui::BackgroundExecutor,
) -> Option<Config> {
    executor
        .spawn(async move {
            let dir = outside_library_parent(&library, &file)?;
            Config::update(&data_dir, |config| {
                config.export.last_dir = Some(dir);
                Ok(())
            })
            .ok()
            .map(|(config, ())| config.into_effective(&data_dir))
        })
        .await
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExportEvent {
    /// The form was closed.
    Closed,
    /// The CLI refused Saved Notes the page has not loaded yet.
    NotesChanged,
    Saved(PathBuf),
}

pub struct ExportForm {
    state: gpui::Entity<AppState>,
    meeting: std::sync::Arc<Meeting>,
    /// Saved Notes revision captured when the form opened.
    notes_revision: String,
    sections: Vec<SectionChoice>,
    timestamps: bool,
    format: ExportFormat,
    /// The saved translation picked; empty for the original.
    translation: String,
    /// Lines of the picked translation that changed since.
    stale_lines: usize,
    running: bool,
    notice: Option<ExportError>,
}

impl EventEmitter<ExportEvent> for ExportForm {}

impl ExportForm {
    pub fn new(state: gpui::Entity<AppState>, meeting: impl Into<std::sync::Arc<Meeting>>) -> Self {
        let meeting = meeting.into();
        let notes_revision = ops::notes_body_revision(&meeting);
        Self {
            state,
            sections: section_choices(&meeting),
            notes_revision,
            meeting,
            timestamps: true,
            format: ExportFormat::Markdown,
            translation: String::new(),
            stale_lines: 0,
            running: false,
            notice: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn sections(&self) -> &[SectionChoice] {
        &self.sections
    }

    #[cfg(test)]
    pub(crate) fn notice(&self) -> Option<&ExportError> {
        self.notice.as_ref()
    }

    pub fn toggle_section(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(choice) = self.sections.get_mut(ix).filter(|c| c.available) {
            choice.checked = !choice.checked;
            cx.notify();
        }
    }

    pub fn set_timestamps(&mut self, on: bool, cx: &mut Context<Self>) {
        self.timestamps = on;
        cx.notify();
    }

    pub fn set_format(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        if format == ExportFormat::Srt && !self.has_transcript() {
            return;
        }
        self.format = format;
        cx.notify();
    }

    fn set_translation(&mut self, language: &str, cx: &mut Context<Self>) {
        self.translation = language.to_owned();
        self.stale_lines =
            View::new(&self.meeting, language).map_or(0, |translation| translation.stale_lines());
        cx.notify();
    }

    fn exports_transcript(&self) -> bool {
        self.sections
            .iter()
            .any(|c| c.section == ExportSection::Transcript && self.included(c))
    }

    /// The translation this export writes; `None` for the original.
    fn translation(&self) -> Option<&str> {
        (!self.translation.is_empty()
            && exports_translation(self.format)
            && self.exports_transcript())
        .then_some(self.translation.as_str())
    }

    /// Changed lines that keep the picked translation from being exported.
    fn blocking_lines(&self) -> usize {
        self.translation().map_or(0, |_| self.stale_lines)
    }

    fn translation_picker(&self, cx: &Context<Self>) -> gpui::Div {
        let locale = i18n::locale(cx);
        let mut options = vec![OptionItem::new(
            "",
            i18n::t_in(locale, Key::MeetingTranslationOriginal),
        )];
        options.extend(
            self.meeting
                .translations
                .keys()
                .map(|tag| OptionItem::new(tag, language_display_name_in(locale, tag))),
        );
        crate::ui::kit::field(
            "export-translation-label",
            i18n::t_in(locale, Key::MeetingTranslationLanguage),
            Some((
                "export-translation-help".into(),
                i18n::t_in(locale, Key::ExportTranslationHelp).into(),
            )),
            |label| {
                Picker::new(
                    "export-translation",
                    label,
                    options,
                    self.translation().unwrap_or_default(),
                    cx,
                    |this, language, _, cx| this.set_translation(language, cx),
                )
                .disabled(self.running || !exports_translation(self.format))
            },
            cx,
        )
    }

    fn has_transcript(&self) -> bool {
        self.sections
            .iter()
            .any(|c| c.available && c.section == ExportSection::Transcript)
    }

    // Subtitles temporarily override the form without changing its stored choices.
    fn included(&self, choice: &SectionChoice) -> bool {
        choice.available
            && if self.format == ExportFormat::Srt {
                choice.section == ExportSection::Transcript
            } else {
                choice.checked
            }
    }

    /// The checked sections, deduplicated in the form's order.
    pub fn chosen(&self) -> Vec<ExportSection> {
        let mut out = Vec::new();
        for choice in &self.sections {
            if self.included(choice) && !out.contains(&choice.section) {
                out.push(choice.section.clone());
            }
        }
        out
    }

    /// Asks for a file, then writes the export there through the CLI.
    pub fn export(&mut self, cx: &mut Context<Self>) {
        let sections = self.chosen();
        if self.running || sections.is_empty() || self.blocking_lines() > 0 {
            return;
        }
        let has_notes = sections.contains(&ExportSection::Notes);
        let timed_checked = self.sections.iter().any(|c| {
            c.section == ExportSection::Notes && !c.saved_notes_only && c.available && c.checked
        });
        let saved_checked = self.sections.iter().any(|c| {
            c.section == ExportSection::Notes && c.saved_notes_only && c.available && c.checked
        });
        let notes_options = ExportNotesOptions {
            include_saved_notes: (has_notes && saved_checked).then_some(true),
            include_timed_notes: (has_notes && !timed_checked).then_some(false),
            saved_notes_revision: (has_notes && saved_checked).then(|| self.notes_revision.clone()),
        };
        let state = self.state.read(cx);
        let data_dir = state.paths().data_dir.clone();
        let library = state.library().clone();
        let executor = cx.background_executor().clone();
        let picked =
            choose_export_path(state, &suggested_file_name(&self.meeting, self.format), cx);
        self.running = true;
        self.notice = None;
        cx.notify();
        let (meeting, format, timestamps, translation) = (
            self.meeting.id.clone(),
            self.format,
            self.timestamps || self.format == ExportFormat::Srt,
            self.translation().map(str::to_owned),
        );
        cx.spawn(async move |this, cx| {
            let path = match picked.await {
                Ok(Some(path)) => path,
                Err(error) => {
                    this.update(cx, |this, cx| {
                        this.running = false;
                        this.notice = Some(error);
                        cx.notify();
                    })
                    .ok();
                    return;
                }
                _ => {
                    this.update(cx, |this, cx| {
                        this.running = false;
                        cx.notify();
                    })
                    .ok();
                    return;
                }
            };
            let Ok(started) = this.update(cx, |this, cx| {
                run_export_with_notes(
                    this.state.read(cx),
                    &meeting,
                    &sections,
                    format,
                    timestamps,
                    translation.as_deref(),
                    notes_options,
                    &path,
                    cx,
                )
            }) else {
                return;
            };
            let result = match started {
                Ok(task) => task.await.map_err(ExportError::Command),
                Err(refusal) => Err(refusal),
            };
            let mut edited = None;
            let config = if result.is_ok() {
                let library = library.root().to_owned();
                remember_export_dir(data_dir, library, path.clone(), executor).await
            } else {
                if let Some(language) = translation {
                    // Refused for lines edited since the form opened?
                    let check = executor.spawn(async move {
                        let fresh = library.load_meeting_without_words(&meeting).ok()?;
                        let stale = View::new(&fresh, &language).ok()?.stale_lines();
                        (stale > 0).then_some((fresh, stale))
                    });
                    edited = check.await;
                }
                None
            };
            this.update(cx, |this, cx| {
                this.running = false;
                let notes_changed_err = matches!(
                    &result,
                    Err(ExportError::Command(error)) if error.code == ops::NOTES_CHANGED
                );
                let refreshed_notes_changed = edited.as_ref().is_some_and(|(meeting, _)| {
                    ops::notes_body_revision(meeting) != this.notes_revision
                });
                if notes_changed_err || refreshed_notes_changed {
                    this.withhold_saved_notes();
                    cx.emit(ExportEvent::NotesChanged);
                }
                if notes_changed_err {
                    this.notice = Some(ExportError::NotesChanged);
                }
                if let Some((meeting, stale)) = edited {
                    // The form's own count and advice, not another folder.
                    (this.meeting, this.stale_lines) = (meeting.into(), stale);
                    cx.notify();
                    return;
                }
                if let Some(config) = config {
                    this.state
                        .update(cx, |state, cx| state.apply_saved_config(config, cx));
                }
                match result {
                    Ok(_) => cx.emit(ExportEvent::Saved(path)),
                    Err(ExportError::Command(error)) if error.code == ops::NOTES_CHANGED => {}
                    Err(error) => this.notice = Some(error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// This form never showed the notes that replaced the chosen ones, so it
    /// cannot offer them. A form opened later can.
    fn withhold_saved_notes(&mut self) {
        for choice in self.sections.iter_mut().filter(|c| c.saved_notes_only) {
            choice.available = false;
            choice.checked = false;
        }
    }

    pub(super) fn running(&self) -> bool {
        self.running
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if !self.running {
            cx.emit(ExportEvent::Closed);
        }
    }
}

impl Render for ExportForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let t = |key| i18n::t_in(locale, key);
        let theme = cx.theme();
        let idle = !self.running;
        let subtitles = self.format == ExportFormat::Srt;
        let mut sections = div()
            .id("export-sections")
            .role(Role::Group)
            .aria_label(t(Key::ExportSections))
            .flex()
            .flex_wrap()
            .gap_2();
        for (ix, choice) in self.sections.iter().enumerate() {
            sections = sections.child(crate::ui::kit::focus_target(
                Checkbox::new(("export-section", ix))
                    .min_w_0()
                    .max_w_full()
                    .whitespace_normal()
                    .label(choice.caption_in(locale))
                    .checked(self.included(choice))
                    .disabled(!idle || subtitles || !choice.available)
                    .on_change(cx.listener(move |this, _, _, cx| this.toggle_section(ix, cx))),
            ));
        }
        let formats = [
            (Key::ExportMarkdown, ExportFormat::Markdown),
            (Key::ExportText, ExportFormat::Text),
            (Key::ExportJson, ExportFormat::Json),
            (Key::ExportSubtitles, ExportFormat::Srt),
        ];
        let mut format_row = crate::ui::kit::ChoiceGroup::new(
            crate::ui::kit::choice_row(),
            "export-formats",
            t(Key::ExportFormat),
        );
        for (key, format) in formats {
            let label = i18n::fmt_in(locale, key, &[("extension", format.extension())]);
            let selected = self.format == format;
            format_row = format_row.option(crate::ui::kit::radio_option(
                format!("export-{}", format.extension()),
                label,
                selected,
                idle && (format != ExportFormat::Srt || self.has_transcript()),
                cx,
                move |this, _, cx| this.set_format(format, cx),
            ));
        }
        let timestamps = subtitles || self.timestamps;
        // GPUI Kit moves focus to the dialog's first tab stop after layout.
        // Advancing again here would skip the first available section.
        div()
            .id("export-form")
            .min_w_0()
            .debug_selector(|| "export-form".into())
            .role(Role::Group)
            .aria_label(t(Key::ExportOptions))
            .flex()
            .flex_col()
            .gap_3()
            .child(crate::ui::heading("export-include", t(Key::ExportInclude)))
            .child(sections)
            .child(crate::ui::kit::focus_target(
                Checkbox::new("export-timestamps")
                    .label(t(Key::ExportTimestamps))
                    .checked(timestamps)
                    .disabled(!idle || subtitles)
                    .on_change(
                        cx.listener(move |this, checked, _, cx| this.set_timestamps(*checked, cx)),
                    ),
            ))
            .child(crate::ui::kit::field(
                "export-format-label",
                t(Key::ExportFormat),
                None,
                |_| format_row,
                cx,
            ))
            .when(self.exports_transcript(), |el| {
                el.when(!self.meeting.translations.is_empty(), |el| {
                    el.child(self.translation_picker(cx))
                })
                .child(
                    text_line("export-local-note", Role::Note, t(Key::ExportPrivacy))
                        .text_role(TextRole::Caption)
                        .text_color(theme.muted_foreground),
                )
            })
    }
}

impl ExportForm {
    // A long section list can scroll. Keep a refusal with its retry action.
    pub(super) fn footer(&self, cx: &Context<Self>) -> gpui::Div {
        let t = |key| i18n::t(key, cx);
        let idle = !self.running;
        let chosen = self.sections.iter().any(|choice| self.included(choice));
        let changed = self.blocking_lines();
        let ready = idle && chosen && changed == 0;
        let actions = div()
            .flex()
            .gap_2()
            .justify_end()
            .child(crate::ui::kit::focus_target(
                button(
                    "export-close",
                    t(Key::CommonCancel),
                    idle,
                    cx,
                    |this: &mut Self, _, cx| this.close(cx),
                )
                .outline(),
            ))
            .child(crate::ui::kit::focus_target(
                Button::new("export-save")
                    .label(if self.running {
                        t(Key::ExportRunning)
                    } else {
                        t(Key::ImportExport)
                    })
                    .map(|button| crate::ui::kit::primary(button, !ready, cx))
                    .disabled(!ready)
                    .on_click(cx.listener(|this, _, _, cx| this.export(cx))),
            ));
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_2()
            .when(!chosen, |el| {
                el.child(
                    text_line(
                        "export-no-sections",
                        Role::Label,
                        t(Key::ExportChooseSection),
                    )
                    .text_role(TextRole::Caption),
                )
            })
            .when(changed > 0, |el| {
                el.child(status_line(
                    "export-translation-changed",
                    StatusKind::Attention,
                    i18n::plural(PluralKey::ExportTranslationChanged, changed as u64, cx),
                    cx,
                ))
            })
            .when_some(self.notice.as_ref(), |el, error| {
                el.child(
                    status_line(
                        "export-notice",
                        StatusKind::Failed,
                        error.message_in(i18n::locale(cx)),
                        cx,
                    )
                    .debug_selector(|| "export-notice".into()),
                )
            })
            .child(actions)
    }
}

#[cfg(test)]
mod tests {
    use broscribe_core::Library;
    use broscribe_core::config::ReadingSize;
    use gpui::{AppContext as _, TestAppContext};
    use serde_json::json;

    use super::*;
    use crate::views::person_picker::fixtures;

    #[test]
    fn save_location_prefers_the_last_directory_and_refuses_library_aliases() {
        use broscribe_platform::fakes::{FakeFileActions, FakePaths};
        let root = tempfile::tempdir().unwrap();
        let library = root.path().join("Library");
        let inside = library.join("exports");
        let previous = root.path().join("Previous");
        let paths = FakePaths::new(root.path());
        let documents = paths.documents_dir();
        for dir in [&inside, &previous, &documents] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let alias = previous.join("..").join("Library").join("exports");
        assert_eq!(
            save_dir(&library, Some(&alias), &paths),
            Some(documents.canonicalize().unwrap())
        );
        assert_eq!(
            save_dir(&library, Some(&previous), &paths),
            Some(previous.canonicalize().unwrap())
        );
        assert!(outside_library_parent(&library, &alias.join("Synthetic.md")).is_none());
        let dest = previous.join("Synthetic.md");
        let fake = FakeFileActions {
            selected: Some(dest.clone()),
            ..Default::default()
        };
        let dir = save_dir(&library, Some(&alias), &paths).unwrap();
        let picked = fake.choose_save_path(&(), &dir, "Synthetic.md");
        assert_eq!(
            *fake.prompts.borrow(),
            [(documents.canonicalize().unwrap(), "Synthetic.md".to_owned())]
        );
        drop(picked);
        fake.reveal(&(), &dest);
        assert_eq!(*fake.revealed.borrow(), [dest]);
    }

    #[test]
    fn export_destination_travels_on_stdin_only() {
        let m = MeetingId::parse("m-0000a1").unwrap();
        let out = Path::new("/tmp/Synthetic private title.txt");
        let got = export_args(
            &m,
            &[
                ExportSection::Transcript,
                ExportSection::Actions,
                ExportSection::Template("synthetic-notes".into()),
            ],
            ExportFormat::Text,
            false,
        );
        let want: Vec<OsString> = [
            "export",
            "m-0000a1",
            "--include",
            "transcript,actions,template:synthetic-notes",
            "--format",
            "txt",
            "--no-timestamps",
            "--spec-stdin",
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        assert_eq!(got, want);
        let spec: serde_json::Value = serde_json::from_slice(
            &export_spec_with_notes(out, ExportNotesOptions::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(spec, json!({ "out": "/tmp/Synthetic private title.txt" }));
    }

    #[test]
    fn a_destination_that_is_not_utf8_is_refused_before_any_child() {
        #[cfg(unix)]
        let out = {
            use std::os::unix::ffi::OsStrExt as _;
            std::ffi::OsStr::from_bytes(b"/tmp/synthetic-\xff.md").to_owned()
        };
        // Windows paths are UTF-16: an unpaired surrogate is not Unicode.
        #[cfg(windows)]
        let out = {
            use std::os::windows::ffi::OsStringExt as _;
            let mut wide: Vec<u16> = "C:\\synthetic-".encode_utf16().collect();
            wide.push(0xD800);
            wide.extend(".md".encode_utf16());
            std::ffi::OsString::from_wide(&wide)
        };
        assert!(export_spec_with_notes(Path::new(&out), ExportNotesOptions::default()).is_err());
    }

    /// The seeded meeting with an enrichment and one template result.
    fn generated_meeting(lib: &Library, id: &MeetingId) -> Meeting {
        let mut meeting = lib.load_meeting(id).unwrap();
        meeting.title = Some("Synthetic: weekly/sync".into());
        meeting.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                "summary": "Synthetic summary.",
                "decisions": [{"id": "d1", "text": "Ship the synthetic build", "at_s": 1.0}],
                "actions": [{"id": "a1", "text": "Write the synthetic notes", "at_s": 2.0}]
            }))
            .unwrap(),
        );
        meeting.template_results = vec![
            serde_json::from_value(json!({
                "template_id": "synthetic-notes", "template_name": "Synthetic notes",
                "instructions_sha256": "00", "provider": "agent-a",
                "created_at": "2026-11-15T00:00:00Z", "markdown": "# Notes\n\nSynthetic."
            }))
            .unwrap(),
        ];
        meeting
    }

    #[gpui::test]
    fn open_export_tracks_locale_without_resetting_choices(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, lib, fixture) = fixtures::state(cx, dir.path());
        let mut meeting = generated_meeting(&lib, &fixture.meeting);
        meeting.notes.clear();
        meeting.bookmarks.clear();
        meeting.notes_body = Some("Synthetic private notes".to_owned());
        let template = "Aurora · Polaris {v2} — Atlas & Vega";
        meeting.template_results[0].template_name = template.into();
        let (form, visual) = crate::ui::kit::root_window(cx, 560., 780., |_, cx| {
            let mut form = ExportForm::new(state, meeting);
            form.sections[1].checked = false;
            form.sections[6].stale = true;
            cx.new(|_| form)
        });
        crate::ui::kit::use_text_size(visual, ReadingSize::Largest);
        for (locale, notes) in [
            (Locale::PtBr, "Notas salvas"),
            (Locale::FrFr, "Notes enregistrées"),
            (Locale::EnUs, "Saved notes"),
        ] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("export-section-5")),
                    ("CheckBox", notes)
                );
                let stale = tree.read(tree.find("export-section-6")).1;
                assert_eq!(
                    stale,
                    i18n::fmt_in(locale, Key::ExportStale, &[("section", template)])
                );
                let row = gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| node.label() == Some(stale))
                    .expect("stale template");
                assert!(
                    row.bounds().right() <= window.viewport_size().width
                        && row.bounds().size.height > window.rem_size() * 1.8,
                    "stale template does not wrap ({locale:?})"
                );
                let chosen = form.read(cx).chosen();
                assert!(!chosen.contains(&ExportSection::Summary));
                assert!(!chosen.contains(&ExportSection::Notes));
            });
        }
    }

    #[gpui::test]
    fn subtitles_send_timed_transcript_only_and_restore_other_choices(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("export.log");
        let (app, lib, fixture) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
            crate::test_support::append_log_line(&log, &req.full_joined());
            let spec: serde_json::Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
            assert_eq!(spec.as_object().unwrap().len(), 1);
            assert!(spec["out"].as_str().unwrap().ends_with(".srt"));
            Ok(json!({"path":"x","sections":["transcript"],"omitted":[]}))
        });
        let mut meeting = generated_meeting(&lib, &fixture.meeting);
        meeting.notes_body = Some("Synthetic private notes".to_owned());
        let form = cx.new(|_| ExportForm::new(app.clone(), meeting));
        form.update(cx, |f, cx| {
            f.toggle_section(0, cx);
            let saved = f.sections.iter().position(|c| c.saved_notes_only).unwrap();
            f.toggle_section(saved, cx);
            f.set_timestamps(false, cx);
            let previous = f.chosen();
            assert!(previous.contains(&ExportSection::Notes));
            f.set_format(ExportFormat::Srt, cx);
            assert_eq!(f.chosen(), [ExportSection::Transcript]);
            f.set_format(ExportFormat::Text, cx);
            assert_eq!(f.chosen(), previous);
            assert!(!f.timestamps);
            f.set_format(ExportFormat::Srt, cx);
            f.export(cx);
        });
        assert!(cx.did_prompt_for_new_path());
        let out = dir.path().join("synthetic.srt");
        cx.simulate_new_path_selection(move |_| Some(out));
        cx.run_until_parked();
        let args = std::fs::read_to_string(dir.path().join("export.log")).unwrap();
        assert!(
            args.trim_end()
                .ends_with("--include transcript --format srt --spec-stdin"),
            "{args}"
        );

        let empty = Meeting::new(
            MeetingId::random(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        let empty_form = cx.new(|_| ExportForm::new(app, empty));
        empty_form.update(cx, |f, cx| {
            f.set_format(ExportFormat::Srt, cx);
            assert_eq!(f.format, ExportFormat::Markdown);
        });
    }

    #[gpui::test]
    fn a_saved_translation_is_offered_for_markdown_and_subtitles_until_lines_change(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::{TranscriptTranslation, TranslatedSegment, now, sha256_hex};
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("export.log");
        let (app, lib, fixture) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
            crate::test_support::append_log_line(&log, &req.full_joined());
            if req.full_joined().contains(" --format md ") {
                return Err(CliError::answered("invalid_input", "1 line changed"));
            }
            Ok(json!({"path": "x", "sections": ["transcript"], "omitted": []}))
        });
        let mut meeting = generated_meeting(&lib, &fixture.meeting);
        let segments = meeting.segments.iter().map(|s| TranslatedSegment {
            segment_id: s.id,
            track: s.track.clone(),
            start: s.start,
            end: s.end,
            source_text_sha256: sha256_hex(s.text.as_bytes()),
            text: "Linha sintética".into(),
        });
        let translation = TranscriptTranslation {
            target_lang: "pt-BR".into(),
            provider: "synthetic".into(),
            destination: None,
            model: None,
            translated_at: now(),
            source_fingerprint: broscribe_core::translation::source_fingerprint(&meeting),
            segments: segments.collect(),
        };
        meeting.translations.insert("pt-BR".into(), translation);
        let mut edited = meeting.clone();
        edited.segments[0].text = "An edited synthetic line".into();

        let (form, visual) = crate::ui::kit::root_window(cx, 560., 780., |_, cx| {
            cx.new(|_| ExportForm::new(app.clone(), meeting))
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("export-translation")),
                ("ComboBox", "Transcript language")
            );
        });
        form.update(visual, |f, cx| {
            assert_eq!(f.translation(), None, "the original is the default");
            f.set_translation("pt-BR", cx);
            assert_eq!(f.translation(), Some("pt-BR"));
            f.set_format(ExportFormat::Json, cx);
            assert_eq!(f.translation(), None);
            f.set_format(ExportFormat::Srt, cx);
            f.export(cx);
        });
        let out = dir.path().join("synthetic.srt");
        visual.simulate_new_path_selection(move |_| Some(out));
        visual.run_until_parked();
        let args = std::fs::read_to_string(dir.path().join("export.log")).unwrap();
        assert!(args.contains(" --translation pt-BR"), "{args}");

        // A line edited while the form was open: its own count, no folder advice.
        lib.write(|tx| tx.save_meeting(&edited)).unwrap();
        form.update(visual, |f, cx| {
            f.set_format(ExportFormat::Markdown, cx);
            assert_eq!(f.blocking_lines(), 0);
            f.export(cx);
        });
        let out = dir.path().join("synthetic.md");
        visual.simulate_new_path_selection(move |_| Some(out));
        visual.run_until_parked();
        form.read_with(visual, |f, _| {
            assert_eq!(f.blocking_lines(), 1);
            assert!(!f.running && f.notice().is_none());
        });

        let changed = visual.new(|_| ExportForm::new(app, edited));
        changed.update(visual, |f, cx| {
            f.set_translation("pt-BR", cx);
            assert_eq!(f.blocking_lines(), 1);
            f.export(cx);
            assert!(!f.running, "changed lines are never exported");
            f.set_translation("", cx);
            assert_eq!(f.blocking_lines(), 0);
        });
    }

    #[gpui::test]
    fn form_offers_present_sections_and_exports_through_the_cli(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let args_log = dir.path().join("args.log");
        let stdin_path = dir.path().join("stdin.json");
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
            crate::test_support::append_log_line(&args_log, &req.full_joined());
            std::fs::write(&stdin_path, req.stdin.unwrap_or_default())
                .map_err(|e| CliError::new("io", e.to_string()))?;
            Ok(json!({"path": "x", "sections": [], "omitted": []}))
        });

        // Without generated content only the transcript can be exported.
        let bare = lib.load_meeting(&s.meeting).unwrap();
        let choices = section_choices(&bare);
        let summary = choices
            .iter()
            .find(|c| c.section == ExportSection::Summary)
            .unwrap();
        assert!(!summary.available && !summary.checked);
        let (_, visual) = cx.add_window_view(|_, _| ExportForm::new(app.clone(), bare));
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("export-section-1")),
                ("CheckBox", "Summary (none yet)")
            );
        });

        let mut meeting = generated_meeting(&lib, &s.meeting);
        meeting.notes.push(broscribe_core::schema::Note {
            at_s: 4.0,
            text: "Check the synthetic memo.".into(),
        });
        assert_eq!(
            suggested_file_name(&meeting, ExportFormat::Markdown),
            "Synthetic- weekly-sync.md"
        );
        let form = cx.new(|_| ExportForm::new(app.clone(), meeting));
        form.update(cx, |f, cx| {
            let labels: Vec<&str> = f
                .sections()
                .iter()
                .map(|c| c.label_in(Locale::EnUs))
                .collect();
            assert_eq!(
                labels,
                [
                    "Transcript",
                    "Summary",
                    "Decisions",
                    "Action items",
                    "Bookmarks and notes",
                    "Synthetic notes"
                ]
            );
            assert!(f.sections().iter().all(|c| c.available && c.checked));
            // Untick the decisions, plain text, no timestamps.
            f.toggle_section(2, cx);
            f.set_format(ExportFormat::Text, cx);
            f.set_timestamps(false, cx);
            f.export(cx);
        });
        assert!(cx.did_prompt_for_new_path());
        let out = dir.path().join("synthetic-export.txt");
        let chosen = out.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert_eq!(
            log.trim_end(),
            format!(
                "--library {} --json export {} --include transcript,summary,actions,notes,template:synthetic-notes --format txt --no-timestamps --spec-stdin",
                lib.root().display(),
                s.meeting,
            )
        );
        let spec: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("stdin.json")).unwrap()).unwrap();
        assert_eq!(spec, json!({ "out": out.to_str().unwrap() }));
        form.read_with(cx, |f, _| assert!(f.notice().is_none()));
        app.read_with(cx, |app, _| {
            assert_eq!(
                app.config().export.last_dir,
                Some(dir.path().canonicalize().unwrap())
            )
        });
    }

    #[gpui::test]
    fn saved_notes_are_separated_unchecked_and_isolated_in_export_specs(cx: &mut TestAppContext) {
        // 1. Meeting with only Saved Notes: "Bookmarks and notes" is unavailable/unchecked,
        //    and "Saved notes" is shown as an available unchecked opt-in.
        let mut only_saved = Meeting::new(
            MeetingId::random(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        only_saved.notes_body = Some("Private saved note".into());
        let choices = section_choices(&only_saved);
        let timed = choices
            .iter()
            .find(|c| c.label_in(Locale::EnUs) == "Bookmarks and notes")
            .unwrap();
        let saved = choices
            .iter()
            .find(|c| c.label_in(Locale::EnUs) == "Saved notes")
            .unwrap();
        assert!(!timed.available && !timed.checked && !timed.saved_notes_only);
        assert!(saved.available && !saved.checked && saved.saved_notes_only);
        assert_eq!(saved.section, ExportSection::Notes);

        // 2. Meeting with both timed notes and Saved Notes: timed is checked by default,
        //    while Saved Notes starts unchecked.
        let mut both = only_saved.clone();
        both.notes.push(broscribe_core::schema::Note {
            at_s: 3.0,
            text: "Timed note".into(),
        });
        let choices = section_choices(&both);
        let timed = choices
            .iter()
            .find(|c| c.label_in(Locale::EnUs) == "Bookmarks and notes")
            .unwrap();
        let saved = choices
            .iter()
            .find(|c| c.label_in(Locale::EnUs) == "Saved notes")
            .unwrap();
        assert!(timed.available && timed.checked);
        assert!(saved.available && !saved.checked);

        // ExportForm opts in to Saved notes only when checked and deduplicates
        // the notes section when both checkboxes are checked.
        let dir = tempfile::tempdir().unwrap();
        let runs: std::sync::Arc<std::sync::Mutex<Vec<(String, serde_json::Value)>>> =
            Default::default();
        let runs_log = runs.clone();
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
            let spec: serde_json::Value =
                serde_json::from_slice(req.stdin.unwrap_or_default()).unwrap();
            runs_log.lock().unwrap().push((req.full_joined(), spec));
            Ok(json!({"path": "x", "sections": [], "omitted": []}))
        });

        let mut meeting = generated_meeting(&lib, &s.meeting);
        meeting.notes.push(broscribe_core::schema::Note {
            at_s: 4.0,
            text: "Timed note".into(),
        });
        meeting.notes_body = Some("Private saved note".into());
        let shown = ops::notes_body_revision(&meeting);
        let form = cx.new(|_| ExportForm::new(app.clone(), meeting));

        // 3a. Default export: timed notes only.
        let timed_ix = form.read_with(cx, |f, _| {
            let labels: Vec<&str> = f
                .sections()
                .iter()
                .map(|c| c.label_in(Locale::EnUs))
                .collect();
            assert_eq!(
                labels,
                [
                    "Transcript",
                    "Summary",
                    "Decisions",
                    "Action items",
                    "Bookmarks and notes",
                    "Saved notes",
                    "Synthetic notes",
                ]
            );
            f.sections()
                .iter()
                .position(|c| c.label_in(Locale::EnUs) == "Bookmarks and notes")
                .unwrap()
        });
        let saved_ix = timed_ix + 1;
        let out1 = dir.path().join("default.md");
        form.update(cx, |f, cx| f.export(cx));
        cx.simulate_new_path_selection({
            let out1 = out1.clone();
            move |_| Some(out1)
        });
        cx.run_until_parked();

        // 3b. Saved notes only: uncheck timed, check Saved notes -> include_timed_notes: false.
        let out2 = dir.path().join("saved-only.md");
        form.update(cx, |f, cx| {
            f.toggle_section(timed_ix, cx);
            f.toggle_section(saved_ix, cx);
            f.export(cx);
        });
        cx.simulate_new_path_selection({
            let out2 = out2.clone();
            move |_| Some(out2)
        });
        cx.run_until_parked();

        // 3c. Both checked: `notes` emitted once in `--include`, neither opt-out flag sent.
        let out3 = dir.path().join("both.md");
        form.update(cx, |f, cx| {
            f.toggle_section(timed_ix, cx);
            f.export(cx);
        });
        cx.simulate_new_path_selection({
            let out3 = out3.clone();
            move |_| Some(out3)
        });
        cx.run_until_parked();

        let recorded = runs.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        let want_args = format!(
            "--library {} --json export {} --include transcript,summary,decisions,actions,notes,template:synthetic-notes --format md --spec-stdin",
            lib.root().display(),
            s.meeting,
        );
        assert_eq!(recorded[0].0, want_args);
        assert_eq!(recorded[0].1, json!({ "out": out1.to_str().unwrap() }));
        assert_eq!(recorded[1].0, want_args);
        assert_eq!(
            recorded[1].1,
            json!({ "out": out2.to_str().unwrap(), "include_saved_notes": true, "include_timed_notes": false, "saved_notes_revision": shown })
        );
        assert_eq!(recorded[2].0, want_args);
        assert_eq!(
            recorded[2].1,
            json!({ "out": out3.to_str().unwrap(), "include_saved_notes": true, "saved_notes_revision": shown })
        );
    }

    #[gpui::test]
    fn changed_saved_notes_are_refused_and_wait_for_a_new_form(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let sent: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let current: std::sync::Arc<std::sync::Mutex<String>> = Default::default();
        let (log, cli_notes) = (sent.clone(), current.clone());
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
            let spec: serde_json::Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
            let revision = spec["saved_notes_revision"].clone();
            log.lock().unwrap().push(revision.clone());
            if revision.is_null() || revision == *cli_notes.lock().unwrap() {
                Ok(json!({"path": "x", "sections": [], "omitted": []}))
            } else {
                Err(CliError::answered(ops::NOTES_CHANGED, "changed"))
            }
        });
        let mut meeting = lib.load_meeting(&s.meeting).unwrap();
        meeting.notes_body = Some("Synthetic notes on screen".into());
        let seen = ops::notes_body_revision(&meeting);
        let saved = |f: &ExportForm| f.sections.iter().position(|c| c.saved_notes_only).unwrap();
        let export = |cx: &mut TestAppContext, form: &gpui::Entity<ExportForm>| {
            form.update(cx, |f, cx| {
                f.toggle_section(saved(f), cx);
                f.export(cx);
            });
            let out = dir.path().join("synthetic.md");
            cx.simulate_new_path_selection(move |_| Some(out));
            cx.run_until_parked();
        };

        // Another program replaces the notes while the form is open.
        let form = cx.new(|_| ExportForm::new(app.clone(), meeting.clone()));
        meeting.notes_body = Some("Synthetic replacement".into());
        let fresh = ops::notes_body_revision(&meeting);
        current.lock().unwrap().clone_from(&fresh);
        export(cx, &form);
        form.read_with(cx, |f, _| {
            assert_eq!(f.notice(), Some(&ExportError::NotesChanged));
            let notes = &f.sections[saved(f)];
            assert!(!notes.checked && !notes.available);
            assert_eq!(notes.caption_in(Locale::EnUs), "Saved notes");
        });
        // The box stays off here, and the rest still exports.
        export(cx, &form);
        form.read_with(cx, |f, _| assert_eq!(f.notice(), None));
        // A form opened from the reloaded page offers the new notes.
        let reopened = cx.new(|_| ExportForm::new(app, meeting));
        export(cx, &reopened);
        reopened.read_with(cx, |f, _| assert_eq!(f.notice(), None));
        assert_eq!(
            *sent.lock().unwrap(),
            [json!(seen), json!(null), json!(fresh)]
        );
    }

    #[gpui::test]
    fn stale_translation_cannot_authorize_changed_saved_notes(cx: &mut TestAppContext) {
        use broscribe_core::schema::{TranscriptTranslation, TranslatedSegment, now, sha256_hex};

        let dir = tempfile::tempdir().unwrap();
        let specs: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>> = Default::default();
        let specs_log = specs.clone();
        let notes_rev: std::sync::Arc<std::sync::Mutex<String>> = Default::default();
        let cli_notes = notes_rev.clone();
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
            let spec: serde_json::Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
            specs_log.lock().unwrap().push(spec.clone());
            if spec["include_saved_notes"] == json!(true)
                && spec["saved_notes_revision"] != *cli_notes.lock().unwrap()
            {
                return Err(CliError::answered(ops::NOTES_CHANGED, "changed"));
            }
            if req.full_joined().contains(" --translation ") {
                return Err(CliError::answered("invalid_input", "1 line changed"));
            }
            Ok(json!({"path": "x", "sections": [], "omitted": []}))
        });

        let mut meeting = generated_meeting(&lib, &s.meeting);
        meeting.notes_body = Some("Original saved notes".into());
        let opening_rev = ops::notes_body_revision(&meeting);
        let segments = meeting.segments.iter().map(|seg| TranslatedSegment {
            segment_id: seg.id,
            track: seg.track.clone(),
            start: seg.start,
            end: seg.end,
            source_text_sha256: sha256_hex(seg.text.as_bytes()),
            text: "Linha sintética".into(),
        });
        meeting.translations.insert(
            "pt-BR".into(),
            TranscriptTranslation {
                target_lang: "pt-BR".into(),
                provider: "synthetic".into(),
                destination: None,
                model: None,
                translated_at: now(),
                source_fingerprint: broscribe_core::translation::source_fingerprint(&meeting),
                segments: segments.collect(),
            },
        );

        let form = cx.new(|_| ExportForm::new(app.clone(), meeting.clone()));
        let notes_changed_events = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let event_counter = notes_changed_events.clone();
        let _sub = cx.update(|cx| {
            cx.subscribe(&form, move |_, ev: &ExportEvent, _| {
                if matches!(ev, ExportEvent::NotesChanged) {
                    event_counter.set(event_counter.get() + 1);
                }
            })
        });

        // External edits change both a translated transcript line and Saved Notes.
        let mut edited = meeting.clone();
        edited.segments[0].text = "Edited transcript line".into();
        edited.notes_body = Some("Unseen replacement saved notes".into());
        *notes_rev.lock().unwrap() = ops::notes_body_revision(&edited);
        lib.write(|tx| tx.save_meeting(&edited)).unwrap();

        let saved_ix = form.read_with(cx, |f, _| {
            f.sections.iter().position(|c| c.saved_notes_only).unwrap()
        });
        form.update(cx, |f, cx| {
            f.set_translation("pt-BR", cx);
            f.toggle_section(saved_ix, cx);
            f.export(cx);
        });
        let out = dir.path().join("simultaneous.md");
        cx.simulate_new_path_selection(move |_| Some(out));
        cx.run_until_parked();

        form.read_with(cx, |f, _| {
            assert_eq!(f.blocking_lines(), 1);
            assert_eq!(f.notice(), Some(&ExportError::NotesChanged));
            let saved = &f.sections[saved_ix];
            assert!(!saved.checked && !saved.available);
        });
        assert_eq!(notes_changed_events.get(), 1);

        // Switching to Original and retrying in the same dialog must not send Saved Notes.
        form.update(cx, |f, cx| {
            f.set_translation("", cx);
            assert_eq!(f.blocking_lines(), 0);
            f.export(cx);
        });
        let out = dir.path().join("retry-original.md");
        cx.simulate_new_path_selection(move |_| Some(out));
        cx.run_until_parked();
        form.read_with(cx, |f, _| assert_eq!(f.notice(), None));

        {
            let recorded = specs.lock().unwrap();
            assert_eq!(recorded.len(), 2);
            assert_eq!(recorded[0]["include_saved_notes"], json!(true));
            assert_eq!(recorded[0]["saved_notes_revision"], json!(opening_rev));
            assert!(recorded[1].get("include_saved_notes").is_none());
            assert!(recorded[1].get("saved_notes_revision").is_none());
        }

        // Even when Saved Notes was unchecked on the stale-translation attempt,
        // refreshing the meeting with changed Saved Notes still withholds the opt-in.
        let form2 = cx.new(|_| ExportForm::new(app, meeting));
        let events2 = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let counter2 = events2.clone();
        let _sub2 = cx.update(|cx| {
            cx.subscribe(&form2, move |_, ev: &ExportEvent, _| {
                if matches!(ev, ExportEvent::NotesChanged) {
                    counter2.set(counter2.get() + 1);
                }
            })
        });
        form2.update(cx, |f, cx| {
            f.set_translation("pt-BR", cx);
            f.export(cx);
        });
        let out = dir.path().join("unchecked-stale.md");
        cx.simulate_new_path_selection(move |_| Some(out));
        cx.run_until_parked();
        form2.read_with(cx, |f, _| {
            assert_eq!(f.blocking_lines(), 1);
            let saved = &f.sections[saved_ix];
            assert!(!saved.checked && !saved.available);
        });
        assert_eq!(events2.get(), 1);
    }

    #[test]
    fn suggested_export_names_replace_windows_invalid_and_control_characters() {
        assert_eq!(
            export_file_name_ext("Ready to ship? <v1>* \"ok\"|a/b\\c:d\t\n\0", "md"),
            "Ready to ship- -v1-- -ok--a-b-c-d---.md"
        );
        let mut meeting = Meeting::new(
            MeetingId::random(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.title = Some("Ready to ship?".into());
        assert_eq!(
            suggested_file_name(&meeting, ExportFormat::Markdown),
            "Ready to ship-.md"
        );
    }
}
