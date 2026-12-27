//! Template runs and stored results on the meeting page.
//!
//! Stored results keep their own attribution and survive deletion of the
//! template. Summary and template Markdown share the selectable result blocks.

use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;

use crate::ui::kit::Button;
use broscribe_core::MeetingId;
use broscribe_core::export::ExportFormat;
use broscribe_core::ops;
use broscribe_core::queue::JobState;
use broscribe_core::render::{NameStyle, PeopleLookup, map_placeholders, template_result_md};
use broscribe_core::schema::{Meeting, TemplateResult};
use broscribe_core::templates::Template;
use broscribe_platform::system::check_web_url;
use gpui::ScrollHandle;
use gpui::base::SelectableText;
use gpui::component::IconName;
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, ClipboardItem, Context, ElementId, Entity, EventEmitter,
    FontStyle, FontWeight, HighlightStyle, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _,
    StrikethroughStyle, Styled as _, Subscription, UnderlineStyle, Window, div, px,
};
use markdown::mdast;

use crate::generation::{GenerationTarget, TemplateName};
use crate::i18n::{self, Key, Locale};
use crate::state::{AppEvent, AppState, SummarySettingsSection};
use crate::ui::format::{
    integer_in, local_date_in, local_date_time_in, spoken_date_time_in, spoken_local_date_in,
};
use crate::ui::kit::{self, BadgeTone, InSet as _, SetSize as _, StatusKind, button};
use crate::ui::rich_text::{OpenLink, RichLink, RichText};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, text_line};
use crate::views::export::{ExportError, run_export};
use crate::views::generate::{
    GenerateEvent, GeneratePanel, Phase, ProviderLookup, is_usable_provider, job_state_in,
};
use crate::views::template_catalog::{display_description_in, list_failure_in, list_templates};

use super::{ResultNames, credit_text};

/// One row of the Templates tab.
#[derive(Clone, Debug, PartialEq)]
pub struct TemplateRow {
    pub id: String,
    /// The definition's name, or the stored one when it was deleted.
    pub name: TemplateName,
    pub description: String,
    /// A definition exists (built-in or user): Run is possible.
    pub defined: bool,
    pub result: Option<TemplateResult>,
    pub stale: bool,
}

impl TemplateRow {
    fn target(&self) -> GenerationTarget {
        GenerationTarget::Template {
            id: self.id.clone(),
            name: self.name.clone(),
        }
    }
}

/// The current definitions in their order, then results whose definition
/// is gone.
fn template_rows(locale: Locale, definitions: &[Template], meeting: &Meeting) -> Vec<TemplateRow> {
    let staleness = ops::Staleness::new(meeting);
    let result = |id: &str| {
        meeting
            .template_results
            .iter()
            .find(|r| r.template_id == id)
    };
    let mut rows: Vec<TemplateRow> = definitions
        .iter()
        .map(|t| {
            let stored = result(&t.id);
            TemplateRow {
                id: t.id.clone(),
                name: TemplateName::from(t),
                description: display_description_in(locale, t).to_owned(),
                defined: true,
                stale: stored.is_some_and(|r| staleness.is_stale(r)),
                result: stored.cloned(),
            }
        })
        .collect();
    for stored in &meeting.template_results {
        if !definitions.iter().any(|t| t.id == stored.template_id) {
            rows.push(TemplateRow {
                id: stored.template_id.clone(),
                name: TemplateName::Literal(stored.template_name.clone()),
                description: String::new(),
                defined: false,
                stale: staleness.is_stale(stored),
                result: Some(stored.clone()),
            });
        }
    }
    rows
}

// ---- the meeting tab ----

/// What one load of the tab read.
struct TabLoad {
    definitions: broscribe_core::Result<Vec<Template>>,
    jobs: HashMap<String, Result<Option<JobState>, ()>>,
}

struct TemplatePanel {
    entity: Entity<GeneratePanel>,
    _subscriptions: [Subscription; 2],
}

#[derive(Default)]
struct ResultActions {
    exporting: Option<u64>,
    feedback: Option<ResultFeedback>,
}

enum ResultFeedback {
    Copied,
    Exporting,
    Exported(PathBuf),
    Failed(ExportError),
}

pub struct TemplatesTab {
    state: Entity<AppState>,
    meeting_id: MeetingId,
    meeting: Option<(std::sync::Arc<Meeting>, PeopleLookup)>,
    meeting_version: Option<(PathBuf, broscribe_core::cleanup::FileVersion)>,
    definitions: Option<broscribe_core::Result<Vec<Template>>>,
    jobs: HashMap<String, Result<Option<JobState>, ()>>,
    /// The rows in this language, until the meeting or the definitions
    /// change: staleness hashes the whole transcript.
    rows: Option<(Locale, Rc<Vec<TemplateRow>>)>,
    load_generation: u64,
    open: HashMap<String, bool>,
    panels: HashMap<String, TemplatePanel>,
    result_actions: HashMap<String, ResultActions>,
    link_failed: bool,
    catalog: Option<(u64, ProviderLookup)>,
    auto: Vec<String>,
    window: Option<gpui::AnyWindowHandle>,
    subscriptions: Vec<Subscription>,
    /// The Templates tab is shown.
    visible: bool,
    embedded: bool,
    /// Reuse open result blocks across redraws, including playback ticks.
    parsed: HashMap<String, ParsedResult>,
    scroll: ScrollHandle,
}

impl EventEmitter<GenerateEvent> for TemplatesTab {}

impl TemplatesTab {
    pub fn new(state: Entity<AppState>, meeting_id: MeetingId) -> Self {
        Self {
            state,
            meeting_id,
            meeting: None,
            meeting_version: None,
            definitions: None,
            jobs: HashMap::new(),
            rows: None,
            load_generation: 0,
            open: HashMap::new(),
            panels: HashMap::new(),
            result_actions: HashMap::new(),
            link_failed: false,
            catalog: None,
            auto: Vec::new(),
            window: None,
            subscriptions: Vec::new(),
            visible: false,
            embedded: false,
            parsed: HashMap::new(),
            scroll: ScrollHandle::new(),
        }
    }

    /// Use the enclosing page's scroll region when rendering in a section.
    pub(crate) fn embedded(mut self) -> Self {
        self.embedded = true;
        self
    }

    /// The tab's scroll position.
    #[cfg(test)]
    pub fn scroll_handle(&self) -> &ScrollHandle {
        &self.scroll
    }

    /// Records the last verified `meeting.json` directory/version so template
    /// panels can skip rereading the file on unchanged pending polls.
    pub(crate) fn set_meeting_version(
        &mut self,
        dir: Option<PathBuf>,
        version: Option<broscribe_core::cleanup::FileVersion>,
    ) {
        self.meeting_version = dir.zip(version);
    }

    /// The meeting as the view loaded it; reads the definitions and the
    /// template jobs again.
    pub fn set_meeting(
        &mut self,
        meeting: impl Into<std::sync::Arc<Meeting>>,
        people: PeopleLookup,
        cx: &mut Context<Self>,
    ) {
        let meeting = meeting.into();
        if let Some((previous, names)) = &self.meeting {
            self.result_actions.retain(|id, _| {
                meeting.template_result(id).is_some_and(|result| {
                    previous.template_result(id) == Some(result)
                        && template_result_md(previous, result, names)
                            == template_result_md(&meeting, result, &people)
                })
            });
        }
        self.meeting = Some((meeting, people));
        self.rows = None;
        self.reload(cx);
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        let Some((meeting, _)) = &self.meeting else {
            return;
        };
        self.load_generation += 1;
        let generation = self.load_generation;
        let (lib, data_dir) = {
            let s = self.state.read(cx);
            (s.library().clone(), s.paths().data_dir.clone())
        };
        let meeting_id = self.meeting_id.clone();
        let mut ids: BTreeSet<String> = meeting
            .template_results
            .iter()
            .map(|r| r.template_id.clone())
            .collect();
        let task = cx.background_executor().spawn(async move {
            let definitions = list_templates(&data_dir);
            ids.extend(definitions.iter().flatten().map(|t| t.id.clone()));
            let queue = broscribe_core::queue::Queue::open_existing(lib.root());
            let jobs = ids
                .into_iter()
                .map(|id| {
                    let job = GenerationTarget::Template {
                        id: id.clone(),
                        name: "".into(),
                    }
                    .job_id(&meeting_id);
                    let state = queue
                        .as_ref()
                        .map_err(|_| ())
                        .and_then(|queue| job_state_in(queue.as_ref(), &job).map_err(|_| ()))
                        .map(|job| job.map(|(state, _)| state));
                    (id, state)
                })
                .collect();
            TabLoad { definitions, jobs }
        });
        cx.spawn(async move |this, cx| {
            let load = task.await;
            this.update(cx, |this, cx| {
                if this.load_generation != generation {
                    return;
                }
                this.definitions = Some(load.definitions);
                this.rows = None;
                this.jobs = load.jobs;
                this.sync_panels(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// The rows shown: definitions and stored results.
    fn rows(&mut self, cx: &App) -> Rc<Vec<TemplateRow>> {
        let locale = i18n::locale(cx);
        if let Some((built_in, rows)) = &self.rows
            && *built_in == locale
        {
            return rows.clone();
        }
        let definitions = match &self.definitions {
            Some(Ok(d)) => d.as_slice(),
            _ => &[],
        };
        let rows = Rc::new(self.meeting.as_ref().map_or_else(Vec::new, |(meeting, _)| {
            template_rows(locale, definitions, meeting)
        }));
        self.rows = Some((locale, rows.clone()));
        rows
    }

    #[cfg(test)]
    pub fn panel(&self, id: &str) -> Option<&Entity<GeneratePanel>> {
        self.panels.get(id).map(|panel| &panel.entity)
    }

    fn is_open(&self, id: &str) -> bool {
        self.open.get(id).copied().unwrap_or_else(|| {
            self.meeting.as_ref().is_some_and(|(meeting, _)| {
                meeting
                    .template_results
                    .iter()
                    .any(|result| result.template_id == id)
            })
        })
    }

    fn toggle(&mut self, id: &str, cx: &mut Context<Self>) {
        self.open.insert(id.to_owned(), !self.is_open(id));
        cx.notify();
    }

    /// In-flight jobs remain visible in the header of a collapsed row.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        if self.visible != visible {
            self.visible = visible;
            for panel in self.panels.values() {
                panel.entity.update(cx, |p, cx| {
                    if !visible {
                        p.dismiss_template_options(self.window, cx);
                    }
                    p.set_visible(visible, cx);
                });
            }
            if visible {
                self.reload(cx);
            }
        }
    }

    fn mount_rows(&mut self, rows: &[TemplateRow], window: &mut Window, cx: &mut Context<Self>) {
        self.panels.retain(|id, panel| {
            if rows.iter().any(|row| &row.id == id) {
                true
            } else {
                panel
                    .entity
                    .update(cx, |p, cx| p.dismiss_template_options(self.window, cx));
                false
            }
        });
        for row in rows {
            let has_previous = self.meeting.as_ref().is_some_and(|(meeting, _)| {
                meeting.previous_template_results.contains_key(&row.id)
            });
            if (!row.defined && !has_previous) || self.panels.contains_key(&row.id) {
                continue;
            }
            let target = row.target();
            let state = self.state.clone();
            let meeting = self.meeting_id.clone();
            let entity = cx.new(|cx| GeneratePanel::new(state, meeting, target, window, cx));
            entity.update(cx, |p, cx| p.set_visible(self.visible, cx));
            Self::sync_panel(
                &entity,
                row,
                self.jobs
                    .get(&row.id)
                    .copied()
                    .and_then(Result::ok)
                    .flatten(),
                has_previous,
                self.meeting_version.as_ref(),
                cx,
            );
            let subscriptions = [
                cx.observe(&entity, |_, _, cx| cx.notify()),
                cx.subscribe(&entity, |_, _, event, cx| {
                    if matches!(event, GenerateEvent::Finished) {
                        cx.emit(GenerateEvent::Finished);
                    }
                }),
            ];
            self.panels.insert(
                row.id.clone(),
                TemplatePanel {
                    entity,
                    _subscriptions: subscriptions,
                },
            );
        }
    }

    fn sync_panels(&mut self, cx: &mut Context<Self>) {
        for row in self.rows(cx).iter() {
            if let Some(panel) = self.panels.get(&row.id) {
                if matches!(self.jobs.get(&row.id), Some(Err(()))) {
                    panel
                        .entity
                        .update(cx, |p, cx| p.dismiss_template_options(self.window, cx));
                    continue;
                }
                Self::sync_panel(
                    &panel.entity,
                    row,
                    self.jobs
                        .get(&row.id)
                        .copied()
                        .and_then(Result::ok)
                        .flatten(),
                    self.meeting.as_ref().is_some_and(|(meeting, _)| {
                        meeting.previous_template_results.contains_key(&row.id)
                    }),
                    self.meeting_version.as_ref(),
                    cx,
                );
            }
        }
    }

    fn sync_panel(
        panel: &Entity<GeneratePanel>,
        row: &TemplateRow,
        job: Option<JobState>,
        can_restore: bool,
        meeting_version: Option<&(PathBuf, broscribe_core::cleanup::FileVersion)>,
        cx: &mut Context<Self>,
    ) {
        panel.update(cx, |p, cx| {
            p.set_definition_missing(!row.defined, cx);
            p.set_template_name(&row.name);
            p.set_result_selection(
                row.result
                    .as_ref()
                    .map(|result| (result.provider.as_str(), result.requested_model.as_deref())),
                cx,
            );
            p.set_can_restore(can_restore, cx);
            let created = row.result.as_ref().map(|r| r.created_at);
            p.set_meeting_version(
                meeting_version.map(|(dir, _)| dir.as_path()),
                meeting_version.map(|(_, version)| *version),
                created,
            );
            p.set_meeting(created, false, job, cx);
        });
    }

    fn load_catalog(&mut self, cx: &mut Context<Self>) {
        let revision = self.state.read(cx).providers_revision();
        if self
            .catalog
            .as_ref()
            .is_some_and(|(loaded, _)| *loaded == revision)
        {
            return;
        }
        let lookup = self
            .state
            .update(cx, |state, cx| state.generation_providers(cx));
        self.catalog = Some((revision, lookup.clone()));
        cx.spawn(async move |tab, cx| {
            let _ = lookup.await;
            tab.update(cx, |_, cx| cx.notify()).ok();
        })
        .detach();
    }

    fn open_settings(&mut self, section: SummarySettingsSection, cx: &mut Context<Self>) {
        self.state
            .update(cx, |_, cx| cx.emit(AppEvent::OpenSummarySettings(section)));
    }

    /// The clipboard uses the same Markdown as export, regardless of app language.
    pub fn result_markdown(&self, id: &str) -> Option<String> {
        let (meeting, people) = self.meeting.as_ref()?;
        let result = meeting
            .template_results
            .iter()
            .find(|r| r.template_id == id)?;
        Some(template_result_md(meeting, result, people))
    }

    /// Copies the result's Markdown to the clipboard.
    pub fn copy(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(text) = self.result_markdown(id) {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.result_actions
                .entry(id.to_owned())
                .or_default()
                .feedback = Some(ResultFeedback::Copied);
            cx.notify();
        }
    }

    /// Opens a web link of a result (http or https only, which the launcher
    /// checks again) through the platform's browser launcher, off the UI
    /// thread. A failure shows as the tab’s localized alert, which
    /// holds no address: a launcher's error may quote it (macOS's does),
    /// and a link's words can hide a query string. Only the error's code
    /// is logged, never the address or the error's text.
    pub fn open_link(&mut self, url: &str, cx: &mut Context<Self>) {
        let Some(browser) = self.state.read(cx).browser() else {
            tracing::warn!("no browser launcher; a template link was not opened");
            self.link_failed = true;
            cx.notify();
            return;
        };
        let url = url.to_owned();
        let opened = cx
            .background_executor()
            .spawn(async move { browser.open(&url) });
        cx.spawn(async move |this, cx| {
            if let Err(e) = opened.await {
                tracing::warn!(code = e.code(), "a template link could not be opened");
                this.update(cx, |this, cx| {
                    this.link_failed = true;
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    /// The blocks of each open result as parsed from its current Markdown,
    /// parsing only those whose Markdown changed; closed results are
    /// forgotten.
    fn refresh_parsed(&mut self, rows: &[TemplateRow], locale: Locale) {
        let Some((meeting, people)) = &self.meeting else {
            return;
        };
        let open: Vec<_> = rows
            .iter()
            .filter_map(|row| row.result.as_ref())
            .filter(|result| self.is_open(&result.template_id))
            .collect();
        self.parsed
            .retain(|id, _| open.iter().any(|result| &result.template_id == id));
        for result in open {
            let names = ResultNames {
                locale,
                meeting,
                people,
                line_people: &result.line_people,
            };
            let source = result.markdown.trim();
            if !self
                .parsed
                .get(&result.template_id)
                .is_some_and(|old| old.matches(source, &names))
            {
                self.parsed.insert(
                    result.template_id.clone(),
                    ParsedResult::new(source, &names),
                );
            }
        }
    }

    /// Exports the result as Markdown: save dialog, then `broscribe export
    /// <m> --include template:<id> --format md --spec-stdin` (the path on
    /// stdin).
    pub fn export(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some((meeting, _)) = &self.meeting else {
            return;
        };
        if self
            .result_actions
            .get(id)
            .is_some_and(|actions| actions.exporting.is_some())
        {
            return;
        }
        let Some(result) = meeting
            .template_results
            .iter()
            .find(|r| r.template_id == id)
        else {
            return;
        };
        let title = meeting.title.as_deref().unwrap_or(meeting.id.as_str());
        let name = crate::views::export::export_file_name(
            &format!("{title} – {}", result.template_name),
            ExportFormat::Markdown,
        );
        let state = self.state.read(cx);
        let data_dir = state.paths().data_dir.clone();
        let library = state.library().root().to_owned();
        let executor = cx.background_executor().clone();
        let picked = crate::views::export::choose_export_path(state, &name, cx);
        let id = id.to_owned();
        let section = broscribe_core::export::ExportSection::Template(id.clone());
        let meeting_id = self.meeting_id.clone();
        let generation = self.load_generation;
        self.result_actions.insert(
            id.clone(),
            ResultActions {
                exporting: Some(generation),
                feedback: Some(ResultFeedback::Exporting),
            },
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            let path = match picked.await {
                Ok(Some(path)) => path,
                result => {
                    this.update(cx, |this, cx| {
                        this.finish_export(
                            &id,
                            generation,
                            result.err().map(ResultFeedback::Failed),
                            cx,
                        );
                    })
                    .ok();
                    return;
                }
            };
            let Ok(Some(started)) = this.update(cx, |this, cx| {
                if this.result_actions.get(&id)?.exporting != Some(generation) {
                    return None;
                }
                Some(run_export(
                    this.state.read(cx),
                    &meeting_id,
                    &[section],
                    ExportFormat::Markdown,
                    true,
                    &path,
                    cx,
                ))
            }) else {
                return;
            };
            let result = match started {
                Ok(task) => task.await.map_err(ExportError::Command),
                Err(refusal) => Err(refusal),
            };
            let config = if result.is_ok() {
                crate::views::export::remember_export_dir(data_dir, library, path.clone(), executor)
                    .await
            } else {
                None
            };
            this.update(cx, |this, cx| {
                if let Some(config) = config {
                    this.state
                        .update(cx, |state, cx| state.apply_saved_config(config, cx));
                }
                this.finish_export(
                    &id,
                    generation,
                    Some(match result {
                        Ok(_) => ResultFeedback::Exported(path),
                        Err(line) => ResultFeedback::Failed(line),
                    }),
                    cx,
                );
            })
            .ok();
        })
        .detach();
    }

    fn finish_export(
        &mut self,
        id: &str,
        generation: u64,
        result: Option<ResultFeedback>,
        cx: &mut Context<Self>,
    ) {
        if let Some(actions) = self.result_actions.get_mut(id)
            && actions.exporting == Some(generation)
        {
            actions.exporting = None;
            // A Copy after the export began is newer feedback for this row.
            if matches!(actions.feedback, Some(ResultFeedback::Exporting)) {
                actions.feedback = result;
            }
            cx.notify();
        }
    }

    fn render_row(
        &self,
        ix: usize,
        row: &TemplateRow,
        can_run: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let text = |key| i18n::t_in(locale, key);
        let name = row.name.text_in(locale);
        let named = |key| i18n::fmt_in(locale, key, &[("name", name)]);
        let open = self.is_open(&row.id);
        let deleted = matches!(self.definitions, Some(Ok(_))) && !row.defined;
        let id = row.id.clone();
        let panel = self.panels.get(&row.id).map(|p| &p.entity);
        let phase = panel.map(|p| p.read(cx).phase());
        let unavailable = matches!(self.jobs.get(&row.id), Some(Err(())));
        let (tone, status, spoken) = match phase {
            _ if unavailable => (
                BadgeTone::Attention,
                text(Key::TemplatesStatusUnavailable).into(),
                text(Key::TemplatesStatusUnavailable).into(),
            ),
            Some(Phase::Queued(_)) => (
                BadgeTone::Neutral,
                text(Key::RecordSavingQueued).into(),
                text(Key::RecordSavingQueued).into(),
            ),
            Some(Phase::Submitting | Phase::Running(_)) => (
                BadgeTone::Neutral,
                text(Key::FeedbackGenerationRunning).into(),
                text(Key::TemplatesGenerating).into(),
            ),
            _ if row.stale => (
                BadgeTone::Attention,
                text(Key::TemplatesStale).into(),
                text(Key::TemplatesStale).into(),
            ),
            _ => match &row.result {
                Some(result) => (
                    BadgeTone::Neutral,
                    i18n::fmt_in(
                        locale,
                        Key::TemplatesReady,
                        &[("date", &local_date_in(locale, &result.created_at))],
                    ),
                    i18n::fmt_in(
                        locale,
                        Key::TemplatesReadySpoken,
                        &[("date", &spoken_local_date_in(locale, &result.created_at))],
                    ),
                ),
                None => (
                    BadgeTone::Outline,
                    text(Key::TemplatesNotRun).into(),
                    text(Key::TemplatesNotRun).into(),
                ),
            },
        };
        let in_flight = phase.is_some_and(Phase::in_flight);
        let automatic = row.defined && self.auto.contains(&row.id);
        let mut disclosure_name = format!("{name}, {spoken}");
        if automatic {
            disclosure_name.push_str(", ");
            disclosure_name.push_str(text(Key::TemplatesAutomaticSpoken));
        }
        if deleted {
            disclosure_name.push_str(", ");
            disclosure_name.push_str(text(Key::TemplatesDeletedSpoken));
        }

        let trigger = if unavailable {
            Some(
                button(
                    ("template-check-again", ix),
                    text(Key::CommonTryAgain),
                    true,
                    cx,
                    |this, _, cx| this.reload(cx),
                )
                .small()
                .outline()
                .into_any_element(),
            )
        } else if deleted {
            Some(
                kit::disable_with_reason(
                    Button::new(SharedString::from(format!("template-run-{}", row.id)))
                        .label(format!("{}…", text(Key::TemplatesRun)))
                        .accessibility_label(format!("{}… {name}", text(Key::TemplatesRun)))
                        .outline()
                        .small(),
                    true,
                    text(Key::TemplatesDisabled),
                    cx,
                )
                .into_any_element(),
            )
        } else if can_run && row.defined {
            let width = self.scroll.bounds().size.width;
            panel.map(|panel| {
                panel.update(cx, |p, cx| {
                    p.set_options_width(width, cx);
                    p.template_run_trigger(window, cx)
                })
            })
        } else {
            None
        };

        let status_detail = panel.and_then(|panel| panel.update(cx, |p, cx| p.render_status(cx)));
        let restore = panel.and_then(|panel| panel.update(cx, |p, cx| p.restore_control(cx)));
        let theme = cx.theme();
        let mut el = div()
            .id(SharedString::from(format!("template-row-{}", row.id)))
            .role(Role::Group)
            .aria_label(SharedString::from(named(Key::TemplatesGroup)))
            .flex()
            .flex_col()
            .flex_none()
            .gap_2()
            .p_3()
            .border_b_1()
            .border_color(theme.border)
            .child(kit::focus_target(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .items_center()
                    .child(
                        kit::disclosure(
                            ("template-toggle", ix),
                            name.to_owned(),
                            open,
                            cx,
                            move |this: &mut Self, _, cx| this.toggle(&id, cx),
                        )
                        .min_w_0()
                        .max_w_full()
                        .accessibility_label(disclosure_name),
                    )
                    .child(kit::badge(tone, status, cx))
                    .when(automatic, |header| {
                        header.child(kit::badge(
                            BadgeTone::Neutral,
                            text(Key::TemplatesAutomatic),
                            cx,
                        ))
                    })
                    .when(deleted, |header| {
                        header.child(kit::badge(
                            BadgeTone::Outline,
                            text(Key::TemplatesDeleted),
                            cx,
                        ))
                    })
                    .children(restore)
                    .children(trigger),
            ))
            .children(status_detail);
        if !row.description.is_empty() {
            el = el.child(
                text_line(
                    ("template-description", ix),
                    Role::Label,
                    row.description.clone(),
                )
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground),
            );
        }
        if !open || (row.result.is_none() && (unavailable || in_flight)) {
            return el;
        }
        let Some(result) = &row.result else {
            return el.child(
                text_line(
                    ("template-not-run", ix),
                    Role::Label,
                    text(Key::TemplatesNotRunYet),
                )
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground),
            );
        };
        if deleted {
            el = el.child(
                text_line(
                    ("template-deleted", ix),
                    Role::Label,
                    text(Key::TemplatesRemains),
                )
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground),
            );
        }
        let provider = self
            .state
            .read(cx)
            .provider_name(&result.provider)
            .map(str::to_owned)
            .unwrap_or_else(|| {
                i18n::fmt_in(
                    locale,
                    Key::ResultUnknownProvider,
                    &[("id", &result.provider)],
                )
            });
        let (credit, credit_aria) = template_credit(locale, result, &provider);
        el = el
            .child(
                div()
                    .id(("template-credit", ix))
                    .spoken(Role::Label, credit_aria)
                    .text_role(TextRole::Caption)
                    .text_color(theme.muted_foreground)
                    .child(credit),
            )
            .child(
                text_line(
                    ("template-ai-note", ix),
                    Role::Label,
                    i18n::t(Key::ResultNote, cx),
                )
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground),
            );
        if row.stale {
            el = el.child(kit::status_line(
                ("template-stale", ix),
                StatusKind::Attention,
                text(Key::TemplatesStaleDetail),
                cx,
            ));
        }
        let blocks = self
            .parsed
            .get(&row.id)
            .map(|parsed| parsed.blocks.clone())
            .unwrap_or_default();
        let tab = cx.entity().downgrade();
        let open: OpenLink = Rc::new(move |url, _, cx| {
            tab.update(cx, |tab, cx| tab.open_link(url, cx)).ok();
        });
        // Each block is its own named node; the article's name is text no
        // block carries (INS-59).
        el.child(
            div()
                .id(("template-result", ix))
                .role(Role::Article)
                .aria_label(SharedString::from(named(Key::TemplatesResult)))
                .flex()
                .flex_col()
                .gap_2()
                .children(result_document("template", ix, name, &blocks, open, cx)),
        )
        .child(kit::focus_target(self.render_result_actions(ix, row, cx)))
    }

    fn render_result_actions(
        &self,
        ix: usize,
        row: &TemplateRow,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let named = |key| i18n::fmt_in(locale, key, &[("name", row.name.text_in(locale))]);
        let exported = |file: &str| i18n::fmt_in(locale, Key::TemplatesExported, &[("file", file)]);
        let copy_id = row.id.clone();
        let export_id = row.id.clone();
        let actions = self.result_actions.get(&row.id);
        let feedback = actions
            .and_then(|actions| actions.feedback.as_ref())
            .map(|feedback| {
                let (kind, words) = match feedback {
                    ResultFeedback::Copied => (
                        StatusKind::Done,
                        i18n::t(Key::TemplatesCopied, cx).to_owned(),
                    ),
                    ResultFeedback::Exporting => (
                        StatusKind::Pending,
                        i18n::t(Key::ExportRunning, cx).to_owned(),
                    ),
                    ResultFeedback::Exported(path) => (
                        StatusKind::Done,
                        exported(
                            &path
                                .file_name()
                                .unwrap_or(path.as_os_str())
                                .to_string_lossy(),
                        ),
                    ),
                    ResultFeedback::Failed(error) => (StatusKind::Failed, error.message_in(locale)),
                };
                kit::status_line(
                    format!("template-result-status-{}", row.id),
                    kind,
                    words,
                    cx,
                )
                .when_some(
                    match feedback {
                        ResultFeedback::Exported(path) => Some(exported(&path.to_string_lossy())),
                        _ => None,
                    },
                    |line, label| line.aria_label(label),
                )
            });
        div()
            .id(("template-result-actions", ix))
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(
                button(
                    ("template-copy", ix),
                    i18n::t(Key::MenuEditCopy, cx),
                    true,
                    cx,
                    move |this, _, cx| this.copy(&copy_id, cx),
                )
                .ghost()
                .small()
                .icon(IconName::Copy)
                .accessibility_label(named(Key::TemplatesCopy)),
            )
            .child(
                button(
                    ("template-export", ix),
                    i18n::t(Key::ImportExport, cx),
                    !actions.is_some_and(|actions| actions.exporting.is_some()),
                    cx,
                    move |this, _, cx| this.export(&export_id, cx),
                )
                .outline()
                .small()
                .accessibility_label(named(Key::TemplatesExportLabel))
                .tooltip(named(Key::TemplatesExportHint)),
            )
            .children(feedback)
    }
}

/// The credit line of a template result (like the summary's).
fn template_credit(locale: Locale, result: &TemplateResult, provider: &str) -> (String, String) {
    credit_text(
        locale,
        Key::ResultTemplate,
        provider,
        result.model.as_deref(),
        result.requested_model.as_deref(),
        result.model_reported,
        (
            &local_date_time_in(locale, &result.created_at),
            &spoken_date_time_in(locale, &result.created_at),
        ),
    )
}

/// One block of a template result, as it is drawn and read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResultBlock {
    /// `#` to `######`, or an underlined (setext) title.
    Heading { level: usize, text: Inline },
    /// A paragraph, its soft line breaks read as spaces (a block quote's
    /// paragraphs and raw HTML, kept as written but for its comments, are
    /// paragraphs too).
    Paragraph(Inline),
    /// A fenced or indented code block, its lines exactly as written; drawn
    /// in the monospace font.
    Code(String),
    /// A bullet list (`start` 1) or a numbered one counting from `start`.
    /// An item can hold blocks of its own: a nested list, more paragraphs,
    /// code.
    List {
        ordered: bool,
        start: u64,
        items: Vec<ResultItem>,
    },
    /// A table: its header row, then its rows, each as wide as the header
    /// (a short row ends in empty cells).
    Table {
        header: Vec<Inline>,
        rows: Vec<Vec<Inline>>,
    },
}

/// One item of a [`ResultBlock::List`]: the text of its first paragraph
/// (empty when it opens with something else) and the blocks under it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResultItem {
    pub text: Inline,
    pub blocks: Vec<ResultBlock>,
}

/// The text of a block as shown, with the marks it keeps (byte ranges of
/// `text`, in order): struck-out text, code spans and the links that open,
/// which its name also says ([`Inline::spoken`]), and emphasis and strong
/// emphasis, which are only drawn (italic and bold, as `TextView` drew
/// them) and read as their words.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Inline {
    pub text: String,
    /// `~~struck~~` text, drawn struck through.
    pub struck: Vec<Range<usize>>,
    /// `**strong**` text, drawn bold.
    pub strong: Vec<Range<usize>>,
    /// `*emphasised*` text, drawn italic.
    pub emphasis: Vec<Range<usize>>,
    /// Code spans, drawn in the monospace font.
    pub code: Vec<Range<usize>>,
    /// Links to an http or https address
    /// (`broscribe_platform::system::check_web_url`), which open in the
    /// browser. A link anywhere else (a relative path such as `notes.md`,
    /// `mailto:`) is only its words.
    pub links: Vec<(Range<usize>, String)>,
}

impl Inline {
    /// Text without marks.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// What assistive technology reads for the block that holds this text:
    /// the text, with "(deleted)" after struck-out text and "(link)" after
    /// the words of a link that opens (that link is also a node of its own,
    /// named by its words), so what the marks show is also said, and the
    /// block never carries its only link's name.
    fn spoken_in(&self, locale: Locale) -> String {
        let mut cues: Vec<(usize, u8, &str)> = self
            .links
            .iter()
            .map(|(range, _)| (range.end, 0, i18n::t_in(locale, Key::ResultLink)))
            .chain(
                self.struck
                    .iter()
                    .map(|range| (range.end, 1, i18n::t_in(locale, Key::ResultDeleted))),
            )
            .collect();
        cues.sort_unstable();
        let mut out = String::with_capacity(self.text.len() + cues.len() * 10);
        let mut at = 0;
        for (end, _, cue) in cues {
            out.push_str(&self.text[at..end]);
            out.push(' ');
            out.push_str(cue);
            at = end;
        }
        out.push_str(&self.text[at..]);
        out
    }

    /// `prefix` followed by this text, its marks moved with it.
    fn after(self, prefix: &str) -> Self {
        let n = prefix.len();
        let shift = |range: Range<usize>| range.start + n..range.end + n;
        Self {
            text: format!("{prefix}{}", self.text),
            struck: self.struck.into_iter().map(shift).collect(),
            strong: self.strong.into_iter().map(shift).collect(),
            emphasis: self.emphasis.into_iter().map(shift).collect(),
            code: self.code.into_iter().map(shift).collect(),
            links: self
                .links
                .into_iter()
                .map(|(range, url)| (shift(range), url))
                .collect(),
        }
    }
}

/// Link reference definitions by their normalized label.
type Definitions = HashMap<String, String>;

#[cfg(test)]
thread_local! {
    /// How many times [`parse_blocks`] parsed on this thread.
    static PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// How many times [`parse_blocks`] has parsed on this thread.
#[cfg(test)]
pub(crate) fn parse_count() -> usize {
    PARSES.with(std::cell::Cell::get)
}

/// Parse generated Markdown before resolving references. Names are literal
/// in prose and code alike, and never become part of a link destination.
/// Cache only the labels used by this result so unrelated edits cost no parse.
pub(super) struct ParsedResult {
    source: String,
    labels: HashMap<String, String>,
    pub(super) blocks: Rc<Vec<ResultBlock>>,
}

impl ParsedResult {
    pub(super) fn matches(&self, source: &str, names: &ResultNames<'_>) -> bool {
        self.source == source
            && self
                .labels
                .iter()
                .all(|(key, shown)| names.reference(key).as_ref() == Some(shown))
    }

    pub(super) fn new(source: &str, names: &ResultNames<'_>) -> Self {
        let mut labels = HashMap::new();
        let blocks = parse_blocks(source, |key| {
            let name = names.reference(key)?;
            let shown = NameStyle::Plain.apply(&name);
            labels.insert(key.to_owned(), name);
            Some(shown)
        });
        Self {
            source: source.to_owned(),
            labels,
            blocks: Rc::new(blocks),
        }
    }
}

fn replace_references(node: &mut mdast::Node, resolve: &mut impl FnMut(&str) -> Option<String>) {
    use mdast::Node;
    let text = match node {
        Node::Text(text) => &mut text.value,
        Node::InlineCode(code) => &mut code.value,
        Node::Code(code) => &mut code.value,
        Node::Image(image) => &mut image.alt,
        Node::ImageReference(image) => &mut image.alt,
        _ => {
            if let Some(children) = node.children_mut() {
                for child in children {
                    replace_references(child, resolve);
                }
            }
            return;
        }
    };
    if text.contains("{{") {
        *text = map_placeholders(text, resolve);
    }
}

/// A template result's Markdown as the blocks [`TemplatesTab`] draws, one
/// named node each (INS-59). The `markdown` crate parses it
/// (`markdown::to_mdast` with `ParseOptions::gfm()`: CommonMark with
/// GitHub's tables, strikethrough, autolinks, task lists and footnotes;
/// math stays off, so `$5 and $10` is text and a line opening with `$$` is
/// prose), so lists nest, fences close as CommonMark says and code keeps
/// every character. This only maps the syntax tree to blocks, each with
/// its inline marks ([`Inline`]). Rules and link definitions draw nothing,
/// and raw HTML comments are hidden. gpui-base's `parse_markdown` (the
/// block tree `TextView` draws) was not used: it always parses math, drops
/// inline tags it does not know and leaves reference links without their
/// address (docs/ux-catalog/7-questions.md D32).
fn parse_blocks(source: &str, mut resolve: impl FnMut(&str) -> Option<String>) -> Vec<ResultBlock> {
    #[cfg(test)]
    PARSES.with(|n| n.set(n.get() + 1));
    match markdown::to_mdast(source, &markdown::ParseOptions::gfm()) {
        Ok(mut root) => {
            if source.contains("{{") {
                replace_references(&mut root, &mut resolve);
            }
            let mut definitions = Definitions::new();
            collect_definitions(&root, &mut definitions);
            let mut blocks = Vec::new();
            push_blocks(
                root.children().map_or(&[][..], Vec::as_slice),
                &definitions,
                &mut blocks,
            );
            blocks
        }
        // Only MDX, which these options leave off, fails to parse; the
        // source is then shown as it is.
        Err(_) if source.trim().is_empty() => Vec::new(),
        Err(_) => vec![ResultBlock::Paragraph(Inline::plain(source))],
    }
}

/// Every link reference definition under `node`; the first one of a label
/// counts, as in CommonMark.
fn collect_definitions(node: &mdast::Node, out: &mut Definitions) {
    if let mdast::Node::Definition(definition) = node {
        out.entry(definition.identifier.clone())
            .or_insert_with(|| definition.url.clone());
    }
    for child in node.children().map_or(&[][..], Vec::as_slice) {
        collect_definitions(child, out);
    }
}

/// Raw HTML without its comments (`<!-- … -->`), which `TextView` never
/// drew either; `None` when it holds none. Other tags stay as written.
fn without_comments(html: &str) -> Option<String> {
    let mut rest = html;
    let mut out = String::new();
    let mut found = false;
    while let Some(start) = rest.find("<!--") {
        let Some(len) = rest[start + 4..].find("-->") else {
            break;
        };
        out.push_str(&rest[..start]);
        rest = &rest[start + 4 + len + 3..];
        found = true;
    }
    found.then(|| out + rest)
}

/// Appends the blocks `nodes` draw to `out`.
fn push_blocks(nodes: &[mdast::Node], definitions: &Definitions, out: &mut Vec<ResultBlock>) {
    use mdast::Node;

    let push_text = |text: Inline, out: &mut Vec<ResultBlock>| {
        if !text.text.trim().is_empty() {
            out.push(ResultBlock::Paragraph(text));
        }
    };
    for node in nodes {
        match node {
            Node::Heading(heading) => {
                let text = inline_text(&heading.children, definitions);
                if !text.text.trim().is_empty() {
                    out.push(ResultBlock::Heading {
                        level: heading.depth.into(),
                        text,
                    });
                }
            }
            Node::Paragraph(paragraph) => {
                push_text(inline_text(&paragraph.children, definitions), out);
            }
            Node::Html(html) => push_text(
                Inline::plain(match without_comments(&html.value) {
                    Some(shown) => shown.trim().to_owned(),
                    None => html.value.clone(),
                }),
                out,
            ),
            Node::Code(code) => {
                if !code.value.trim().is_empty() {
                    out.push(ResultBlock::Code(code.value.clone()));
                }
            }
            Node::List(list) => out.push(ResultBlock::List {
                ordered: list.ordered,
                start: list.start.map_or(1, u64::from),
                items: list
                    .children
                    .iter()
                    .filter_map(|item| match item {
                        Node::ListItem(item) => Some(list_item(item, definitions)),
                        _ => None,
                    })
                    .collect(),
            }),
            Node::Table(table) => out.extend(table_block(table, definitions)),
            Node::Blockquote(quote) => push_blocks(&quote.children, definitions, out),
            Node::FootnoteDefinition(note) => {
                let mark = format!("[^{}]:", note.label.as_deref().unwrap_or(&note.identifier));
                let first = out.len();
                push_blocks(&note.children, definitions, out);
                match out.get_mut(first) {
                    Some(ResultBlock::Paragraph(text)) => {
                        *text = std::mem::take(text).after(&format!("{mark} "));
                    }
                    _ => out.insert(first, ResultBlock::Paragraph(Inline::plain(mark))),
                }
            }
            // Rules, link definitions and front matter draw nothing.
            _ => {}
        }
    }
}

/// A table's header row and rows, each row cut or filled with empty cells
/// to the header's width (GFM); `None` for a table with no row.
fn table_block(table: &mdast::Table, definitions: &Definitions) -> Option<ResultBlock> {
    let mut rows = table.children.iter().filter_map(|row| match row {
        mdast::Node::TableRow(row) => Some(
            row.children
                .iter()
                .map(|cell| match cell {
                    mdast::Node::TableCell(cell) => inline_text(&cell.children, definitions),
                    _ => Inline::default(),
                })
                .collect::<Vec<_>>(),
        ),
        _ => None,
    });
    let header = rows.next()?;
    let width = header.len();
    let rows = rows
        .map(|mut row| {
            row.resize(width, Inline::default());
            row
        })
        .collect();
    Some(ResultBlock::Table { header, rows })
}

/// A list item: the text of its first paragraph (a task's box written
/// before it, `[x]` or `[ ]`) and the blocks after it.
fn list_item(item: &mdast::ListItem, definitions: &Definitions) -> ResultItem {
    let mut blocks = Vec::new();
    push_blocks(&item.children, definitions, &mut blocks);
    let mut text = match blocks.first() {
        Some(ResultBlock::Paragraph(_)) => match blocks.remove(0) {
            ResultBlock::Paragraph(text) => text,
            _ => Inline::default(),
        },
        _ => Inline::default(),
    };
    if let Some(done) = item.checked {
        text = text.after(&format!("[{}] ", if done { 'x' } else { ' ' }));
    }
    ResultItem { text, blocks }
}

/// Inline Markdown as the words shown ([`Inline`]): text (its character
/// references decoded, a soft line break read as a space), code spans
/// exactly as written, the text of emphasis, strong, struck-out text and
/// links (each marked but for links that don't go to an http or https
/// address),
/// an image's alt text, a hard line break as a line break, footnote
/// references and raw HTML as written, raw HTML comments left out.
fn inline_text(nodes: &[mdast::Node], definitions: &Definitions) -> Inline {
    let mut walk = InlineWalk {
        definitions,
        out: Inline::default(),
        after_comment: false,
    };
    walk.push(nodes);
    let mut out = walk.out;
    if walk.after_comment {
        // Nor does a comment at the end leave the space before it.
        let marked = out
            .struck
            .iter()
            .chain(&out.strong)
            .chain(&out.emphasis)
            .chain(&out.code)
            .chain(out.links.iter().map(|(range, _)| range))
            .map(|range| range.end)
            .max()
            .unwrap_or(0);
        let len = out.text.trim_end_matches(' ').len().max(marked);
        out.text.truncate(len);
    }
    out
}

struct InlineWalk<'a> {
    definitions: &'a Definitions,
    out: Inline,
    /// A raw HTML comment was just left out: the space after it goes when
    /// one comes before it (or nothing does), so "a <!-- x --> b" reads
    /// "a b".
    after_comment: bool,
}

impl InlineWalk<'_> {
    fn push_str(&mut self, text: &str) {
        self.after_comment = false;
        self.out.text.push_str(text);
    }

    /// Pushes `children` and returns the range of text they added, if any.
    fn marked(&mut self, children: &[mdast::Node]) -> Option<Range<usize>> {
        let start = self.out.text.len();
        self.push(children);
        let end = self.out.text.len();
        (end > start).then_some(start..end)
    }

    fn link(&mut self, url: &str, children: &[mdast::Node]) {
        let start = self.out.text.len();
        self.push(children);
        let end = self.out.text.len();
        if end > start && check_web_url(url).is_ok() {
            self.out.links.push((start..end, url.to_owned()));
        }
    }

    fn push(&mut self, nodes: &[mdast::Node]) {
        use mdast::Node;
        for node in nodes {
            match node {
                Node::Text(text) => {
                    let text: String = text
                        .value
                        .replace("\r\n", " ")
                        .chars()
                        .map(|c| match c {
                            '\n' | '\r' => ' ',
                            c => c,
                        })
                        .collect();
                    let text = if self.after_comment
                        && (self.out.text.is_empty() || self.out.text.ends_with(' '))
                    {
                        text.trim_start_matches(' ')
                    } else {
                        &text
                    };
                    self.push_str(text);
                }
                Node::InlineCode(mdast::InlineCode { value, .. }) => {
                    let start = self.out.text.len();
                    self.push_str(value);
                    if !value.is_empty() {
                        self.out.code.push(start..self.out.text.len());
                    }
                }
                Node::Html(mdast::Html { value, .. }) => match without_comments(value) {
                    Some(shown) if shown.trim().is_empty() => self.after_comment = true,
                    Some(shown) => self.push_str(&shown),
                    None => self.push_str(value),
                },
                Node::Image(mdast::Image { alt, .. })
                | Node::ImageReference(mdast::ImageReference { alt, .. }) => self.push_str(alt),
                Node::Break(_) => self.push_str("\n"),
                Node::FootnoteReference(note) => {
                    let label = note.label.as_deref().unwrap_or(&note.identifier);
                    self.push_str(&format!("[^{label}]"));
                }
                Node::Delete(delete) => {
                    let range = self.marked(&delete.children);
                    self.out.struck.extend(range);
                }
                Node::Strong(strong) => {
                    let range = self.marked(&strong.children);
                    self.out.strong.extend(range);
                }
                Node::Emphasis(emphasis) => {
                    let range = self.marked(&emphasis.children);
                    self.out.emphasis.extend(range);
                }
                Node::Link(link) => self.link(&link.url, &link.children),
                Node::LinkReference(link) => {
                    let definitions = self.definitions;
                    match definitions.get(&link.identifier) {
                        Some(url) => self.link(url, &link.children),
                        None => self.push(&link.children),
                    }
                }
                other => self.push(other.children().map_or(&[][..], Vec::as_slice)),
            }
        }
    }
}

/// Styled ranges of a text, sorted and without overlap.
type Highlights = Vec<(Range<usize>, HighlightStyle)>;
/// Ranges of a text drawn in another font family.
type FontRanges = Vec<(Range<usize>, SharedString)>;

/// The highlight of each part of `inline`'s text that carries a mark
/// (struck through; bold; italic; a link's colour and underline; a code
/// span's muted background) and the monospace ranges of its code spans.
fn inline_styles(inline: &Inline, colors: &ResultColors) -> (Highlights, FontRanges) {
    let mut cuts: Vec<usize> = inline
        .struck
        .iter()
        .chain(&inline.strong)
        .chain(&inline.emphasis)
        .chain(&inline.code)
        .chain(inline.links.iter().map(|(range, _)| range))
        .flat_map(|range| [range.start, range.end])
        .collect();
    cuts.sort_unstable();
    cuts.dedup();
    let within = |part: &Range<usize>, range: &Range<usize>| {
        range.start <= part.start && part.end <= range.end
    };
    let mut highlights = Vec::new();
    for pair in cuts.windows(2) {
        let part = pair[0]..pair[1];
        let struck = inline.struck.iter().any(|range| within(&part, range));
        let strong = inline.strong.iter().any(|range| within(&part, range));
        let emphasis = inline.emphasis.iter().any(|range| within(&part, range));
        let code = inline.code.iter().any(|range| within(&part, range));
        let linked = inline.links.iter().any(|(range, _)| within(&part, range));
        if !(struck || strong || emphasis || code || linked) {
            continue;
        }
        highlights.push((
            part,
            HighlightStyle {
                font_weight: strong.then_some(FontWeight::SEMIBOLD),
                font_style: emphasis.then_some(FontStyle::Italic),
                color: linked.then_some(colors.link),
                background_color: code.then_some(colors.code_background),
                underline: linked.then_some(UnderlineStyle {
                    thickness: px(1.),
                    color: Some(colors.link),
                    wavy: false,
                }),
                strikethrough: struck.then_some(StrikethroughStyle {
                    thickness: px(1.),
                    color: None,
                }),
                ..HighlightStyle::default()
            },
        ));
    }
    let mono = inline
        .code
        .iter()
        .map(|range| (range.clone(), colors.mono.clone()))
        .collect();
    (highlights, mono)
}

/// The theme's colours and font a result's marks are drawn with.
struct ResultColors {
    link: Hsla,
    ring: Hsla,
    code_background: Hsla,
    mono: SharedString,
}

/// Numbers the nodes of template result `ix` (of the template `name`) as
/// it is drawn: its blocks in reading order, nested ones included, so
/// every ID is unique; its lists and tables, named "<name> list N" and
/// "<name> table N"; and its selectable runs, so a selection across blocks
/// takes them, and Copy gives them, in reading order (runs without an
/// order would tie and copy in any order). Its links open through `open`.
struct ResultCx<'a> {
    prefix: &'static str,
    ix: usize,
    name: &'a str,
    blocks: usize,
    lists: usize,
    tables: usize,
    runs: u64,
    colors: ResultColors,
    open: OpenLink,
}

impl<'a> ResultCx<'a> {
    fn new(ix: usize, name: &'a str, open: OpenLink, cx: &App) -> Self {
        let theme = cx.theme();
        Self {
            prefix: "template",
            ix,
            name,
            blocks: 0,
            lists: 0,
            tables: 0,
            runs: 0,
            colors: ResultColors {
                link: theme.link,
                ring: theme.ring,
                code_background: theme.muted,
                mono: theme.mono_font_family.clone(),
            },
            open,
        }
    }

    /// The next block's number.
    fn block(&mut self) -> usize {
        self.blocks += 1;
        self.blocks - 1
    }

    /// The next run's place among the window's selectable runs.
    fn order(&mut self) -> u64 {
        self.runs += 1;
        ((self.ix as u64 + 1) << 32) | (self.runs - 1)
    }

    /// `template-<part>-<ix>`, the ID stem of a kind of node.
    fn id(&self, part: &str) -> SharedString {
        SharedString::from(format!("{}-{part}-{}", self.prefix, self.ix))
    }

    /// `inline` as the next selectable run, `id`, drawn with its marks; its
    /// links are nodes `template-a-<ix>-<run>-<i>`, named by their words.
    fn text(&mut self, id: impl Into<ElementId>, inline: &Inline) -> RichText {
        let order = self.order();
        let (highlights, mono) = inline_styles(inline, &self.colors);
        let links = inline
            .links
            .iter()
            .map(|(range, url)| RichLink {
                range: range.clone(),
                name: inline.text[range.clone()].to_owned().into(),
                url: url.clone().into(),
            })
            .collect();
        RichText::new(id, inline.text.clone(), order)
            .highlights(highlights)
            .font_families(mono)
            .links(
                SharedString::from(format!("{}-a-{}-{}", self.prefix, self.ix, self.runs - 1)),
                links,
                self.colors.ring,
                self.open.clone(),
            )
    }
}

pub(crate) fn result_document(
    prefix: &'static str,
    ix: usize,
    name: &str,
    blocks: &[ResultBlock],
    open: OpenLink,
    cx: &App,
) -> Vec<AnyElement> {
    let mut rcx = ResultCx::new(ix, name, open, cx);
    rcx.prefix = prefix;
    blocks
        .iter()
        .map(|block| result_block(&mut rcx, block, cx))
        .collect()
}

/// One block of a template result as named nodes: a heading, a selectable
/// paragraph, a code block in the monospace font, a list or a table. Every
/// text is selectable, in reading order, and named by its spoken form
/// ([`Inline::spoken`]).
fn result_block(rcx: &mut ResultCx, block: &ResultBlock, cx: &App) -> AnyElement {
    let j = rcx.block();
    match block {
        ResultBlock::Heading { level, text } => {
            let text_id = (rcx.id("h-text"), j);
            div()
                .id((rcx.id("h"), j))
                .spoken(Role::Heading, text.spoken_in(i18n::locale(cx)))
                .text_role(TextRole::Section)
                .aria_level(level + 1)
                .child(rcx.text(text_id, text))
                .into_any_element()
        }
        ResultBlock::Paragraph(text) => {
            let text_id = (rcx.id("p-text"), j);
            div()
                .id((rcx.id("p"), j))
                .spoken(Role::Label, text.spoken_in(i18n::locale(cx)))
                .text_role(TextRole::Reading)
                .child(rcx.text(text_id, text))
                .into_any_element()
        }
        ResultBlock::Code(text) => code_block(
            (rcx.id("code"), j),
            (rcx.id("code-text"), j),
            text.clone(),
            rcx.order(),
            cx,
        )
        .into_any_element(),
        ResultBlock::List {
            ordered,
            start,
            items,
        } => result_list(rcx, j, *ordered, *start, items, cx),
        ResultBlock::Table { header, rows } => result_table(rcx, j, header, rows, cx),
    }
}

fn result_number(cx: &App, key: Key, name: &str, n: usize) -> String {
    let locale = i18n::locale(cx);
    let number = integer_in(locale, n);
    match key {
        Key::ResultList | Key::ResultTable => {
            i18n::fmt_in(locale, key, &[("name", name), ("n", &number)])
        }
        _ => i18n::fmt_in(locale, key, &[("n", &number)]),
    }
}

/// List `j` of a result: a `List` named "<name> list N" whose items are
/// `ListItem`s named by their text (or "Item K" when they open with no
/// text), each with its place in the list and a decorative marker. The
/// blocks under an item (a nested list, more paragraphs) are drawn inside
/// it, under its text, so they are indented past its marker and a nested
/// list is its item's own.
fn result_list(
    rcx: &mut ResultCx,
    j: usize,
    ordered: bool,
    start: u64,
    items: &[ResultItem],
    cx: &App,
) -> AnyElement {
    rcx.lists += 1;
    let count = items.len();
    let muted = cx.theme().muted_foreground;
    let ix = rcx.ix;
    let item_id = SharedString::from(format!("{}-li-{ix}-{j}", rcx.prefix));
    let text_id = SharedString::from(format!("{}-li-text-{ix}-{j}", rcx.prefix));
    let mut list = div()
        .id((rcx.id("list"), j))
        .spoken(
            Role::List,
            result_number(cx, Key::ResultList, rcx.name, rcx.lists),
        )
        .set_size(count)
        .flex()
        .flex_col()
        .gap_1();
    for (k, item) in items.iter().enumerate() {
        let marker = if ordered {
            format!("{}.", start + k as u64)
        } else {
            "•".to_owned()
        };
        let has_text = !item.text.text.trim().is_empty();
        let name = if has_text {
            item.text.spoken_in(i18n::locale(cx))
        } else {
            result_number(cx, Key::ResultItem, "", k + 1)
        };
        // Named before what it holds, so names are given in reading order.
        let el = div()
            .id((item_id.clone(), k))
            .debug_selector({
                let prefix = rcx.prefix;
                move || format!("{prefix}-li-{ix}-{j}-{k}")
            })
            .spoken(Role::ListItem, name)
            .in_set(k, count)
            .flex()
            .gap_2()
            .child(div().flex_none().text_color(muted).child(marker));
        let mut body = div().flex_1().min_w_0().flex().flex_col().gap_1();
        if has_text {
            body = body.child(rcx.text((text_id.clone(), k), &item.text));
        }
        for block in &item.blocks {
            body = body.child(result_block(rcx, block, cx));
        }
        list = list.child(el.child(body));
    }
    list.into_any_element()
}

/// Table `j` of a result. Rows use their position as the accessible name,
/// such as “Column headers” or “Row N”. Cells and headers use their text.
/// Empty cells show a muted “None” and empty headers use “Column N”.
/// Cell text is selectable in reading order.
fn result_table(
    rcx: &mut ResultCx,
    j: usize,
    header: &[Inline],
    rows: &[Vec<Inline>],
    cx: &App,
) -> AnyElement {
    rcx.tables += 1;
    let theme = cx.theme();
    let (border, muted) = (theme.border, theme.muted_foreground);
    let ix = rcx.ix;
    let columns = header.len();
    let row_id = SharedString::from(format!("{}-tr-{ix}-{j}", rcx.prefix));
    let row = |r: usize, name: String| {
        div()
            .id((row_id.clone(), r))
            .role(Role::Row)
            .aria_label(name)
            .aria_row_index(r + 1)
            .flex()
            .gap_2()
            .py_1()
            .border_b_1()
            .border_color(border)
    };
    let mut table = div()
        .id((rcx.id("table"), j))
        .role(Role::Table)
        .aria_label(result_number(cx, Key::ResultTable, rcx.name, rcx.tables))
        .aria_row_count(rows.len() + 1)
        .aria_column_count(columns)
        .flex()
        .flex_col()
        .text_role(TextRole::Body);
    let header_id = SharedString::from(format!("{}-th-{ix}-{j}", rcx.prefix));
    let header_text_id = SharedString::from(format!("{}-th-text-{ix}-{j}", rcx.prefix));
    let mut header_row =
        row(0, i18n::t(Key::ResultHeaders, cx).to_owned()).font_weight(FontWeight::SEMIBOLD);
    for (c, text) in header.iter().enumerate() {
        let empty = text.text.trim().is_empty();
        let mut cell = div()
            .id((header_id.clone(), c))
            .spoken(
                Role::ColumnHeader,
                if empty {
                    result_number(cx, Key::ResultColumn, "", c + 1)
                } else {
                    text.spoken_in(i18n::locale(cx))
                },
            )
            .aria_column_index(c + 1)
            .flex_1()
            .min_w_0()
            .px_1();
        if !empty {
            cell = cell.child(rcx.text((header_text_id.clone(), c), text));
        }
        header_row = header_row.child(cell);
    }
    table = table.child(header_row);
    for (r, cells) in rows.iter().enumerate() {
        let cell_id = SharedString::from(format!("{}-td-{ix}-{j}-{r}", rcx.prefix));
        let text_id = SharedString::from(format!("{}-td-text-{ix}-{j}-{r}", rcx.prefix));
        let mut el = row(r + 1, result_number(cx, Key::ResultRow, "", r + 1));
        for (c, text) in cells.iter().enumerate() {
            let empty = text.text.trim().is_empty();
            let empty_label = i18n::t(Key::CommonEmptyValue, cx);
            let cell = div()
                .id((cell_id.clone(), c))
                .spoken(
                    Role::Cell,
                    if empty {
                        empty_label.to_owned()
                    } else {
                        text.spoken_in(i18n::locale(cx))
                    },
                )
                .aria_column_index(c + 1)
                .flex_1()
                .min_w_0()
                .px_1();
            el = el.child(if empty {
                cell.text_color(muted).child(empty_label)
            } else {
                cell.child(rcx.text((text_id.clone(), c), text))
            });
        }
        table = table.child(el);
    }
    table.into_any_element()
}

/// A code block: one named node whose lines, exactly as written, can be
/// selected (at `order` among the window's runs), in the theme's monospace
/// font.
fn code_block(
    id: impl Into<ElementId>,
    text_id: impl Into<ElementId>,
    text: String,
    order: u64,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let theme = cx.theme();
    div()
        .id(id)
        .spoken(Role::Label, text.clone())
        .px_2()
        .py_1()
        .rounded(theme.radius)
        .bg(theme.muted)
        .text_role(TextRole::Mono)
        .font_family(theme.mono_font_family.clone())
        .child(SelectableText::new(text_id, text).document_order(order))
}

impl Render for TemplatesTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.window.is_none() {
            self.window = Some(window.window_handle());
            self.subscriptions = vec![
                cx.observe_global::<i18n::ActiveLocale>(|_, cx| cx.notify()),
                cx.observe(&self.state, |this, state, cx| {
                    let state = state.read(cx);
                    let automatic = &state.config().templates.auto;
                    let providers_changed = this
                        .catalog
                        .as_ref()
                        .is_some_and(|(revision, _)| *revision != state.providers_revision());
                    if &this.auto != automatic || providers_changed {
                        this.auto.clone_from(automatic);
                        cx.notify();
                    }
                }),
                cx.observe_window_activation(window, |this, window, cx| {
                    if this.visible && window.is_window_active() {
                        this.reload(cx);
                    }
                }),
            ];
            self.auto
                .clone_from(&self.state.read(cx).config().templates.auto);
        }
        self.load_catalog(cx);
        let theme = cx.theme();
        let mut el = kit::scroll_y("templates-content")
            .track_scroll(&self.scroll)
            .scrolls(!self.embedded)
            .flex()
            .flex_col()
            .when(!self.embedded, |view| view.flex_1().min_h_0().p_4())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .gap_2()
                    .items_start()
                    .child(
                        text_line(
                            "templates-intro",
                            Role::Label,
                            i18n::t(Key::TemplatesIntro, cx),
                        )
                        .w_full()
                        .whitespace_normal()
                        .text_role(TextRole::Caption)
                        .text_color(theme.muted_foreground),
                    )
                    .child(
                        button(
                            "templates-edit",
                            i18n::t(Key::TemplatesEdit, cx),
                            true,
                            cx,
                            |this, _, cx| this.open_settings(SummarySettingsSection::Templates, cx),
                        )
                        .link(),
                    ),
            );
        if self.link_failed {
            // Neither the URL nor the browser’s error belongs in this alert.
            el = el.child(kit::status_line(
                "templates-notice",
                StatusKind::Failed,
                i18n::t(Key::TemplatesLinkFailed, cx),
                cx,
            ));
        }
        match &self.definitions {
            None => {
                return el.child(kit::status_line(
                    "templates-loading",
                    StatusKind::Pending,
                    i18n::t(Key::SettingsTemplatesLoading, cx),
                    cx,
                ));
            }
            Some(Err(e)) => {
                el = el.child(kit::retry_line(
                    "templates-error",
                    list_failure_in(i18n::locale(cx), e),
                    cx,
                    |this, _, cx| this.reload(cx),
                ));
            }
            Some(Ok(_)) => {}
        }
        let can_run = match self.catalog.as_ref().and_then(|(_, lookup)| lookup.peek()) {
            Some(Ok(rows)) if rows.iter().any(is_usable_provider) => true,
            Some(Ok(_)) => {
                el = el.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
                        .child(text_line(
                            "templates-no-provider",
                            Role::Status,
                            i18n::t(Key::TemplatesNoProvider, cx),
                        ))
                        .child(
                            button(
                                "templates-set-up-provider",
                                i18n::t(Key::TemplatesSetup, cx),
                                true,
                                cx,
                                |this, _, cx| {
                                    this.open_settings(SummarySettingsSection::Providers, cx)
                                },
                            )
                            .link(),
                        ),
                );
                false
            }
            Some(Err(error)) => {
                el = el.child(kit::retry_line(
                    "templates-provider-error",
                    crate::views::generate::provider_failure_in(crate::i18n::locale(cx), error),
                    cx,
                    |this, _, cx| {
                        this.state
                            .update(cx, |state, _| state.retry_generation_providers());
                        this.catalog = None;
                        cx.notify();
                    },
                ));
                false
            }
            None => {
                el = el.child(kit::status_line(
                    "templates-provider-loading",
                    StatusKind::Pending,
                    i18n::t(Key::FeedbackGenerationLookupProviders, cx),
                    cx,
                ));
                false
            }
        };
        let rows = self.rows(cx);
        self.mount_rows(&rows, window, cx);
        self.refresh_parsed(&rows, i18n::locale(cx));
        for (ix, row) in rows.iter().enumerate() {
            if let Some(panel) = self
                .panels
                .get(&row.id)
                .filter(|_| !can_run || !row.defined)
            {
                panel
                    .entity
                    .update(cx, |p, cx| p.dismiss_template_options(self.window, cx));
            }
            el = el.child(self.render_row(ix, row, can_run, window, cx));
        }
        el
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use serde_json::json;
    use std::path::Path;

    use super::*;
    use crate::views::person_picker::fixtures;
    use crate::views::template_catalog::test_support::{fake_cli, log};
    use broscribe_core::{Error, Library, templates};
    use std::sync::Arc;

    fn markdown_blocks(source: &str) -> Vec<ResultBlock> {
        parse_blocks(source, |_| None)
    }

    fn result(id: &str, name: &str, markdown: &str) -> TemplateResult {
        serde_json::from_value(json!({
            "template_id": id, "template_name": name, "instructions_sha256": "00",
            "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z", "markdown": markdown
        }))
        .unwrap()
    }

    fn h(level: usize, text: &str) -> ResultBlock {
        ResultBlock::Heading {
            level,
            text: Inline::plain(text),
        }
    }

    fn p(text: &str) -> ResultBlock {
        ResultBlock::Paragraph(Inline::plain(text))
    }

    fn code(text: &str) -> ResultBlock {
        ResultBlock::Code(text.into())
    }

    /// An item with blocks under it.
    fn item(text: &str, blocks: Vec<ResultBlock>) -> ResultItem {
        ResultItem {
            text: Inline::plain(text),
            blocks,
        }
    }

    /// A list of items with only text.
    fn list(ordered: bool, start: u64, items: &[&str]) -> ResultBlock {
        ResultBlock::List {
            ordered,
            start,
            items: items.iter().map(|text| item(text, Vec::new())).collect(),
        }
    }

    fn table(header: &[&str], rows: &[&[&str]]) -> ResultBlock {
        let row = |cells: &[&str]| cells.iter().map(|c| Inline::plain(*c)).collect();
        ResultBlock::Table {
            header: row(header),
            rows: rows.iter().map(|r| row(r)).collect(),
        }
    }

    /// `source`'s blocks with their text only: the marks
    /// ([`Inline`]'s ranges) are left out, for tests about the words.
    fn parsed(source: &str) -> Vec<ResultBlock> {
        fn words(block: ResultBlock) -> ResultBlock {
            let text = |inline: Inline| Inline::plain(inline.text);
            match block {
                ResultBlock::Heading { level, text: t } => ResultBlock::Heading {
                    level,
                    text: text(t),
                },
                ResultBlock::Paragraph(t) => ResultBlock::Paragraph(text(t)),
                ResultBlock::Code(code) => ResultBlock::Code(code),
                ResultBlock::List {
                    ordered,
                    start,
                    items,
                } => ResultBlock::List {
                    ordered,
                    start,
                    items: items
                        .into_iter()
                        .map(|item| ResultItem {
                            text: text(item.text),
                            blocks: item.blocks.into_iter().map(words).collect(),
                        })
                        .collect(),
                },
                ResultBlock::Table { header, rows } => ResultBlock::Table {
                    header: header.into_iter().map(text).collect(),
                    rows: rows
                        .into_iter()
                        .map(|row| row.into_iter().map(text).collect())
                        .collect(),
                },
            }
        }
        markdown_blocks(source).into_iter().map(words).collect()
    }

    /// INS-59: what each block of a result is drawn and read as. As in
    /// CommonMark (and the `TextView` results were drawn with before), a
    /// new bullet character or number delimiter starts a new list.
    #[test]
    fn markdown_results_split_into_headings_paragraphs_and_lists() {
        assert_eq!(
            parsed(
                "# Next steps\n\nAna Example will draft\nthe **plan**.\n\n- Send the agenda\n- Book \
                 the [room](https://example.com/room)\n"
            ),
            [
                h(1, "Next steps"),
                p("Ana Example will draft the plan."),
                list(false, 1, &["Send the agenda", "Book the room"]),
            ]
        );
        assert_eq!(
            parsed(
                "Summary\n=======\n\n## Owners ##\n1. Bia\n   continues here\n\n2) Carla\n\n\
                 Notes\n---\n***\n* a\n+ b\n- `c`\n\n> Quoted \\*text\\*\n\n\
                 ```\ncode line\n```\n\n| Who | What |\n|---|---|\n| Ana | Plan |\n"
            ),
            [
                h(1, "Summary"),
                h(2, "Owners"),
                list(true, 1, &["Bia continues here"]),
                list(true, 2, &["Carla"]),
                h(2, "Notes"),
                list(false, 1, &["a"]),
                list(false, 1, &["b"]),
                list(false, 1, &["c"]),
                p("Quoted *text*"),
                code("code line"),
                table(&["Who", "What"], &[&["Ana", "Plan"]]),
            ]
        );
        // A list after a paragraph, a paragraph after a list, and nothing
        // for blank input or a lone rule.
        assert_eq!(
            parsed("Intro\n- one\n\nAfter"),
            [p("Intro"), list(false, 1, &["one"]), p("After")]
        );
        assert!(parsed("\n  \n---\n").is_empty());
        assert_eq!(parsed("#hashtag"), [p("#hashtag")]);
        // A soft line break is one space, whatever spaces were around it.
        assert_eq!(parsed("one \n  two\r\nthree"), [p("one two three")]);
        // Dollar signs are text, not math.
        assert_eq!(parsed("Costs $5 and $10."), [p("Costs $5 and $10.")]);
    }

    /// INS-59: the result never changes what a meeting's text says. A
    /// closing `#` run needs a space before it; a backslash goes only where
    /// it escapes punctuation; code spans and code blocks are kept as
    /// written (blocks in the monospace font); emphasis marks go but
    /// snake_case stays; a split ordered list keeps counting.
    #[test]
    fn markdown_results_keep_the_text_as_written() {
        // Headings: only a closing run after a space closes.
        assert_eq!(parsed("# C#"), [h(1, "C#")]);
        assert_eq!(parsed("## F# and C# ##"), [h(2, "F# and C#")]);
        assert_eq!(parsed("### foo \\###"), [h(3, "foo ###")]);
        assert_eq!(parsed("# Title #"), [h(1, "Title")]);
        assert!(parsed("# #").is_empty());
        // Backslashes: kept before a letter, dropped before punctuation.
        assert_eq!(
            parsed("Saved to C:\\temp\\notes and \\*not\\* emphasis \\\\ done"),
            [p("Saved to C:\\temp\\notes and *not* emphasis \\ done")]
        );
        // Code spans keep everything inside them.
        assert_eq!(
            parsed("Call `__init__` with `*args` and `` a`b `` or `C:\\temp\\x`."),
            [p("Call __init__ with *args and a`b or C:\\temp\\x.")]
        );
        assert_eq!(parsed("An `unclosed span"), [p("An `unclosed span")]);
        // Emphasis: single and double marks go; words and arithmetic stay.
        assert_eq!(
            parsed(
                "*emphasis*, _x_, **strong**, __strong__ and ***both*** but snake_case_name, \
                 my_var_, 2 * 3 * 4 and a_b stay; foo*bar*baz"
            ),
            [p(
                "emphasis, x, strong, strong and both but snake_case_name, my_var_, 2 * 3 * 4 \
                 and a_b stay; foobarbaz"
            )]
        );
        assert_eq!(
            parsed("- **Ana**: owns `deploy_v2`\n- an *unclosed mark"),
            [list(
                false,
                1,
                &["Ana: owns deploy_v2", "an *unclosed mark"]
            )]
        );
        assert_eq!(
            parsed("See ![the chart](c.png) and [**the plan**](p.md)! [not a link]"),
            [p("See the chart and the plan! [not a link]")]
        );
        // A paragraph between items: the second list counts on from 2; a
        // new delimiter starts a list of its own, from its own number.
        assert_eq!(
            parsed("1. First\n\nA note between.\n\n2. Second\n3. Third\n\n7) Seventh"),
            [
                list(true, 1, &["First"]),
                p("A note between."),
                list(true, 2, &["Second", "Third"]),
                list(true, 7, &["Seventh"]),
            ]
        );
        // Code blocks: every character and indent kept, and their own kind.
        assert_eq!(
            parsed("```rust\nfn __init__(a_b: &str) {\n    *x = \\n; // `C:\\temp`\n}\n```"),
            [code(
                "fn __init__(a_b: &str) {\n    *x = \\n; // `C:\\temp`\n}"
            )]
        );
    }

    /// INS-59: what the hand-written splitter got wrong. Points nested
    /// under a topic stay that topic's own list (the Meeting outline asks
    /// for exactly that); a bracketed time before a link stays text; a
    /// fence closes only on a plain fence at least as long as its own, and
    /// code keeps its trailing whitespace; tables are tables; character
    /// references, autolinks and struck-out text read as their text.
    #[test]
    fn markdown_results_nest_lists_and_keep_code_and_tables() {
        let outline = "- [00:00:05] Kickoff\n  - Goals agreed\n  - Dates set\n\
                       - [00:10:00] Budget\n  - Over by 5%\n";
        assert_eq!(
            parsed(outline),
            [ResultBlock::List {
                ordered: false,
                start: 1,
                items: vec![
                    item(
                        "[00:00:05] Kickoff",
                        vec![list(false, 1, &["Goals agreed", "Dates set"])]
                    ),
                    item("[00:10:00] Budget", vec![list(false, 1, &["Over by 5%"])]),
                ],
            }]
        );
        // A numbered topic with bullets under it is one numbered list.
        assert_eq!(
            parsed("1. Kickoff\n   - Goals agreed\n   - Dates set\n2. Budget\n   - Over"),
            [ResultBlock::List {
                ordered: true,
                start: 1,
                items: vec![
                    item(
                        "Kickoff",
                        vec![list(false, 1, &["Goals agreed", "Dates set"])]
                    ),
                    item("Budget", vec![list(false, 1, &["Over"])]),
                ],
            }]
        );
        // An item's second paragraph stays in it; tasks keep their box.
        assert_eq!(
            parsed("- First\n\n  More about it\n- [x] Sent\n- [ ] Book"),
            [ResultBlock::List {
                ordered: false,
                start: 1,
                items: vec![
                    item("First", vec![p("More about it")]),
                    item("[x] Sent", Vec::new()),
                    item("[ ] Book", Vec::new()),
                ],
            }]
        );
        assert_eq!(
            parsed("[00:01:00] Review [plan](notes.md)"),
            [p("[00:01:00] Review plan")]
        );
        // Fences: a four-backtick fence holds a three-backtick one, a line
        // with an info string does not close, trailing whitespace stays.
        assert_eq!(
            parsed("````\n```\ninner\n```\n````"),
            [code("```\ninner\n```")]
        );
        assert_eq!(
            parsed("```\nfirst\n```python\nsecond\n```"),
            [code("first\n```python\nsecond")]
        );
        assert_eq!(
            parsed("```\nlet a = 1;   \n\tb  \n```"),
            [code("let a = 1;   \n\tb  ")]
        );
        assert_eq!(parsed("~~~\nwhole\n```\n~~~"), [code("whole\n```")]);
        // A table: a short row ends in empty cells; an escaped pipe is text.
        assert_eq!(
            parsed(
                "| Who | What | Due |\n|:--|---|--:|\n| Ana | Plan \\| draft | Fri |\n\
                 | Bia | **Budget** |\n"
            ),
            [table(
                &["Who", "What", "Due"],
                &[&["Ana", "Plan | draft", "Fri"], &["Bia", "Budget", ""]]
            )]
        );
        assert_eq!(
            parsed("Tom &amp; Ana: <https://example.com/a> ~~old~~ new &lt;b&gt;\\\nnext line"),
            [p("Tom & Ana: https://example.com/a old new <b>\nnext line")]
        );
        assert_eq!(
            parsed("Seen in the notes[^1].\n\n[^1]: The shared folder."),
            [p("Seen in the notes[^1]."), p("[^1]: The shared folder.")]
        );
    }

    /// INS-59: struck-out text, code spans and links to web addresses keep
    /// their marks, and the name of the block that holds them says what
    /// the marks show: "(deleted)" after struck-out text, "(link)" after a
    /// link that opens. A link elsewhere (relative, email, another scheme)
    /// is only its words.
    #[test]
    fn results_keep_struck_text_code_spans_and_web_links() {
        let marked = |source: &str| match markdown_blocks(source).as_slice() {
            [ResultBlock::Paragraph(inline), ..] => inline.clone(),
            other => panic!("{other:?}"),
        };
        // The words under each range.
        let words = |inline: &Inline, ranges: &[Range<usize>]| {
            ranges
                .iter()
                .map(|range| inline.text[range.clone()].to_owned())
                .collect::<Vec<_>>()
        };
        let ship = marked("Ship ~~Friday~~ Monday");
        assert_eq!(ship.text, "Ship Friday Monday");
        assert_eq!(words(&ship, &ship.struck), ["Friday"]);
        assert!(ship.code.is_empty() && ship.links.is_empty());
        assert_eq!(ship.spoken_in(Locale::EnUs), "Ship Friday (deleted) Monday");

        let plan = marked(
            "Read the [plan](https://example.com/plan), run `make test`, see [notes](notes.md).",
        );
        assert_eq!(plan.text, "Read the plan, run make test, see notes.");
        assert_eq!(plan.links, [(9..13, "https://example.com/plan".to_owned())]);
        assert_eq!(&plan.text[plan.code[0].clone()], "make test");
        assert!(plan.struck.is_empty());
        assert_eq!(
            plan.spoken_in(Locale::EnUs),
            "Read the plan (link), run make test, see notes."
        );

        // Autolinks, bare web addresses and reference links open; email,
        // relative and other schemes stay text.
        let all = marked(
            "<https://example.com/a>, www.example.com, [doc][d], <ana@example.com>, \
             [x](ftp://example.com/x), [y](javascript:alert), [z](/plan)\n\n\
             [d]: http://example.com/doc",
        );
        let opened: Vec<(&str, &str)> = all
            .links
            .iter()
            .map(|(range, url)| (&all.text[range.clone()], url.as_str()))
            .collect();
        assert_eq!(
            opened,
            [
                ("https://example.com/a", "https://example.com/a"),
                ("www.example.com", "http://www.example.com"),
                ("doc", "http://example.com/doc"),
            ]
        );

        // A struck link carries both marks and both cues.
        let both = marked("~~[old plan](https://example.com/old)~~ kept");
        assert_eq!(words(&both, &both.struck), ["old plan"]);
        assert_eq!(both.links, [(0..8, "https://example.com/old".to_owned())]);
        assert_eq!(
            both.spoken_in(Locale::EnUs),
            "old plan (link) (deleted) kept"
        );

        // Marks in headings, after a task's box and in table cells.
        let blocks = markdown_blocks(
            "# ~~Draft~~ Plan\n\n- [x] Send the [agenda](https://example.com/a)\n\n\
             | Doc |\n|---|\n| <https://example.com/d> |\n",
        );
        let [
            ResultBlock::Heading { text: heading, .. },
            ResultBlock::List { items, .. },
            ResultBlock::Table { rows, .. },
        ] = blocks.as_slice()
        else {
            panic!("{blocks:?}");
        };
        assert_eq!(heading.spoken_in(Locale::EnUs), "Draft (deleted) Plan");
        assert_eq!(items[0].text.text, "[x] Send the agenda");
        assert_eq!(
            items[0].text.links,
            [(13..19, "https://example.com/a".to_owned())]
        );
        assert_eq!(
            items[0].text.spoken_in(Locale::EnUs),
            "[x] Send the agenda (link)"
        );
        assert_eq!(
            rows[0][0].spoken_in(Locale::EnUs),
            "https://example.com/d (link)"
        );
    }

    /// INS-59: raw HTML comments are hidden, as `TextView` hid them, and
    /// the space around an inline one is one space; other raw HTML, and a
    /// comment never closed, stay as written.
    #[test]
    fn raw_html_comments_are_hidden() {
        assert_eq!(
            parsed(
                "<!-- generated by a template -->\n\n# Notes\n\n\
                 Text <!-- inline --> more <b>bold</b>\n\n<!-- a -->\n<div>kept</div>\n\n\
                 <!-- unclosed"
            ),
            [
                h(1, "Notes"),
                p("Text more <b>bold</b>"),
                p("<div>kept</div>"),
                p("<!-- unclosed"),
            ]
        );
        assert_eq!(
            parsed("- <!-- hidden --> First\n- Second <!-- hidden -->"),
            [list(false, 1, &["First", "Second"])]
        );
    }

    /// INS-59: how the marks are drawn: struck-out text struck through, a
    /// link in the link colour and underlined, a code span on the muted
    /// background in the monospace font, strong text bold and emphasised
    /// text italic, as `TextView` drew them; a part with two marks has
    /// both. Bold and italic are only drawn: the block reads the words.
    #[test]
    fn marks_are_drawn_struck_through_underlined_and_in_monospace() {
        let colors = ResultColors {
            link: gpui::blue(),
            ring: gpui::red(),
            code_background: gpui::green(),
            mono: "Synthetic Mono".into(),
        };
        let blocks = markdown_blocks(
            "Ship ~~Friday~~ Monday, read the [plan](https://example.com/plan), run `make test`, \
             ~~[old](https://example.com/old)~~.",
        );
        let [ResultBlock::Paragraph(inline)] = blocks.as_slice() else {
            panic!("one paragraph: {blocks:?}");
        };
        let (highlights, mono) = inline_styles(inline, &colors);
        let parts: Vec<(&str, bool, bool, Option<gpui::Hsla>)> = highlights
            .iter()
            .map(|(range, style)| {
                assert_eq!(style.underline.is_some(), style.color.is_some());
                (
                    &inline.text[range.clone()],
                    style.strikethrough.is_some(),
                    style.underline.is_some(),
                    style.background_color,
                )
            })
            .collect();
        assert_eq!(
            parts,
            [
                ("Friday", true, false, None),
                ("plan", false, true, None),
                ("make test", false, false, Some(gpui::green())),
                ("old", true, true, None),
            ]
        );
        let link = &highlights[1].1;
        assert_eq!(link.color, Some(gpui::blue()));
        assert_eq!(
            link.underline.map(|u| (u.color, u.wavy)),
            Some((Some(gpui::blue()), false))
        );
        assert_eq!(
            mono.iter()
                .map(|(range, family)| (&inline.text[range.clone()], family.as_ref()))
                .collect::<Vec<_>>(),
            [("make test", "Synthetic Mono")]
        );
        assert!(
            highlights
                .iter()
                .all(|(_, style)| style.font_weight.is_none() && style.font_style.is_none())
        );

        let blocks = markdown_blocks(
            "A **bold** and *slanted* ***both*** [**link**](https://example.com/l) __word__",
        );
        let [ResultBlock::Paragraph(inline)] = blocks.as_slice() else {
            panic!("one paragraph: {blocks:?}");
        };
        assert_eq!(inline.text, "A bold and slanted both link word");
        assert_eq!(
            inline.spoken_in(Locale::EnUs),
            "A bold and slanted both link (link) word"
        );
        let (highlights, _) = inline_styles(inline, &colors);
        let bold = Some(FontWeight::SEMIBOLD);
        let italic = Some(FontStyle::Italic);
        assert_eq!(
            highlights
                .iter()
                .map(|(range, style)| (
                    &inline.text[range.clone()],
                    style.font_weight,
                    style.font_style,
                    style.underline.is_some()
                ))
                .collect::<Vec<_>>(),
            [
                ("bold", bold, None, false),
                ("slanted", None, italic, false),
                ("both", bold, italic, false),
                ("link", bold, None, true),
                ("word", bold, None, false),
            ]
        );
    }

    /// INS-59: a code block is drawn in the theme's monospace font, as one
    /// named node.
    #[gpui::test]
    fn code_blocks_keep_the_monospace_font(cx: &mut TestAppContext) {
        cx.update(gpui::init);
        cx.update(|cx| {
            let mono = cx.theme().mono_font_family.clone();
            let mut block = code_block("code", "code-text", "let a_b = 1;".to_owned(), 1, cx);
            assert_eq!(gpui::Styled::style(&mut block).text.font_family, Some(mono));
            assert_eq!(
                crate::ui::a11y_name(&block),
                Some(("code".to_owned(), Role::Label, "let a_b = 1;".to_owned()))
            );
        });
    }

    /// Drags across a result of `source` drawn 400 px wide, from the left
    /// edge of its first block to the right edge of its last, in a window
    /// built like BroScribe's (gpui-component's `Root`, which draws the
    /// selection layer and answers Edit › Copy), then copies through the
    /// menu's Copy. Returns the selected text and what the clipboard holds.
    fn select_and_copy(cx: &mut TestAppContext, source: &'static str) -> (String, Option<String>) {
        use gpui::base::TextSelection;
        use gpui::component::input::Copy;
        use gpui::{Modifiers, MouseButton, point};

        /// A result under the control that opened it (in the app, the
        /// row's Show button, which a click focuses).
        struct Result(gpui::FocusHandle, &'static str);
        impl Render for Result {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let mut rcx = ResultCx::new(0, "Notes", Rc::new(|_, _, _| {}), cx);
                div()
                    .id("show")
                    .track_focus(&self.0)
                    .w(px(400.))
                    .flex()
                    .flex_col()
                    .children(
                        markdown_blocks(self.1)
                            .iter()
                            .enumerate()
                            .map(|(j, block)| {
                                div()
                                    .debug_selector(move || format!("block-{j}"))
                                    .child(result_block(&mut rcx, block, cx))
                            })
                            .collect::<Vec<_>>(),
                    )
            }
        }

        cx.update(gpui::init);
        let last = markdown_blocks(source).len() - 1;
        let focus = cx.update(|cx| cx.focus_handle());
        let (_, cx) = cx.add_window_view({
            let focus = focus.clone();
            move |window, cx| {
                let view = cx.new(|_| Result(focus, source));
                gpui::component::Root::new(view, window, cx)
            }
        });
        cx.update(|window, cx| {
            window.focus(&focus, cx);
            window.draw(cx).clear(cx);
        });
        let start = cx
            .debug_bounds("block-0")
            .expect("the first block is drawn");
        let last: &'static str = Box::leak(format!("block-{last}").into_boxed_str());
        let end = cx.debug_bounds(last).expect("the last block is drawn");
        cx.simulate_mouse_down(
            point(start.left() + px(1.), start.top() + px(2.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_move(
            point(end.right() - px(1.), end.bottom() - px(2.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            point(end.right() - px(1.), end.bottom() - px(2.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        let selected = cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            TextSelection::selected_text(window, cx)
        });
        // The menu's Copy, as the menu bar dispatches it.
        cx.dispatch_action(Copy);
        cx.run_until_parked();
        (
            selected,
            cx.read_from_clipboard().and_then(|item| item.text()),
        )
    }

    /// INS-59: a selection that starts in a result's heading runs on into
    /// the paragraph under it, and Edit › Copy copies both.
    #[gpui::test]
    fn a_selection_runs_from_a_heading_into_its_paragraph(cx: &mut TestAppContext) {
        let both = "Next steps\nAna Example will draft the plan.";
        assert_eq!(
            select_and_copy(cx, "# Next steps\n\nAna Example will draft the plan."),
            (both.to_owned(), Some(both.to_owned()))
        );
    }

    /// INS-59: links and struck-out text do not break a selection: one
    /// that starts before a paragraph's link and ends after it, past
    /// struck-out text and a code span, takes the whole paragraph's words
    /// as shown, and Edit › Copy copies them.
    #[gpui::test]
    fn a_selection_runs_across_links_and_struck_text(cx: &mut TestAppContext) {
        let shown = "Ship Friday Monday: read the plan, run make test.\nNext";
        assert_eq!(
            select_and_copy(
                cx,
                "Ship ~~Friday~~ Monday: read the [plan](https://example.com/plan), run \
                 `make test`.\n\nNext"
            ),
            (shown.to_owned(), Some(shown.to_owned()))
        );
    }

    /// INS-59: the Meeting outline's topics hold their points as lists of
    /// their own, drawn inside the topic and indented under its text, and
    /// read so: the nested list is named and sits in its topic's item, its
    /// points in it, and the outer list holds only the topics. A table is a
    /// table of rows and cells named by their text. Copy still gives the
    /// Markdown source.
    #[gpui::test]
    fn outline_topics_hold_their_points_and_tables_read_as_tables(cx: &mut TestAppContext) {
        use crate::ui::{a11y_tree, spoken_log};

        const OUTLINE: &str = "- [00:00:05] Kickoff\n  - Goals agreed\n  - Dates set\n\
                               - [00:10:00] Budget\n  - Over by 5%\n";
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        let mut meeting = seed(&lib, &s.meeting, &data_dir);
        meeting
            .template_results
            .push(result("meeting-outline", "Meeting outline", OUTLINE));
        meeting.template_results.push(result(
            "meeting-notes",
            "Meeting notes",
            "| Who | What |\n|---|---|\n| Ana Example | Plan |\n| Bia Example | |\n",
        ));
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let window = cx.add_window({
            let app = app.clone();
            let id = s.meeting.clone();
            move |_, _| TemplatesTab::new(app, id)
        });
        window
            .update(cx, |tab, _, cx| {
                tab.set_meeting(meeting, PeopleLookup::default(), cx)
            })
            .unwrap();
        cx.run_until_parked();
        let rows = window.update(cx, |tab, _, cx| tab.rows(cx)).unwrap();
        let outline = rows.iter().position(|r| r.id == "meeting-outline").unwrap();
        let notes = rows.iter().position(|r| r.id == "meeting-notes").unwrap();

        // What is named, in reading order.
        let named = window
            .update(cx, |tab, window, cx| {
                spoken_log::while_building(|| Render::render(tab, window, cx)).1
            })
            .unwrap();
        let node = |id: String, role: Role, text: &str| (id, role, text.to_owned());
        let of = |prefixes: &[String]| {
            named
                .iter()
                .filter(|(id, ..)| prefixes.iter().any(|p| id.starts_with(p.as_str())))
                .cloned()
                .collect::<Vec<_>>()
        };
        let o = outline;
        assert_eq!(
            of(&[format!("template-list-{o}-"), format!("template-li-{o}-")]),
            [
                node(
                    format!("template-list-{o}-0"),
                    Role::List,
                    "Meeting outline list 1"
                ),
                node(
                    format!("template-li-{o}-0-0"),
                    Role::ListItem,
                    "[00:00:05] Kickoff"
                ),
                node(
                    format!("template-list-{o}-1"),
                    Role::List,
                    "Meeting outline list 2"
                ),
                node(
                    format!("template-li-{o}-1-0"),
                    Role::ListItem,
                    "Goals agreed"
                ),
                node(format!("template-li-{o}-1-1"), Role::ListItem, "Dates set"),
                node(
                    format!("template-li-{o}-0-1"),
                    Role::ListItem,
                    "[00:10:00] Budget"
                ),
                node(
                    format!("template-list-{o}-2"),
                    Role::List,
                    "Meeting outline list 3"
                ),
                node(format!("template-li-{o}-2-0"), Role::ListItem, "Over by 5%"),
            ]
        );
        let n = notes;
        assert_eq!(
            of(&[format!("template-th-{n}-"), format!("template-td-{n}-")]),
            [
                node(format!("template-th-{n}-0-0"), Role::ColumnHeader, "Who"),
                node(format!("template-th-{n}-0-1"), Role::ColumnHeader, "What"),
                node(format!("template-td-{n}-0-0-0"), Role::Cell, "Ana Example"),
                node(format!("template-td-{n}-0-0-1"), Role::Cell, "Plan"),
                node(format!("template-td-{n}-0-1-0"), Role::Cell, "Bia Example"),
                node(format!("template-td-{n}-0-1-1"), Role::Cell, "None"),
            ]
        );

        // The accessibility tree GPUI builds from them.
        let tree = cx
            .update_window(window.into(), |_, window, cx| {
                a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        let find = |id: String| tree.find(&id);
        let topics = find(format!("template-list-{o}-0"));
        let kickoff = find(format!("template-li-{o}-0-0"));
        let budget = find(format!("template-li-{o}-0-1"));
        let points = find(format!("template-list-{o}-1"));
        assert_eq!(tree.read(topics), ("List", "Meeting outline list 1"));
        assert_eq!(tree.nodes[topics].children, [kickoff, budget], "{tree:?}");
        assert_eq!(tree.read(points), ("List", "Meeting outline list 2"));
        assert_eq!(tree.parent(points), Some(kickoff), "{tree:?}");
        assert_eq!(
            tree.nodes[points].children,
            [
                find(format!("template-li-{o}-1-0")),
                find(format!("template-li-{o}-1-1"))
            ]
        );
        assert_eq!(
            tree.parent(find(format!("template-list-{o}-2"))),
            Some(budget)
        );
        let table = find(format!("template-table-{n}-0"));
        assert_eq!(tree.read(table), ("Table", "Meeting notes table 1"));
        let children = |ix: usize| {
            tree.nodes[ix]
                .children
                .iter()
                .map(|&c| tree.read(c))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            children(table),
            [
                ("Row", "Column headers"),
                ("Row", "Row 1"),
                ("Row", "Row 2")
            ]
        );
        let row = |r: usize| children(tree.nodes[table].children[r]);
        assert_eq!(row(0), [("ColumnHeader", "Who"), ("ColumnHeader", "What")]);
        assert_eq!(row(1), [("Cell", "Ana Example"), ("Cell", "Plan")]);
        assert_eq!(row(2), [("Cell", "Bia Example"), ("Cell", "None")]);
        for result in [outline, notes] {
            let article = find(format!("template-result-{result}"));
            assert!(tree.unnamed_under(article).is_empty(), "{tree:?}");
            assert!(
                tree.names_repeated_from_ancestors(article).is_empty(),
                "{tree:?}"
            );
        }

        // Copy gives the Markdown as written, nesting and all (the stored
        // result's final line break aside).
        window
            .update(cx, |tab, _, cx| tab.copy("meeting-outline", cx))
            .unwrap();
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some(OUTLINE.trim_end())
        );

        // Drawn: each point under its topic's text, indented past its
        // marker, before the next topic.
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        let mut bounds = |id: String| {
            // `debug_bounds` takes a static selector.
            let id: &'static str = Box::leak(id.into_boxed_str());
            cx.debug_bounds(id)
                .unwrap_or_else(|| panic!("{id} is not drawn"))
        };
        let kickoff = bounds(format!("template-li-{o}-0-0"));
        let goals = bounds(format!("template-li-{o}-1-0"));
        let dates = bounds(format!("template-li-{o}-1-1"));
        let budget = bounds(format!("template-li-{o}-0-1"));
        assert!(goals.left() > kickoff.left(), "{goals:?} {kickoff:?}");
        assert_eq!(dates.left(), goals.left());
        assert!(goals.top() > kickoff.top() && dates.bottom() <= kickoff.bottom());
        assert!(budget.top() >= dates.bottom());
        assert_eq!(budget.left(), kickoff.left());
    }

    /// INS-59: a result's link to a web address is a `Link` node named by
    /// its words, inside its paragraph or list item, which reads "(link)"
    /// after them (and "(deleted)" after struck-out text). A click, or
    /// Enter once the link has focus, opens it through the platform's
    /// browser launcher, once per press of Enter (key down and key up, as
    /// the platform sends them); Space opens nothing; Tab moves on to the
    /// next link. A relative link is only text, with no node.
    #[gpui::test]
    fn web_links_in_results_open_through_the_browser_launcher(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeBrowserLauncher;

        use crate::ui::a11y_tree;

        const NOTES: &str = "Ship ~~Friday~~ Monday: read the [plan](https://example.com/plan) \
                             and [notes](notes.md).\n\n- See the [agenda](https://example.com/agenda)\n";
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let browser = Arc::new(FakeBrowserLauncher::default());
        app.update(cx, |s, _| s.set_browser(browser.clone()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        let mut meeting = seed(&lib, &s.meeting, &data_dir);
        meeting
            .template_results
            .push(result("meeting-notes", "Meeting notes", NOTES));
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let window = cx.add_window({
            let app = app.clone();
            let id = s.meeting.clone();
            move |_, _| TemplatesTab::new(app, id)
        });
        window
            .update(cx, |tab, _, cx| {
                tab.set_meeting(meeting, PeopleLookup::default(), cx)
            })
            .unwrap();
        cx.run_until_parked();
        let rows = window.update(cx, |tab, _, cx| tab.rows(cx)).unwrap();
        let n = rows.iter().position(|r| r.id == "meeting-notes").unwrap();

        let tree = cx
            .update_window(window.into(), |_, window, cx| {
                a11y_tree::draw_and_read(window, cx)
            })
            .unwrap();
        let article = tree.find(&format!("template-result-{n}"));
        let paragraph = tree.find(&format!("template-p-{n}-0"));
        let item = tree.find(&format!("template-li-{n}-1-0"));
        assert_eq!(
            tree.read(paragraph),
            (
                "Label",
                "Ship Friday (deleted) Monday: read the plan (link) and notes."
            )
        );
        assert_eq!(tree.read(item), ("ListItem", "See the agenda (link)"));
        let links: Vec<(&str, Option<usize>, Option<&str>)> = tree
            .subtree(article)
            .into_iter()
            .filter(|&ix| tree.nodes[ix].role == "Link")
            .map(|ix| {
                (
                    tree.read(ix).1,
                    tree.parent(ix),
                    tree.nodes[ix].element_id.as_deref(),
                )
            })
            .collect();
        let (plan_id, agenda_id) = (format!("template-a-{n}-0-0"), format!("template-a-{n}-1-0"));
        assert_eq!(
            links,
            [
                ("plan", Some(paragraph), Some(plan_id.as_str())),
                ("agenda", Some(item), Some(agenda_id.as_str())),
            ],
            "{tree:?}"
        );
        assert!(tree.unnamed_under(article).is_empty(), "{tree:?}");
        assert!(
            tree.names_repeated_from_ancestors(article).is_empty(),
            "{tree:?}"
        );

        let opened = || browser.opened.lock().unwrap().clone();
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        // `debug_bounds` takes a static selector.
        let plan: &'static str = Box::leak(plan_id.into_boxed_str());
        let bounds = cx.debug_bounds(plan).expect("the link is drawn");
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(opened(), ["https://example.com/plan"]);
        // The click focused the link: pressing and releasing Enter opens it
        // again, once (GPUI's keyboard click on the release opens
        // nothing); a held Enter's repeats open nothing more; Space opens
        // nothing; Tab moves on.
        press(&mut cx, "enter");
        assert_eq!(opened(), ["https://example.com/plan"; 2]);
        key(&mut cx, "enter", Key::Down);
        key(&mut cx, "enter", Key::Repeat);
        key(&mut cx, "enter", Key::Repeat);
        key(&mut cx, "enter", Key::Up);
        assert_eq!(opened(), ["https://example.com/plan"; 3]);
        press(&mut cx, "space");
        assert_eq!(opened(), ["https://example.com/plan"; 3]);
        cx.update(|window, cx| window.focus_next(cx));
        press(&mut cx, "enter");
        assert_eq!(
            opened(),
            [
                "https://example.com/plan",
                "https://example.com/plan",
                "https://example.com/plan",
                "https://example.com/agenda"
            ]
        );
        let notice = cx.update(|window, cx| {
            window
                .root::<TemplatesTab>()
                .flatten()
                .is_some_and(|tab| tab.read(cx).link_failed)
        });
        assert!(!notice, "nothing failed");
    }

    /// A link that wraps can be clicked on every row it spans, while it
    /// stays one `Link` node and one tab stop, on its first row.
    #[gpui::test]
    fn a_wrapped_link_opens_from_each_of_its_rows(cx: &mut TestAppContext) {
        use std::cell::RefCell;

        use crate::ui::a11y_tree;

        const SOURCE: &str = "Before [the synthetic planning document for the next quarter]\
                              (https://example.com/plan) after.";
        type Opened = Rc<RefCell<Vec<String>>>;
        struct Narrow(Opened);
        impl Render for Narrow {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let opened = self.0.clone();
                let open: OpenLink = Rc::new(move |url, _, _| opened.borrow_mut().push(url.into()));
                let mut rcx = ResultCx::new(0, "Notes", open, cx);
                div().id("narrow").w(px(160.)).children(
                    markdown_blocks(SOURCE)
                        .iter()
                        .map(|block| result_block(&mut rcx, block, cx))
                        .collect::<Vec<_>>(),
                )
            }
        }

        cx.update(gpui::init);
        let opened = Opened::default();
        let (_, cx) = cx.add_window_view({
            let opened = opened.clone();
            move |_, _| Narrow(opened)
        });
        let tree = cx.update(a11y_tree::draw_and_read);
        let links: Vec<usize> = (0..tree.nodes.len())
            .filter(|&ix| tree.nodes[ix].role == "Link")
            .collect();
        assert_eq!(links.len(), 1, "{tree:?}");
        assert_eq!(
            tree.read(links[0]),
            (
                "Link",
                "the synthetic planning document for the next quarter"
            )
        );
        assert_eq!(tree.parent(links[0]), Some(tree.find("template-p-0-0")));
        let first = cx.debug_bounds("template-a-0-0-0").expect("the first row");
        let second = cx
            .debug_bounds("template-a-0-0-0-row-1")
            .expect("the link wraps onto a second row");
        assert!(second.top() >= first.bottom(), "{first:?} {second:?}");
        cx.simulate_click(second.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_click(first.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(*opened.borrow(), ["https://example.com/plan"; 2]);
    }

    /// A key event as the platform sends it.
    #[derive(Clone, Copy)]
    enum Key {
        Down,
        /// A key-down repeated while the key is held.
        Repeat,
        Up,
    }

    /// Sends `key` ("enter", "space") through the window's event dispatch
    /// as the platform does: key down and key up are separate events,
    /// which `simulate_keystrokes` (key down only) does not send.
    fn key(cx: &mut gpui::VisualTestContext, key: &'static str, event: Key) {
        use gpui::InputEvent as _;

        let keystroke = gpui::Keystroke::parse(key).unwrap();
        let input = match event {
            Key::Down | Key::Repeat => gpui::KeyDownEvent {
                keystroke,
                is_held: matches!(event, Key::Repeat),
                prefer_character_input: false,
            }
            .to_platform_input(),
            Key::Up => gpui::KeyUpEvent { keystroke }.to_platform_input(),
        };
        cx.update(|window, cx| {
            window.dispatch_event(input, cx);
        });
        cx.run_until_parked();
    }

    /// Presses and releases `key`.
    fn press(cx: &mut gpui::VisualTestContext, name: &'static str) {
        key(cx, name, Key::Down);
        key(cx, name, Key::Up);
    }

    /// A window built like BroScribe's (gpui-component's `Root`, which
    /// draws the window's text selection layer and answers Edit › Copy)
    /// holding the Templates tab of a meeting whose "Meeting notes" result
    /// is `notes`, opened, with `browser` as the platform's browser
    /// launcher. Returns the window, the tab and the result's row.
    fn notes_in_a_window(
        cx: &mut TestAppContext,
        dir: &Path,
        notes: &str,
        browser: Arc<dyn broscribe_platform::BrowserLauncher>,
    ) -> (gpui::VisualTestContext, Entity<TemplatesTab>, usize) {
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir, fake_cli(dir));
        app.update(cx, |s, _| s.set_browser(browser));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        let mut meeting = seed(&lib, &s.meeting, &data_dir);
        meeting
            .template_results
            .push(result("meeting-notes", "Meeting notes", notes));
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let tab = cx.new(|_| TemplatesTab::new(app.clone(), s.meeting.clone()));
        let window = cx.add_window({
            let tab = tab.clone();
            move |window, cx| gpui::component::Root::new(tab, window, cx)
        });
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        tab.update(&mut cx, |tab, cx| {
            tab.set_meeting(meeting, PeopleLookup::default(), cx)
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let n = tab
            .update(&mut cx, |tab, cx| tab.rows(cx))
            .iter()
            .position(|r| r.id == "meeting-notes")
            .unwrap();
        (cx, tab, n)
    }

    /// INS-59: dragging across words inside a link selects them and opens
    /// nothing: Edit › Copy copies the words, and the browser launcher was
    /// never called. A plain click still opens the link once. A double
    /// click opens it on its first click only; its second selects a word.
    #[gpui::test]
    fn selecting_a_links_words_does_not_open_it(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeBrowserLauncher;
        use gpui::base::TextSelection;
        use gpui::component::input::Copy;
        use gpui::{Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, point};

        let dir = tempfile::tempdir().unwrap();
        let browser = Arc::new(FakeBrowserLauncher::default());
        let (mut cx, _, n) = notes_in_a_window(
            cx,
            dir.path(),
            "Read [the synthetic plan](https://example.com/plan) today.",
            browser.clone(),
        );
        let opened = || browser.opened.lock().unwrap().clone();
        let id: &'static str = Box::leak(format!("template-a-{n}-0-0").into_boxed_str());
        let link = cx.debug_bounds(id).expect("the link is drawn");
        let y = link.center().y;

        cx.simulate_mouse_down(
            point(link.left() + px(1.), y),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_move(
            point(link.right() - px(1.), y),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            point(link.right() - px(1.), y),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.run_until_parked();
        cx.dispatch_action(Copy);
        cx.run_until_parked();
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()),
            Some("the synthetic plan".to_owned())
        );
        assert!(opened().is_empty(), "{:?}", opened());

        cx.simulate_click(link.center(), Modifiers::none());
        cx.run_until_parked();
        assert_eq!(opened(), ["https://example.com/plan"]);

        let at = link.center();
        for click_count in [1, 2] {
            cx.simulate_event(MouseDownEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Modifiers::default(),
                click_count,
                first_mouse: false,
            });
            cx.simulate_event(MouseUpEvent {
                button: MouseButton::Left,
                position: at,
                modifiers: Modifiers::default(),
                click_count,
            });
        }
        cx.run_until_parked();
        assert_eq!(opened(), ["https://example.com/plan"; 2]);
        let word = cx.update(|window, cx| {
            window.draw(cx).clear(cx);
            TextSelection::selected_text(window, cx)
        });
        assert!(
            ["the", "synthetic", "plan"].contains(&word.as_str()),
            "{word:?}"
        );
    }

    /// What `tracing` wrote on this thread while `run` ran.
    fn logged(run: impl FnOnce()) -> String {
        use std::sync::Mutex;

        #[derive(Clone, Default)]
        struct Lines(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let lines = Lines::default();
        let sink = lines.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || sink.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, run);
        String::from_utf8(lines.0.lock().unwrap().clone()).unwrap()
    }

    /// INS-59: a link that does not open shows the fixed alert "Couldn't
    /// open this link in your browser.", with no address. The launcher's
    /// error quotes the address, as macOS's does, and the address carries
    /// a synthetic private query string behind the words "plan"; neither
    /// the alert, any node of the window nor the log holds it. The log
    /// says a link failed and gives the error's code.
    #[gpui::test]
    fn a_link_that_fails_to_open_shows_no_address(cx: &mut TestAppContext) {
        use crate::ui::a11y_tree;

        const SECRET: &str = "synthetic-private-query";
        struct FailingLauncher;
        impl broscribe_platform::BrowserLauncher for FailingLauncher {
            fn open(&self, url: &str) -> broscribe_platform::Result<()> {
                Err(Error::Internal(format!("the system could not open {url}")))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (mut cx, tab, n) = notes_in_a_window(
            cx,
            dir.path(),
            "Read the [plan](https://example.com/plan?token=synthetic-private-query).",
            Arc::new(FailingLauncher),
        );
        let id: &'static str = Box::leak(format!("template-a-{n}-0-0").into_boxed_str());
        let link = cx.debug_bounds(id).expect("the link is drawn");
        let log = logged(|| {
            cx.simulate_click(link.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        });
        assert!(log.contains("a template link could not be opened"), "{log}");
        assert!(log.contains("internal"), "{log}");
        assert!(
            !log.contains(SECRET) && !log.contains("example.com"),
            "{log}"
        );

        assert!(tab.read_with(&cx, |tab, _| tab.link_failed));
        let tree = cx.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("templates-notice")),
            ("Alert", "Couldn't open this link in your browser.")
        );
        assert!(
            tree.nodes.iter().all(|node| !node.name.contains(SECRET)),
            "{tree:?}"
        );
    }

    /// Redrawing an open result (a playback tick, any notify) does not
    /// parse its Markdown again; new Markdown is parsed once, and a closed
    /// result is not parsed at all.
    #[gpui::test]
    fn a_result_is_parsed_again_only_when_its_markdown_changes(cx: &mut TestAppContext) {
        use crate::ui::spoken_log;
        #[cfg(debug_assertions)]
        use broscribe_core::index::windows::window_revisions;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        let mut meeting = seed(&lib, &s.meeting, &data_dir);
        meeting.template_results.push(result(
            "meeting-notes",
            "Meeting notes",
            "# Plan\n\nShip ~~Friday~~ Monday.",
        ));
        let revision = broscribe_core::index::meeting_window_revision(&meeting);
        for result in &mut meeting.template_results {
            result.revision = revision.clone();
        }
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let window = cx.add_window({
            let app = app.clone();
            let id = s.meeting.clone();
            move |_, _| TemplatesTab::new(app, id)
        });
        window
            .update(cx, |tab, _, cx| {
                tab.set_meeting(meeting.clone(), PeopleLookup::default(), cx)
            })
            .unwrap();
        cx.run_until_parked();
        let draw = |cx: &mut TestAppContext| {
            window.update(cx, |_, _, cx| cx.notify()).unwrap();
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
        };
        window
            .update(cx, |tab, _, cx| tab.toggle("meeting-notes", cx))
            .unwrap();
        draw(cx);
        let closed = parse_count();
        draw(cx);
        assert_eq!(parse_count(), closed, "a closed result is not parsed");

        window
            .update(cx, |tab, _, cx| tab.toggle("meeting-notes", cx))
            .unwrap();
        cx.run_until_parked();
        draw(cx);
        let opened = parse_count();
        assert_eq!(opened, closed + 1);
        #[cfg(debug_assertions)]
        let hashed = window_revisions();
        for _ in 0..4 {
            draw(cx);
        }
        assert_eq!(parse_count(), opened, "redraws parse nothing");
        #[cfg(debug_assertions)]
        assert_eq!(window_revisions(), hashed, "redraws hash no transcript");

        meeting.template_results.last_mut().unwrap().markdown = "# Plan\n\nShip Tuesday.".into();
        window
            .update(cx, |tab, _, cx| {
                tab.set_meeting(meeting.clone(), PeopleLookup::default(), cx)
            })
            .unwrap();
        cx.run_until_parked();
        draw(cx);
        draw(cx);
        assert_eq!(parse_count(), opened + 1, "new Markdown is parsed once");
        let named = window
            .update(cx, |tab, window, cx| {
                spoken_log::while_building(|| Render::render(tab, window, cx)).1
            })
            .unwrap();
        assert!(
            named
                .iter()
                .any(|(_, role, name)| *role == Role::Label && name == "Ship Tuesday."),
            "{named:?}"
        );

        // Closed, the result is forgotten; opened again, parsed again.
        window
            .update(cx, |tab, _, cx| {
                tab.toggle("meeting-notes", cx);
            })
            .unwrap();
        draw(cx);
        window
            .update(cx, |tab, _, cx| {
                tab.toggle("meeting-notes", cx);
            })
            .unwrap();
        draw(cx);
        assert_eq!(parse_count(), opened + 2);
    }

    /// INS-01 and INS-59: every text of the Templates tab is a named node,
    /// and a result with a heading, a paragraph and two list items is four
    /// named nodes, the list items placed in their list.
    #[gpui::test]
    fn templates_tab_texts_and_result_blocks_are_named_nodes(cx: &mut TestAppContext) {
        use crate::ui::spoken_log::{self, assert_distinct, node};

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        let mut meeting = seed(&lib, &s.meeting, &data_dir);
        meeting.template_results.push(result(
            "meeting-notes",
            "Meeting notes",
            "# Next steps\n\nAna Example will draft the plan.\n\n- Send the agenda\n- Book the room",
        ));
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let window = cx.add_window({
            let app = app.clone();
            let id = s.meeting.clone();
            move |_, _| TemplatesTab::new(app, id)
        });
        let render = |cx: &mut TestAppContext| {
            window
                .update(cx, |tab, window, cx| {
                    spoken_log::while_building(|| Render::render(tab, window, cx)).1
                })
                .unwrap()
        };
        window
            .update(cx, |tab, _, cx| {
                tab.set_meeting(meeting, PeopleLookup::default(), cx)
            })
            .unwrap();
        let reading = render(cx);
        assert!(
            reading.contains(&(
                "templates-loading".to_owned(),
                Role::Status,
                "Reading the templates…".to_owned()
            )),
            "{reading:?}"
        );
        cx.run_until_parked();
        window
            .update(cx, |tab, _, cx| tab.toggle("meeting-outline", cx))
            .unwrap();
        cx.run_until_parked();
        let named = render(cx);
        // Every node is named, under its own ID, and no two nodes carry the
        // same text, except for credits and AI captions in separate rows.
        assert_distinct(&named, &["template-credit-*", "template-ai-note-*"]);
        assert_eq!(node(&named, "templates-intro").0, Role::Label);
        let rows = window.update(cx, |tab, _, cx| tab.rows(cx)).unwrap();
        for (ix, row) in rows.iter().enumerate() {
            if !row.description.is_empty() {
                assert_eq!(
                    node(&named, &format!("template-description-{ix}")),
                    (Role::Label, row.description.as_str())
                );
            }
        }
        let notes = rows.iter().position(|r| r.id == "meeting-notes").unwrap();
        let outline = rows.iter().position(|r| r.id == "meeting-outline").unwrap();
        assert_eq!(
            node(&named, &format!("template-not-run-{outline}")).1,
            "Not run for this meeting yet."
        );
        assert_eq!(
            node(&named, &format!("template-credit-{notes}")).0,
            Role::Label
        );
        let blocks: Vec<(String, Role, String)> = named
            .iter()
            .filter(|(id, ..)| {
                ["h", "p", "li"]
                    .iter()
                    .any(|part| id.starts_with(&format!("template-{part}-{notes}-")))
            })
            .cloned()
            .collect();
        let block = |id: &str, role: Role, text: &str| (id.to_owned(), role, text.to_owned());
        assert_eq!(
            blocks,
            [
                block(
                    &format!("template-h-{notes}-0"),
                    Role::Heading,
                    "Next steps"
                ),
                block(
                    &format!("template-p-{notes}-1"),
                    Role::Label,
                    "Ana Example will draft the plan."
                ),
                block(
                    &format!("template-li-{notes}-2-0"),
                    Role::ListItem,
                    "Send the agenda"
                ),
                block(
                    &format!("template-li-{notes}-2-1"),
                    Role::ListItem,
                    "Book the room"
                ),
            ]
        );
        // The list is named apart from its items and from the result.
        assert_eq!(
            node(&named, &format!("template-list-{notes}-2")),
            (Role::List, "Meeting notes list 1")
        );
        // The result is drawn: selectable paragraphs and items lay out.
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
    }

    fn seed(lib: &Library, meeting: &MeetingId, data_dir: &Path) -> Meeting {
        templates::save_user(
            data_dir,
            "synthetic-retro",
            "Synthetic retro",
            "What went well",
            "List what went well.",
        )
        .unwrap();
        let mut m = lib.load_meeting(meeting).unwrap();
        m.template_results = vec![
            result("synthetic-retro", "Synthetic retro", "# Retro\n\nAll good."),
            result("synthetic-gone", "Synthetic gone", "# Gone\n\nStill here."),
        ];
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        m
    }

    #[gpui::test]
    fn generation_notices_keep_the_template_identity_across_languages(cx: &mut TestAppContext) {
        use crate::generation::{GenerationNotice, Outcome, WatchedJob};

        let dir = tempfile::tempdir().unwrap();
        let (_, lib, sample) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let meeting = lib.load_meeting(&sample.meeting).unwrap();
        let mut template = templates::get(dir.path(), "meeting-notes").unwrap();
        // An override can have precisely the same name as the shipped template.
        for overridden in [false, true] {
            template.overridden = overridden;
            let row =
                template_rows(Locale::EnUs, std::slice::from_ref(&template), &meeting).remove(0);
            let watched = WatchedJob {
                generation_run: None,
                meeting_id: sample.meeting.clone(),
                target: row.target(),
                baseline: None,
                failures_before: 0,
            };
            for outcome in [Outcome::Ready, Outcome::Failed(None)] {
                let notice = GenerationNotice {
                    watched: watched.clone(),
                    title: None,
                    outcome,
                };
                let original = notice.request_in(Locale::EnUs);
                for locale in Locale::ALL {
                    let request = notice.request_in(locale);
                    let name = if overridden {
                        &template.name
                    } else {
                        i18n::t_in(locale, i18n::Key::TemplatesBuiltinNotes)
                    };
                    assert_eq!(request.id, original.id);
                    assert_eq!(
                        request.body.matches(name).count(),
                        1,
                        "template name ({locale:?}, override={overridden})"
                    );
                    if matches!(notice.outcome, Outcome::Failed(_)) {
                        assert!(
                            request.body.ends_with(i18n::t_in(
                                locale,
                                i18n::Key::FeedbackGenerationNoResult,
                            ))
                        );
                    }
                }
            }
        }
    }

    #[gpui::test]
    fn tab_lists_definitions_and_results_of_deleted_templates(cx: &mut TestAppContext) {
        use broscribe_core::{PersonId, schema::Person};

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        let meeting = seed(&lib, &s.meeting, &data_dir);
        let people = PeopleLookup::default();
        let window = cx.add_window({
            let app = app.clone();
            let id = s.meeting.clone();
            move |_, _| TemplatesTab::new(app, id)
        });
        window
            .update(cx, |tab, _, cx| tab.set_meeting(meeting, people, cx))
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |tab, _, cx| {
                let rows = tab.rows(cx);
                let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
                assert_eq!(
                    ids,
                    [
                        "meeting-notes",
                        "meeting-outline",
                        "follow-up-email",
                        "bant",
                        "meddic",
                        "synthetic-retro",
                        "synthetic-gone"
                    ]
                );
                let gone = rows.last().unwrap();
                assert!(!gone.defined);
                assert_eq!(gone.name.text_in(Locale::FrFr), "Synthetic gone");
                assert!(rows[5].defined && rows[5].result.is_some());
                assert!(rows[0].result.is_none());
                // Its result stays readable; Run is disabled.
                assert_eq!(
                    tab.result_markdown("synthetic-gone").as_deref(),
                    Some("# Gone\n\nStill here.")
                );
            })
            .unwrap();
        window
            .update(cx, |tab, _, cx| {
                assert!(tab.panel("synthetic-gone").is_none());
                tab.copy("synthetic-gone", cx);
                // …and exportable.
                tab.export("synthetic-gone", cx);
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some("# Gone\n\nStill here.")
        );
        let out = dir.path().join("gone.md");
        let chosen = out.clone();
        cx.simulate_new_path_selection(move |_| Some(chosen));
        cx.run_until_parked();
        let args_log = log(dir.path(), "args.log");
        assert!(
            args_log.contains(&format!(
                "export {} --include template:synthetic-gone --format md --spec-stdin\n",
                s.meeting,
            )),
            "{args_log}"
        );
        assert!(
            !args_log.contains("gone.md"),
            "the export path leaked into argv"
        );
        let spec: serde_json::Value = serde_json::from_str(&log(dir.path(), "spec.json")).unwrap();
        assert_eq!(spec, json!({ "out": out.to_str().unwrap() }));

        // Generation history belongs to the saved result, even after the
        // definition is deleted and the meeting is opened again.
        let mut meeting = lib.load_meeting(&s.meeting).unwrap();
        let mut current = meeting.template_result("synthetic-gone").unwrap().clone();
        current.created_at += chrono::Duration::seconds(1);
        let literal = Person::new(PersonId::random(), "**Alex**");
        current.line_people.insert("P1".into(), literal.id.clone());
        current.markdown = "{{P1}} · {{P2}} · {{S27}} · Voice 27 · `{{P1}}`".into();
        meeting.publish_template_result(current);
        window
            .update(cx, |tab, _, cx| {
                tab.set_meeting(meeting, PeopleLookup::new([literal]), cx)
            })
            .unwrap();
        cx.run_until_parked();
        // The open result keeps its own attribution and literal Markdown names.
        // Only generated labels change language. Copy still uses the export form.
        for (locale, expected, labels) in [
            (
                Locale::EnUs,
                "Restore previous result",
                "Unknown · Voice 27",
            ),
            (
                Locale::PtBr,
                "Restaurar resultado anterior",
                "Desconhecido · Voz 27",
            ),
            (
                Locale::FrFr,
                "Restaurer le résultat précédent",
                "Inconnu · Voix 27",
            ),
        ] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let restore = tree.find("generate-template-synthetic-gone-restore");
                assert_eq!(tree.read(restore).1, expected);
                assert_eq!(
                    tree.read(tree.find("template-p-6-0")).1,
                    format!("**Alex** · {labels} · Voice 27 · **Alex**")
                );
            })
            .unwrap();
        }
        window
            .update(cx, |tab, _, cx| tab.copy("synthetic-gone", cx))
            .unwrap();
        assert_eq!(
            cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
            Some(r"\*\*Alex\*\* · Unknown · Voice 27 · Voice 27 · `\*\*Alex\*\*`")
        );
    }

    #[gpui::test]
    fn a_pending_template_ticks_while_the_tab_is_shown_even_if_collapsed(cx: &mut TestAppContext) {
        use broscribe_core::queue::{Queue, TEMPLATE_KIND, template_job_key};
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir.path(), fake_cli(dir.path()));
        let data_dir = app.read_with(cx, |st, _| st.paths().data_dir.clone());
        let mut meeting = seed(&lib, &s.meeting, &data_dir);
        meeting
            .template_results
            .retain(|r| r.template_id != "synthetic-retro");
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        // A run of the template was queued elsewhere (the CLI).
        let job = lib
            .write(|tx| {
                Queue::open(tx.root())?.enqueue(
                    tx,
                    TEMPLATE_KIND,
                    &template_job_key(&s.meeting, "synthetic-retro"),
                    json!({"meeting_id": s.meeting, "template_id": "synthetic-retro"}),
                )
            })
            .unwrap();
        let path = Queue::open(lib.root())
            .unwrap()
            .job_dir(&job)
            .join(broscribe_core::queue::JOB_JSON);
        let saved = std::fs::read(&path).unwrap();
        std::fs::write(&path, "{").unwrap();
        let window = cx.add_window({
            let app = app.clone();
            let id = s.meeting.clone();
            move |_, _| TemplatesTab::new(app, id)
        });
        window
            .update(cx, |tab, _, cx| {
                tab.set_meeting(meeting, PeopleLookup::default(), cx);
                tab.toggle("synthetic-retro", cx);
                tab.set_visible(true, cx);
            })
            .unwrap();
        cx.run_until_parked();
        cx.update_window(window.into(), |_, window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("template-toggle-5"))
                    .1
                    .contains(i18n::t(i18n::Key::TemplatesStatusUnavailable, cx))
            );
            assert!(tree.all("template-not-run-5").is_empty());
            assert_eq!(tree.all("template-check-again-5").len(), 1);
        })
        .unwrap();
        std::fs::write(&path, saved).unwrap();
        window.update(cx, |tab, _, cx| tab.reload(cx)).unwrap();
        cx.run_until_parked();
        let ticking = |cx: &mut TestAppContext| {
            window
                .update(cx, |tab, _, cx| {
                    let p = tab.panel("synthetic-retro").unwrap().read(cx);
                    assert!(p.phase().in_flight(), "{:?}", p.phase());
                    p.ticking()
                })
                .unwrap()
        };
        let toggle = |cx: &mut TestAppContext| {
            window
                .update(cx, |tab, _, cx| tab.toggle("synthetic-retro", cx))
                .unwrap();
            cx.run_until_parked();
        };
        assert!(ticking(cx), "expanded and shown");
        toggle(cx);
        assert!(ticking(cx), "collapsed and shown");
        let row_label = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                tree.read(tree.find("template-toggle-5")).1.to_owned()
            })
            .unwrap()
        };
        assert_eq!(row_label(cx), "Synthetic retro, Queued");
        let _lease = Queue::open(lib.root())
            .unwrap()
            .claim(
                &lib,
                &job,
                &broscribe_platform::fakes::FakeProcessProbe::new(4242),
            )
            .unwrap()
            .unwrap();
        app.update(cx, |app, cx| {
            use crate::jobs::{ProgressEvent, ProgressEventKind, WorkerBatch, WorkerMsg};
            let mut batch = WorkerBatch::default();
            batch.push(WorkerMsg::Progress(ProgressEvent {
                event: ProgressEventKind::JobStarted,
                job_id: Some(job.to_string()),
                kind: Some(TEMPLATE_KIND.into()),
                meeting_id: Some(s.meeting.clone()),
                fraction: None,
                failure_attempt: None,
                message: None,
                retention_stop: None,
            }));
            app.apply_worker_batch(batch, cx);
        });
        cx.run_until_parked();
        assert_eq!(row_label(cx), "Synthetic retro, Generating");
        for (locale, expected) in [
            (Locale::EnUs, "Cancel"),
            (Locale::PtBr, "Cancelar"),
            (Locale::FrFr, "Annuler"),
        ] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            cx.run_until_parked();
            cx.update_window(window.into(), |_, window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let cancel = tree.find("generate-template-synthetic-retro-cancel");
                assert_eq!(tree.read(cancel).1, expected);
            })
            .unwrap();
            assert!(ticking(cx), "still following the same generation");
        }
        window
            .update(cx, |tab, _, cx| tab.set_visible(false, cx))
            .unwrap();
        assert!(!ticking(cx), "another tab shown");
    }

    fn u44_window(
        cx: &mut TestAppContext,
        dir: &Path,
        setup: impl FnOnce(&mut Meeting),
    ) -> (
        gpui::VisualTestContext,
        Entity<TemplatesTab>,
        Entity<AppState>,
        MeetingId,
    ) {
        let (app, lib, s) = fixtures::state_with_fake_cli(cx, dir, fake_cli(dir));
        let mut meeting = lib.load_meeting(&s.meeting).unwrap();
        setup(&mut meeting);
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let tab = cx.new(|_| TemplatesTab::new(app.clone(), s.meeting.clone()));
        let root = cx.add_window({
            let tab = tab.clone();
            move |window, cx| {
                gpui::init(cx);
                let keys = crate::ui::keymap::key_bindings(cx);
                cx.bind_keys(keys);
                gpui::component::Root::new(tab, window, cx)
            }
        });
        let mut visual = gpui::VisualTestContext::from_window(root.into(), cx);
        visual.simulate_resize(gpui::size(px(1000.), px(1000.)));
        visual.update(|window, _| window.activate_window());
        tab.update(&mut visual, |tab, cx| {
            tab.set_meeting(meeting, PeopleLookup::default(), cx);
            tab.set_visible(true, cx);
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(&mut visual);
        visual.run_until_parked();
        kit::dialog_gate::draw(&mut visual);
        (visual, tab, app, s.meeting)
    }

    fn control(
        visual: &mut gpui::VisualTestContext,
        id: &str,
    ) -> gpui::base::test_support::ElementSnapshot {
        visual.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == id)
                })
                .unwrap_or_else(|| panic!("missing control {id}"))
        })
    }

    #[gpui::test]
    fn template_rows_keep_actions_and_named_results_in_their_own_disclosures(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::{
            a11y_tree,
            kit::dialog_gate::{click, draw},
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut visual, _, app, _) = u44_window(cx, dir.path(), |meeting| {
            meeting.template_results.push(result(
                "meeting-notes",
                "Meeting notes",
                "# Plan\n\nSend the agenda.",
            ));
        });
        app.update(&mut visual, |app, cx| {
            let mut config = app.config().clone();
            config.templates.auto.push("meeting-outline".into());
            app.set_config(config, cx);
        });
        visual.run_until_parked();
        draw(&mut visual);
        let row = control(&mut visual, "template-toggle-0");
        assert_eq!(row.expanded(), Some(true));
        assert!(
            row.label().unwrap().starts_with("Meeting notes, Ready"),
            "{row:?}"
        );
        let empty = control(&mut visual, "template-toggle-1");
        assert_eq!(empty.expanded(), Some(false));
        assert_eq!(
            empty.label(),
            Some("Meeting outline, Not run, runs automatically")
        );
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("template-h-0-0")), ("Heading", "Plan"));
        assert_eq!(
            tree.read(tree.find("template-p-0-1")),
            ("Label", "Send the agenda.")
        );
        let rerun = tree.assert_button_label("template-run-meeting-notes", "Run again…");
        assert_eq!(rerun.name, "Run again… Meeting notes");
        assert_eq!(rerun.description, "Run Meeting notes again…");
        let run = tree.assert_button_label("template-run-meeting-outline", "Run…");
        assert_eq!(run.name, "Run… Meeting outline");
        assert_eq!(run.description, "Run Meeting outline…");
        assert!(tree.all("generate-provider").is_empty());
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            let tree = visual.update(a11y_tree::draw_and_read);
            let name = tree.read(tree.find("template-run-meeting-outline")).1;
            assert!(name.ends_with(i18n::t_in(locale, i18n::Key::TemplatesBuiltinOutline)));
            assert_eq!(tree.read(tree.find("template-p-0-1")).1, "Send the agenda.");
        }
        click(&mut visual, "template-toggle-0", Role::Button);
        assert_eq!(
            control(&mut visual, "template-toggle-0").expanded(),
            Some(false)
        );
        assert!(
            visual
                .update(a11y_tree::draw_and_read)
                .all("template-result-0")
                .is_empty()
        );
        for _ in 0..8 {
            if control(&mut visual, "template-toggle-0").focused() == Some(true) {
                break;
            }
            visual.update(|window, cx| window.focus_next(cx));
            draw(&mut visual);
        }
        assert_eq!(
            control(&mut visual, "template-toggle-0").focused(),
            Some(true)
        );
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        visual.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
        draw(&mut visual);
        assert_eq!(
            control(&mut visual, "template-toggle-0").expanded(),
            Some(true)
        );
        assert!(
            visual
                .update(a11y_tree::draw_and_read)
                .all("template-result-0")
                .len()
                == 1
        );
    }

    #[gpui::test]
    fn template_run_options_disclose_the_destination_and_keep_the_draft_bound_to_the_row(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::{
            a11y_tree,
            kit::dialog_gate::{click, draw},
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut visual, tab, _, meeting_id) = u44_window(cx, dir.path(), |meeting| {
            let mut stale = result(
                "meeting-notes",
                "Meeting notes",
                "# Plan\n\nPrepare the draft.",
            );
            stale.stale = true;
            meeting.template_results.push(stale);
        });
        let stale_only_once = |visual: &mut gpui::VisualTestContext| {
            let tree = visual.update(a11y_tree::draw_and_read);
            let markers: Vec<_> = tree
                .nodes
                .iter()
                .filter(|node| node.name.to_lowercase().contains("out of date"))
                .map(|node| node.name.as_str())
                .collect();
            assert_eq!(markers, ["Meeting notes, Out of date"]);
            assert_eq!(
                tree.read(tree.find("template-stale-0")),
                (
                    "Status",
                    "The transcript, its names or the meeting date changed after this result was written."
                )
            );
        };
        stale_only_once(&mut visual);
        click(&mut visual, "template-run-meeting-notes", Role::Button);
        assert_eq!(
            control(&mut visual, "generate-provider").focused(),
            Some(true)
        );
        assert_eq!(
            control(&mut visual, "generate-model").value(),
            Some("Provider default")
        );
        let tree = visual.update(a11y_tree::draw_and_read);
        let (role, destination) = tree.read(tree.find("generate-destination"));
        assert_eq!(role, "Label");
        assert_eq!(
            destination,
            "The location of Synthetic Agent is unknown. It receives the meeting date, transcript, timestamped \
             notes, bookmarks, your word list, template text and applicable instructions. Speaker labels use \
             numbers instead of names. Audio and voice data stay on this computer."
        );
        stale_only_once(&mut visual);
        assert_eq!(
            control(&mut visual, "instructions-toggle").expanded(),
            Some(false)
        );
        click(&mut visual, "instructions-toggle", Role::Button);
        assert_eq!(
            control(&mut visual, "instructions-toggle").expanded(),
            Some(true)
        );
        let count = |visual: &mut gpui::VisualTestContext, role: &str, words: &str| {
            let tree = visual.update(a11y_tree::draw_and_read);
            assert_eq!(tree.read(tree.find("instructions-count")), (role, words));
        };
        count(&mut visual, "Label", "0 of 4,000 characters");
        for ix in 0..3 {
            click(
                &mut visual,
                &format!("instructions-example-{ix}"),
                Role::Button,
            );
        }
        let panel = tab.read_with(&visual, |tab, _| {
            tab.panel("meeting-notes").unwrap().clone()
        });
        let draft = "Keep it short\nFocus on decisions\nList open questions";
        assert_eq!(
            panel
                .read_with(&visual, |p, cx| p.instructions_override(cx))
                .as_deref(),
            Some(draft)
        );
        count(
            &mut visual,
            "Label",
            &format!("{} of 4,000 characters", draft.chars().count()),
        );
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.instructions_input().update(cx, |input, cx| {
                    input.set_value("é".repeat(3600), window, cx);
                });
            });
        });
        draw(&mut visual);
        count(&mut visual, "Status", "3,600 of 4,000 characters");
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.instructions_input().update(cx, |input, cx| {
                    input.set_value("é".repeat(4001), window, cx);
                });
            });
        });
        draw(&mut visual);
        assert_eq!(control(&mut visual, "generate").disabled(), Some(true));
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.instructions_input().update(cx, |input, cx| {
                    input.set_value(draft, window, cx);
                });
            });
        });
        click(&mut visual, "instructions-toggle", Role::Button);
        assert_eq!(
            control(&mut visual, "instructions-toggle").label(),
            Some("Extra instructions · changed for this run")
        );
        visual.simulate_keystrokes("escape");
        draw(&mut visual);
        assert_eq!(
            control(&mut visual, "template-run-meeting-notes").focused(),
            Some(true)
        );
        click(&mut visual, "template-run-meeting-outline", Role::Button);
        assert_eq!(
            control(&mut visual, "instructions-toggle").label(),
            Some("Extra instructions")
        );
        click(&mut visual, "generation-cancel", Role::Button);
        assert!(!log(dir.path(), "args.log").contains("templates run"));
        click(&mut visual, "template-run-meeting-notes", Role::Button);
        click(&mut visual, "generate", Role::Button);
        let argv = log(dir.path(), "args.log");
        assert!(argv.contains(&format!("templates run {meeting_id} meeting-notes --queue --provider agent-a --instructions-stdin")), "{argv}");
        assert!(!argv.contains("Keep it short"));
        assert_eq!(log(dir.path(), "stdin.log").trim_end(), draft);
    }

    #[gpui::test]
    fn narrow_template_options_close_when_leaving_the_tab(cx: &mut TestAppContext) {
        use crate::ui::{
            a11y_tree,
            kit::dialog_gate::{click, draw},
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut visual, tab, _, _) = u44_window(cx, dir.path(), |_| {});
        visual.simulate_resize(gpui::size(px(420.), px(720.)));
        draw(&mut visual);
        click(&mut visual, "template-run-meeting-notes", Role::Button);
        assert_eq!(
            control(&mut visual, "generate-provider").focused(),
            Some(true)
        );
        let tree = visual.update(a11y_tree::draw_and_read);
        let title = tree.find("generate-title");
        assert!(
            tree.nodes
                .iter()
                .enumerate()
                .any(|(ix, node)| node.role == "Dialog" && tree.subtree(ix).contains(&title))
        );
        tab.update(&mut visual, |tab, cx| tab.set_visible(false, cx));
        visual.run_until_parked();
        draw(&mut visual);
        assert!(
            visual
                .update(a11y_tree::draw_and_read)
                .all("generate-title")
                .is_empty()
        );
        assert!(!log(dir.path(), "args.log").contains("templates run"));
    }

    #[gpui::test]
    fn templates_link_to_settings_and_keep_deleted_results_available_without_a_provider(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::{
            a11y_tree,
            kit::dialog_gate::{click, draw},
        };

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("providers.json"), r#"{"providers":[{"id":"unconsented","purpose":"llm","runtime":"agent-cli","enabled":true,"consented":false}]}"#).unwrap();
        let (mut visual, tab, app, _) = u44_window(cx, dir.path(), |meeting| {
            meeting
                .template_results
                .push(result("meeting-notes", "Meeting notes", "# Kept notes"));
            meeting.template_results.push(result(
                "synthetic-gone",
                "Invented recap",
                "# Kept recap",
            ));
        });
        let opened = Rc::new(std::cell::RefCell::new(Vec::new()));
        let _sub = tab.update(&mut visual, |_, cx| {
            let opened = opened.clone();
            cx.subscribe(&app, move |_, _, event, _| {
                if let AppEvent::OpenSummarySettings(section) = event {
                    opened.borrow_mut().push(*section);
                }
            })
        });
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("templates-intro")),
            (
                "Label",
                "Templates use an AI provider you turned on to write notes, an outline, a follow-up email and more from the transcript."
            )
        );
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| node.name
                    == "Templates are written by an AI provider. Turn one on to run them.")
                .count(),
            1
        );
        assert_eq!(tree.read(tree.find("templates-no-provider")).0, "Status");
        assert!(tree.all("template-run-meeting-notes").is_empty());
        assert!(tree.all("template-run-meeting-outline").is_empty());
        assert!(tree.all("generate-provider").is_empty());
        assert_eq!(
            tree.read(tree.find("template-result-0")),
            ("Article", "Meeting notes result")
        );
        let gone = tab.update(&mut visual, |tab, cx| {
            tab.rows(cx)
                .iter()
                .position(|row| row.id == "synthetic-gone")
                .unwrap()
        });
        let deleted_run = control(&mut visual, "template-run-synthetic-gone");
        assert_eq!(deleted_run.disabled(), Some(true));
        assert_eq!(
            deleted_run.description(),
            Some("The template was deleted, so it can’t run again.")
        );
        assert_eq!(
            tree.read(tree.find(&format!("template-deleted-{gone}"))),
            (
                "Label",
                "The template was deleted. Its result stays with this meeting."
            )
        );
        assert_eq!(
            tree.read(tree.find(&format!("template-copy-{gone}"))),
            ("Button", "Copy Invented recap")
        );
        let export = tree.assert_button_label(&format!("template-export-{gone}"), "Export…");
        assert_eq!(export.name, "Export… Invented recap");
        assert_eq!(export.description, "Export Invented recap");
        click(&mut visual, "templates-edit", Role::Link);
        click(&mut visual, "templates-set-up-provider", Role::Link);
        assert_eq!(
            *opened.borrow(),
            [
                SummarySettingsSection::Templates,
                SummarySettingsSection::Providers
            ]
        );

        // Changing consent refreshes the tab catalog and restores Run for definitions.
        std::fs::remove_file(dir.path().join("providers.json")).unwrap();
        app.update(&mut visual, |app, cx| {
            let mut config = app.config().clone();
            config.providers.entry("agent-a".into()).or_default().model = Some("synthetic".into());
            app.set_config(config, cx);
        });
        draw(&mut visual);
        visual.run_until_parked();
        draw(&mut visual);
        let tree = visual.update(a11y_tree::draw_and_read);
        assert!(tree.all("templates-no-provider").is_empty());
        assert_eq!(
            tree.read(tree.find("template-run-meeting-notes")).0,
            "Button"
        );
        assert_eq!(
            control(&mut visual, "template-run-synthetic-gone").disabled(),
            Some(true)
        );
    }

    #[gpui::test]
    fn template_copy_and_export_report_on_the_originating_row(cx: &mut TestAppContext) {
        use crate::ui::{
            a11y_tree,
            kit::dialog_gate::{click, draw},
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut visual, tab, _, meeting_id) = u44_window(cx, dir.path(), |meeting| {
            meeting
                .template_results
                .push(result("meeting-notes", "Meeting notes", "# Notes"));
            meeting.template_results.push(result(
                "meeting-outline",
                "Meeting outline",
                "# Outline",
            ));
        });
        let feedback = |visual: &mut gpui::VisualTestContext, id: &str, role: &str, words: &str| {
            let tree = visual.update(a11y_tree::draw_and_read);
            let status = tree.find(&format!("template-result-status-{id}"));
            assert!(
                tree.subtree(tree.find(&format!("template-row-{id}")))
                    .contains(&status)
            );
            assert_eq!(tree.read(status), (role, words));
        };
        click(&mut visual, "template-copy-1", Role::Button);
        feedback(&mut visual, "meeting-outline", "Status", "Copied.");
        click(&mut visual, "template-export-0", Role::Button);
        feedback(&mut visual, "meeting-notes", "Status", "Exporting…");
        assert_eq!(
            control(&mut visual, "template-export-0").disabled(),
            Some(true)
        );
        assert_ne!(
            control(&mut visual, "template-export-1").disabled(),
            Some(true)
        );
        feedback(&mut visual, "meeting-outline", "Status", "Copied.");
        let out = dir.path().join("Meeting notes.md");
        let chosen = out.clone();
        visual.simulate_new_path_selection(move |_| Some(chosen));
        visual.run_until_parked();
        draw(&mut visual);
        feedback(
            &mut visual,
            "meeting-notes",
            "Status",
            &format!("Exported {}", out.display()),
        );
        let argv = log(dir.path(), "args.log");
        assert!(argv.contains(&format!(
            "export {meeting_id} --include template:meeting-notes --format md --spec-stdin"
        )));
        assert!(!argv.contains("Meeting notes.md"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&log(dir.path(), "spec.json")).unwrap(),
            json!({ "out": out })
        );

        std::fs::write(dir.path().join("export-failure"), "").unwrap();
        click(&mut visual, "template-export-1", Role::Button);
        let chosen = dir.path().join("Outline.md");
        visual.simulate_new_path_selection(move |_| Some(chosen));
        visual.run_until_parked();
        draw(&mut visual);
        let tree = visual.update(a11y_tree::draw_and_read);
        let (role, failure) = tree.read(tree.find("template-result-status-meeting-outline"));
        assert_eq!(role, "Alert");
        assert!(
            failure.starts_with("Couldn't export.") && failure.contains("Choose another folder"),
            "{failure}"
        );
        feedback(
            &mut visual,
            "meeting-notes",
            "Status",
            &format!("Exported {}", out.display()),
        );
        click(&mut visual, "template-export-1", Role::Button);
        // A newer Copy on that row wins over its older export's async answer.
        tab.update(&mut visual, |tab, cx| tab.copy("meeting-outline", cx));
        visual.simulate_new_path_selection(|_| None);
        visual.run_until_parked();
        draw(&mut visual);
        feedback(&mut visual, "meeting-outline", "Status", "Copied.");

        // A regeneration invalidates both an old copy and a pending export.
        click(&mut visual, "template-export-0", Role::Button);
        tab.update(&mut visual, |tab, cx| {
            let mut meeting = tab.meeting.as_ref().unwrap().0.as_ref().clone();
            for result in &mut meeting.template_results {
                result.markdown.push_str(" updated");
            }
            tab.set_meeting(meeting, PeopleLookup::default(), cx);
            assert!(tab.result_actions.is_empty());
            tab.copy("meeting-notes", cx);
        });
        let stale_path = dir.path().join("Old.md");
        visual.simulate_new_path_selection(move |_| Some(stale_path));
        visual.run_until_parked();
        feedback(&mut visual, "meeting-notes", "Status", "Copied.");
        let tree = visual.update(a11y_tree::draw_and_read);
        assert!(
            tree.all("template-result-status-meeting-outline")
                .is_empty()
        );
        assert_eq!(
            log(dir.path(), "args.log")
                .matches("--include template:meeting-notes")
                .count(),
            1
        );
    }
}
