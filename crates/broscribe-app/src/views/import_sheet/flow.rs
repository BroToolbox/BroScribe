//! Lifetimes for the private, single-recording path. Only an explicit save
//! joins the durable, app-wide import queue.
use super::*;
use broscribe_core::export::ExportFormat;
use broscribe_core::index::{Index, SearchQuery};
use broscribe_core::schema::Source;
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) const RESULT_PAGE: usize = 24;

#[derive(Default)]
pub(super) struct ResultFind {
    pub(super) query: String,
    pub(super) hits: Vec<usize>,
    pub(super) index: Option<usize>,
    folded: Option<(Locale, Vec<String>)>,
}

impl ResultFind {
    pub(super) fn active_line(&self) -> Option<usize> {
        self.index.and_then(|ix| self.hits.get(ix).copied())
    }
}

pub(super) enum Flow {
    Draft,
    Transcribing(Arc<AtomicBool>),
    Result {
        transcript: Arc<TemporaryTranscript>,
        request: Box<ImportRequest>,
        lines: Vec<transcript::ResultLine>,
        first: usize,
        find: ResultFind,
        action: ResultAction,
    },
    Submitted(std::ops::RangeInclusive<u64>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResultAction {
    Idle,
    Formats,
    Picking,
    Exporting,
    Handling,
    Saving(u64),
}

impl Drop for ImportSheet {
    fn drop(&mut self) {
        if let Flow::Transcribing(flag) = &self.flow {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

impl ImportSheet {
    pub(crate) fn page(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut sheet = Self::new(state, vec![], window, cx);
        sheet.page = true;
        // The list belongs to the page. A saved import can finish after
        // “Transcribe another file” has replaced the draft.
        cx.subscribe(&sheet.runs, |this, _, _: &ImportFinished, cx| {
            this.load_recent(cx);
        })
        .detach();
        sheet.load_recent(cx);
        sheet
    }

    pub(crate) fn has_private_work(&self) -> bool {
        matches!(self.flow, Flow::Transcribing(_) | Flow::Result { .. })
    }

    fn load_recent(&mut self, cx: &mut Context<Self>) {
        if !self.page {
            return;
        }
        let state = self.state.read(cx);
        let library = state.library().clone();
        self.recent_revision += 1;
        let revision = self.recent_revision;
        let query = state.cli().spawn(cx.background_executor(), async move {
            Index::open_unmigrated(library.root())?.search_meetings(&SearchQuery {
                source: Some(Source::Import),
                limit: Some(5),
                ..Default::default()
            })
        });
        cx.spawn(async move |this, cx| {
            let recent = query.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                if revision == this.recent_revision {
                    this.recent = recent;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut next = Self::new(self.state.clone(), vec![], window, cx);
        next.page = self.page;
        next.path_revision = self.path_revision + 1;
        next.recent_revision = self.recent_revision;
        next.recent = std::mem::take(&mut self.recent);
        *self = next;
        self.focus.focus(window, cx);
        self.load_recent(cx);
        cx.notify();
        window.refresh();
    }

    pub(super) fn message(&mut self, kind: kit::StatusKind, key: Key, cx: &mut Context<Self>) {
        self.notice = Some((kind, key));
        self.body_scroll.set_offset(Default::default());
        cx.notify();
    }

    pub(super) fn can_start(&self) -> bool {
        matches!(self.flow, Flow::Draft)
            && !self.form_items().is_empty()
            && (!self.temporary || self.single_file())
    }

    pub(super) fn transcribe(&mut self, request: ImportRequest, cx: &mut Context<Self>) {
        let flag = Arc::new(AtomicBool::new(false));
        self.flow = Flow::Transcribing(flag.clone());
        let cli = self.state.read(cx).cli().clone();
        let cancel = flag.clone();
        let task = cx.background_executor().spawn(async move {
            let transcript =
                TemporaryTranscript::transcribe_cancellable(&cli, &request, request.kind, cancel)?;
            let lines = transcript.lines();
            Ok::<_, CliError>(Flow::Result {
                transcript: Arc::new(transcript),
                request: Box::new(request),
                lines,
                first: 0,
                find: ResultFind::default(),
                action: ResultAction::Idle,
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if !matches!(&this.flow,Flow::Transcribing(active) if Arc::ptr_eq(active,&flag)) {
                    return;
                }
                this.notice = None;
                match result {
                    Ok(flow) => this.flow = flow,
                    Err(error) => {
                        this.flow = Flow::Draft;
                        let key = transcription_error_key(&error);
                        this.message(kit::StatusKind::Failed, key, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn copy_result(&mut self, cx: &mut Context<Self>) {
        if let Flow::Result {
            transcript, lines, ..
        } = &self.flow
            && !lines.is_empty()
        {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(transcript.copy_text(true)));
            self.message(kit::StatusKind::Done, Key::ImportCopied, cx);
        }
    }

    pub(super) fn result_options(&mut self, next: ResultAction, cx: &mut Context<Self>) {
        if let Flow::Result { action, .. } = &mut self.flow
            && matches!(
                action,
                ResultAction::Idle | ResultAction::Formats | ResultAction::Handling
            )
        {
            *action = if *action == next {
                ResultAction::Idle
            } else {
                next
            };
            self.notice = None;
            cx.notify();
        }
    }

    pub(super) fn export_result(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        let Flow::Result {
            transcript, action, ..
        } = &mut self.flow
        else {
            return;
        };
        if *action != ResultAction::Formats {
            return;
        }
        let state = self.state.read(cx);
        let name = crate::views::export::suggested_file_name(transcript.meeting(), format);
        let picked = crate::views::export::choose_export_path(state, &name, cx);
        let cli = state.cli().clone();
        let revision = self.path_revision;
        self.notice = None;
        *action = ResultAction::Picking;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let path = picked.await;
            let Ok(Some(task)) = this.update(cx, |this, cx| {
                let Flow::Result {
                    transcript, action, ..
                } = &mut this.flow
                else {
                    return None;
                };
                if this.path_revision != revision || *action != ResultAction::Picking {
                    return None;
                }
                *action = ResultAction::Formats;
                cx.notify();
                let path = match path {
                    Ok(Some(path)) => path,
                    Ok(None) => return None,
                    Err(_) => {
                        this.message(kit::StatusKind::Failed, Key::ImportPickerError, cx);
                        return None;
                    }
                };
                let result = transcript.clone();
                *action = ResultAction::Exporting;
                Some(
                    cx.background_executor()
                        .spawn(async move { result.export(&cli, &path, format, true) }),
                )
            }) else {
                return;
            };
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                let Flow::Result { action, .. } = &mut this.flow else {
                    return;
                };
                if this.path_revision != revision || *action != ResultAction::Exporting {
                    return;
                }
                *action = ResultAction::Formats;
                if result.is_ok() {
                    this.message(kit::StatusKind::Done, Key::ImportExported, cx);
                } else {
                    this.message(kit::StatusKind::Failed, Key::ImportExportError, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn save_result(&mut self, cx: &mut Context<Self>) {
        let Flow::Result {
            transcript,
            request,
            action,
            ..
        } = &mut self.flow
        else {
            return;
        };
        if *action != ResultAction::Handling {
            return;
        }
        request.handling = self.handling;
        let id = self.state.update(cx, |state, cx| {
            state.save_prepared(&self.runs, request.as_ref().clone(), transcript.clone(), cx)
        });
        *action = ResultAction::Saving(id);
        self.notice = None;
        cx.notify();
    }

    pub(super) fn runs_changed(&mut self, cx: &mut Context<Self>) {
        if let Flow::Result {
            action: ResultAction::Saving(id),
            ..
        } = self.flow
        {
            let run = self.runs.read(cx).runs.iter().find(|r| r.id == id);
            let failure = match run.map(|r| &r.status) {
                Some(ImportRunStatus::Waiting | ImportRunStatus::Running) => return,
                Some(ImportRunStatus::Done(outcome)) if outcome.0["already_exists"] == true => {
                    Key::ImportDuplicate
                }
                Some(ImportRunStatus::Done(outcome)) if outcome.meeting_rows().next().is_some() => {
                    self.flow = Flow::Submitted(id..=id);
                    self.body_scroll.set_offset(Default::default());
                    self.notice = None;
                    cx.notify();
                    return;
                }
                None => Key::ImportSaveCancelled,
                _ => Key::ImportSaveError,
            };
            if let Flow::Result { action, .. } = &mut self.flow {
                *action = ResultAction::Handling;
            }
            self.message(kit::StatusKind::Failed, failure, cx);
        } else if matches!(self.flow, Flow::Submitted(_)) {
            cx.notify();
        }
    }

    pub(super) fn show_lines(&mut self, start: usize, cx: &mut Context<Self>) {
        if let Flow::Result { lines, first, .. } = &mut self.flow
            && start < lines.len()
        {
            *first = start;
            self.text_scroll.set_offset(Default::default());
            cx.notify();
        }
    }

    pub(super) fn update_result_find(&mut self, cx: &mut Context<Self>) {
        let raw = self.result_find.read(cx).value();
        let query = broscribe_core::names::fold_search_text(&raw);
        let locale = i18n::locale(cx);
        let Flow::Result {
            lines, first, find, ..
        } = &mut self.flow
        else {
            return;
        };
        let previous = find.active_line();
        find.query = query;
        find.hits.clear();
        find.index = None;
        if !find.query.is_empty() {
            let folded = match &find.folded {
                Some((cached, items)) if *cached == locale => items,
                _ => {
                    let items = lines
                        .iter()
                        .map(|line| broscribe_core::names::fold_search_text(&line.words_in(locale)))
                        .collect();
                    find.folded = Some((locale, items));
                    &find.folded.as_ref().expect("just cached").1
                }
            };
            find.hits.extend(
                folded
                    .iter()
                    .enumerate()
                    .filter(|(_, text)| text.contains(&find.query))
                    .map(|(ix, _)| ix),
            );
        }
        if !find.hits.is_empty() {
            let index = previous
                .and_then(|line_ix| find.hits.iter().position(|&hit| hit == line_ix))
                .unwrap_or(0);
            find.index = Some(index);
            let target = find.hits[index];
            let page_start = (target / RESULT_PAGE) * RESULT_PAGE;
            if *first != page_start {
                *first = page_start;
                self.text_scroll.set_offset(Default::default());
            }
            self.text_scroll.scroll_to_item(target - *first);
        }
        cx.notify();
    }

    pub(super) fn step_result_find(&mut self, next: bool, cx: &mut Context<Self>) {
        let Flow::Result {
            lines, first, find, ..
        } = &mut self.flow
        else {
            return;
        };
        let len = find.hits.len();
        if len == 0 {
            return;
        }
        let index = match (find.index, next) {
            (Some(index), true) => (index + 1) % len,
            (Some(index), false) => (index + len - 1) % len,
            (None, true) => 0,
            (None, false) => len - 1,
        };
        find.index = Some(index);
        let target = find.hits[index];
        let page_start = (target / RESULT_PAGE) * RESULT_PAGE;
        if page_start < lines.len() && *first != page_start {
            *first = page_start;
            self.text_scroll.set_offset(Default::default());
        }
        self.text_scroll.scroll_to_item(target - *first);
        cx.notify();
    }
}
