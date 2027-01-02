//! Saved excerpts have their own local field. Do not copy words to or
//! from the toolbar, whose query can go to a remote embedding provider.
use super::{SearchEvent, SearchView};
use crate::i18n::{self, Key};
use crate::state::{AppEvent, Route};
use crate::ui::{format::format_clock, kit, text_line};
use broscribe_core::{
    Library, MeetingId, Result,
    ledger::visual::{self, ScreenCopy, ScreenDestination, ScreenHit, ScreenIndex},
    schema,
};
use chrono::{DateTime, FixedOffset};
use gpui::component::input::{InputEvent, InputState};
use gpui::{
    AppContext as _, Context, Div, Entity, Focusable as _, InteractiveElement as _,
    ParentElement as _, Role, Stateful, Styled as _, Subscription, Task, Window, div,
};
use std::sync::Arc;

const LIMIT: usize = 20;

pub(super) struct Panel {
    input: Entity<InputState>,
    _subscriptions: [Subscription; 2],
    task: Option<Task<()>>,
    status: Option<Key>,
    page: Option<Page>,
    draft: Option<Draft>,
    note_focus: gpui::FocusHandle,
    task_focus: gpui::FocusHandle,
    saved: Option<MeetingId>,
    saving: bool,
}

struct Draft {
    focus: gpui::FocusHandle,
    input: Entity<InputState>,
    destination: ScreenDestination,
    meeting: String,
    invalid: bool,
    _edit: Subscription,
}

struct Page {
    hits: Arc<[ScreenHit]>,
    index: usize,
    text: String,
    app: String,
    at: f64,
    end: DateTime<FixedOffset>,
}

enum Request {
    Find(String),
    Show(Arc<[ScreenHit]>, usize, Option<ScreenDestination>),
    Save(ScreenCopy),
    Open(ScreenHit),
}

enum Reply {
    Message(Key),
    Show(Page, Option<(ScreenDestination, String)>),
    Saved(MeetingId),
    Open(MeetingId, f64, DateTime<FixedOffset>),
}

impl Request {
    fn run(self, lib: &Library) -> Result<Reply> {
        lib.write(|tx| {
            let (hits, index, edit) = match self {
                Self::Find(query) => {
                    let hits = ScreenIndex::rebuild(tx)?.search(tx, &query, LIMIT + 1)?;
                    if hits.is_empty() {
                        return Ok(Reply::Message(Key::SelectNoMatches));
                    }
                    (Arc::from(hits), 0, None)
                }
                Self::Show(hits, index, edit) => (hits, index, edit),
                Self::Save(copy) => return visual::save_screen_copy(tx, copy).map(Reply::Saved),
                Self::Open(hit) => {
                    return Ok(hit
                        .with_excerpt(tx, |meeting, cue, end| {
                            Reply::Open(meeting.clone(), cue.first_ms as f64 / 1000., end)
                        })?
                        .unwrap_or(Reply::Message(Key::SearchScreenUnavailable)));
                }
            };
            let Some((id, page)) = hits[index].with_excerpt(tx, |id, cue, end| {
                (
                    id.clone(),
                    Page {
                        hits: hits.clone(),
                        index,
                        text: cue.text.clone(),
                        app: cue.app.as_str().to_owned(),
                        at: cue.first_ms as f64 / 1000.,
                        end,
                    },
                )
            })?
            else {
                return Ok(Reply::Message(Key::SearchScreenUnavailable));
            };
            let draft = if let Some(destination) = edit {
                let (_, meeting) = tx.find_meeting_without_segments(&id)?;
                let target = match meeting.title.filter(|s| !s.trim().is_empty()) {
                    Some(title) => format!("{title} ({id})"),
                    None => id.to_string(),
                };
                Some((destination, target))
            } else {
                None
            };
            Ok(Reply::Show(page, draft))
        })
    }
}

impl SearchView {
    #[cfg(test)]
    pub(crate) fn test_screen_query(&self, cx: &gpui::App) -> Option<gpui::SharedString> {
        self.screen.as_ref().map(|p| p.input.read(cx).value())
    }

    pub(crate) fn toggle_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        if self.screen.take().is_some() {
            cx.emit(SearchEvent::FocusToolbar);
            return;
        }
        if !self.visible || !self.state.read(cx).config().visual_context.meetings {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx));
        let edit = cx.subscribe(&input, |view, _, event, cx| {
            if matches!(event, InputEvent::Change)
                && let Some(panel) = &mut view.screen
            {
                panel.clear();
                cx.notify();
            }
        });
        let changes = cx.subscribe_in(
            &self.state,
            window,
            |view, _, event: &AppEvent, window, cx| {
                match event {
                    AppEvent::ForgetSearches => view.screen = None,
                    AppEvent::LibraryChanged(change) if change.pending => {
                        if let Some(panel) = &mut view.screen {
                            panel.library_changed(window, cx);
                        }
                    }
                    _ => return,
                }
                cx.notify();
            },
        );
        input.focus_handle(cx).focus(window, cx);
        self.screen = Some(Panel {
            input,
            _subscriptions: [edit, changes],
            task: None,
            status: None,
            page: None,
            draft: None,
            saved: None,
            saving: false,
            note_focus: cx.focus_handle(),
            task_focus: cx.focus_handle(),
        });
    }

    pub(super) fn find_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.screen else {
            return;
        };
        let query = panel.input.read(cx).value().to_string();
        if query.len() > 4096 || !query.chars().any(char::is_alphanumeric) {
            panel.clear();
            panel.status = Some(Key::SearchScreenPhrase);
            cx.notify();
            return;
        }
        self.screen_request(Request::Find(query), window, cx);
    }

    fn screen_request(&mut self, request: Request, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.screen else {
            return;
        };
        panel.clear();
        panel.status = Some(Key::CommonLoading);
        let state = self.state.read(cx);
        let lib = state.library().clone();
        let visit = state.route_visit();
        let saving = matches!(request, Request::Save(_));
        panel.saving = saving;
        let work = cx.background_spawn(async move { request.run(&lib) });
        // The panel owns both the foreground continuation and the expiry
        // timer. Editing, leaving or replacing the panel cancels both.
        panel.task = Some(cx.spawn_in(window, async move |view, cx| {
            let reply = work.await.unwrap_or_else(|e| {
                Reply::Message(
                    if saving && !matches!(e, broscribe_core::Error::NotFound(_)) {
                        Key::ScreenSaveFailed
                    } else {
                        Key::SearchScreenUnavailable
                    },
                )
            });
            let Ok(Some(wait)) = view.update_in(cx, |view, window, cx| {
                let state = view.state.read(cx);
                let panel = view.screen.as_mut()?;
                if !view.visible
                    || state.route_visit() != visit
                    || !matches!(state.route(), Route::Search { .. })
                    || !state.config().visual_context.meetings
                {
                    view.screen = None;
                    cx.notify();
                    return None;
                }
                cx.notify();
                panel.saving = false;
                match reply {
                    Reply::Message(key) => panel.status = Some(key),
                    Reply::Saved(id) => {
                        panel.status = Some(Key::ScreenSaved);
                        panel.saved = Some(id);
                    }
                    Reply::Show(page, edit) if page.end > schema::now() => {
                        if let Some((destination, meeting)) = edit {
                            let input = cx.new(|cx| {
                                InputState::new(window, cx).default_value(page.text.clone())
                            });
                            let change = cx.subscribe(&input, |view, _, event, cx| {
                                if matches!(event, InputEvent::Change)
                                    && let Some(draft) =
                                        view.screen.as_mut().and_then(|p| p.draft.as_mut())
                                {
                                    draft.invalid = false;
                                    cx.notify();
                                }
                            });
                            if panel.input.focus_handle(cx).is_focused(window) {
                                input.focus_handle(cx).focus(window, cx);
                            }
                            panel.draft = Some(Draft {
                                focus: cx.focus_handle(),
                                input,
                                destination,
                                meeting,
                                invalid: false,
                                _edit: change,
                            });
                        }
                        let wait = (page.end - schema::now()).to_std().unwrap_or_default();
                        panel.status = None;
                        panel.page = Some(page);
                        return Some(wait);
                    }
                    Reply::Open(id, at, end) if end > schema::now() => {
                        view.screen = None;
                        view.state
                            .update(cx, |state, cx| state.open_meeting_at_time(id, at, None, cx));
                    }
                    _ => panel.status = Some(Key::SearchScreenUnavailable),
                }
                None
            }) else {
                return;
            };
            cx.background_executor().timer(wait).await;
            let _ = view.update_in(cx, |view, window, cx| {
                if let Some(panel) = &mut view.screen {
                    panel.invalidate(window, cx);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

impl Panel {
    fn opener(&self, destination: ScreenDestination) -> &gpui::FocusHandle {
        match destination {
            ScreenDestination::Note => &self.note_focus,
            ScreenDestination::Task => &self.task_focus,
        }
    }

    pub(super) fn cancel_edit(
        &mut self,
        window: &mut Window,
        cx: &mut Context<SearchView>,
    ) -> bool {
        let Some(draft) = self.draft.take() else {
            return false;
        };
        self.opener(draft.destination).focus(window, cx);
        cx.notify();
        true
    }

    pub(super) fn composing(&self, cx: &gpui::App) -> bool {
        self.input.read(cx).is_composing()
            || self
                .draft
                .as_ref()
                .is_some_and(|d| d.input.read(cx).is_composing())
    }

    pub(super) fn focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.input.focus_handle(cx).is_focused(window) && !self.input.read(cx).is_composing()
    }

    pub(super) fn library_changed(&mut self, window: &mut Window, cx: &mut Context<SearchView>) {
        // Invalidate only an excerpt or a read in flight. A write can
        // trigger a refresh before or after its receipt.
        if self.page.is_some() || (!self.saving && self.status == Some(Key::CommonLoading)) {
            self.invalidate(window, cx);
        }
    }

    pub(super) fn invalidate(&mut self, window: &mut Window, cx: &mut Context<SearchView>) {
        let status = if let Some(draft) = &self.draft {
            if draft.focus.contains_focused(window, cx)
                || draft.input.focus_handle(cx).is_focused(window)
            {
                self.input.focus_handle(cx).focus(window, cx);
            }
            Some(Key::ScreenDraftClosed)
        } else {
            self.page.as_ref().map(|_| Key::SearchScreenUnavailable)
        };
        self.clear();
        self.status = status;
    }

    pub(super) fn clear(&mut self) {
        self.saving = false;
        self.task = None;
        self.status = None;
        self.page = None;
        self.draft = None;
        self.saved = None;
    }

    pub(super) fn render(&self, cx: &Context<SearchView>) -> Div {
        let t = |key| i18n::t(key, cx);
        let mut column = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(kit::SPACE_2)
            .child(
                text_line("screen-search-hint", Role::Label, t(Key::SearchScreenHint))
                    .whitespace_normal(),
            )
            .child(
                div()
                    .flex()
                    .gap(kit::SPACE_2)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(kit::Input::new(&self.input).aria_label(t(Key::SearchScreen))),
                    )
                    .child(
                        kit::Button::new("screen-search-submit")
                            .label(t(Key::NavSearch))
                            .on_click(
                                cx.listener(|view, _, window, cx| view.find_screen(window, cx)),
                            ),
                    ),
            );
        if let Some(key) = self.status {
            column = column
                .child(text_line("screen-search-status", Role::Status, t(key)).whitespace_normal());
            if let Some(id) = self.saved.clone() {
                column = column.child(
                    kit::button(
                        "screen-saved-open",
                        t(Key::ActionsOpenMeeting),
                        true,
                        cx,
                        move |view, _, cx| {
                            if view.screen.as_ref().and_then(|p| p.saved.as_ref()) == Some(&id) {
                                view.state
                                    .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                            }
                        },
                    )
                    .debug_selector(|| "screen-saved-open".into()),
                );
            }
            return column;
        }
        let Some(page) = &self.page else {
            return column;
        };
        if page.end <= schema::now() {
            return column.child(text_line(
                "screen-search-status",
                Role::Status,
                t(Key::SearchScreenUnavailable),
            ));
        }
        let count = page.hits.len().min(LIMIT);
        let label = format!(
            "{} · {} · {} · {}/{}",
            t(Key::SearchScreen),
            page.app,
            format_clock(page.at),
            page.index + 1,
            count
        );
        column = column
            .child(text_line("screen-search-label", Role::Status, label).whitespace_normal())
            .child(
                text_line("screen-search-text", Role::Label, page.text.clone()).whitespace_normal(),
            );
        if let Some(draft) = &self.draft {
            return column.child(draft.render(page, cx));
        }
        if page.hits.len() > LIMIT {
            column = column.child(
                text_line("screen-search-more", Role::Label, t(Key::SearchScreenMore))
                    .whitespace_normal(),
            );
        }
        let mut buttons = div().flex().flex_wrap().gap(kit::SPACE_2);
        for (id, label, step, edit) in [
            ("screen-prev", Key::MeetingTranscriptPrevious, -1, None),
            ("screen-next", Key::MeetingTranscriptNext, 1, None),
            ("screen-open", Key::ActionsOpenMeeting, 0, None),
            (
                "screen-note",
                Key::ScreenDraftNote,
                0,
                Some(ScreenDestination::Note),
            ),
            (
                "screen-task",
                Key::ScreenDraftTask,
                0,
                Some(ScreenDestination::Task),
            ),
        ] {
            let Some(target) = page.index.checked_add_signed(step).filter(|i| *i < count) else {
                continue;
            };
            let hits = page.hits.clone();
            let index = page.index;
            let mut action = kit::Button::new(id);
            if let Some(dest) = edit {
                action = action.track_focus(self.opener(dest));
            }
            buttons = buttons.child(
                action
                    .debug_selector(move || id.into())
                    .label(t(label))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        let Some(panel) = &view.screen else { return };
                        let Some(page) = &panel.page else {
                            return;
                        };
                        if panel.draft.is_some()
                            || page.index != index
                            || !Arc::ptr_eq(&page.hits, &hits)
                        {
                            return;
                        }
                        // The current button may disappear while loading or at the last hit.
                        panel.input.focus_handle(cx).focus(window, cx);
                        view.screen_request(
                            if step == 0 && edit.is_none() {
                                Request::Open(hits[index].clone())
                            } else {
                                Request::Show(hits.clone(), target, edit)
                            },
                            window,
                            cx,
                        );
                    })),
            );
        }
        column.child(buttons)
    }
}

impl Draft {
    fn render(&self, page: &Page, cx: &Context<SearchView>) -> Stateful<Div> {
        let (target, confirm) = match self.destination {
            ScreenDestination::Note => (Key::ScreenNoteFor, Key::ScreenSaveNote),
            ScreenDestination::Task => (Key::ScreenTaskFor, Key::ScreenSaveTask),
        };
        let label = i18n::fmt(target, &[("meeting", &self.meeting)], cx);
        let expiry = crate::ui::format::local_date_time_in(i18n::locale(cx), &page.end);
        let mut form = kit::stack()
            .id("screen-draft")
            .track_focus(&self.focus)
            .w_full()
            .child(text_line("screen-draft-label", Role::Label, label.clone()).whitespace_normal())
            .child(kit::Input::new(&self.input).aria_label(label))
            .child(
                text_line(
                    "screen-draft-hint",
                    Role::Label,
                    i18n::fmt(Key::ScreenKeep, &[("expiry", &expiry)], cx),
                )
                .whitespace_normal(),
            );
        if self.invalid {
            form = form.child(
                text_line(
                    "screen-draft-invalid",
                    Role::Status,
                    i18n::t(Key::ScreenEditInvalid, cx),
                )
                .whitespace_normal(),
            );
        }
        let editor = self.input.entity_id();
        let save = kit::button(
            "screen-save",
            i18n::t(confirm, cx),
            true,
            cx,
            move |view, window, cx| {
                let Some(panel) = &mut view.screen else {
                    return;
                };
                let (Some(draft), Some(page)) = (&mut panel.draft, &panel.page) else {
                    return;
                };
                if draft.input.entity_id() != editor || draft.input.read(cx).is_composing() {
                    return;
                }
                let text = draft.input.read(cx).value().to_string();
                if visual::validate_screen_edit(&text).is_err() {
                    draft.invalid = true;
                    draft.input.focus_handle(cx).focus(window, cx);
                    cx.notify();
                    return;
                }
                panel.input.focus_handle(cx).focus(window, cx);
                let Ok(source) = page.hits[page.index].reference() else {
                    panel.clear();
                    panel.status = Some(Key::SearchScreenUnavailable);
                    cx.notify();
                    return;
                };
                let copy = ScreenCopy {
                    source,
                    destination: draft.destination,
                    text,
                };
                view.screen_request(Request::Save(copy), window, cx);
            },
        )
        .debug_selector(|| "screen-save".into());
        form.child(
            div()
                .flex()
                .flex_wrap()
                .gap(kit::SPACE_2)
                .child(kit::button(
                    "screen-cancel",
                    i18n::t(Key::CommonCancel, cx),
                    true,
                    cx,
                    move |view, window, cx| {
                        if let Some(panel) = &mut view.screen
                            && panel
                                .draft
                                .as_ref()
                                .is_some_and(|d| d.input.entity_id() == editor)
                        {
                            panel.cancel_edit(window, cx);
                        }
                    },
                ))
                .child(kit::primary(save, false, cx)),
        )
    }
}

#[cfg(test)]
fn saved_recording(
    cx: &mut gpui::TestAppContext,
) -> (
    tempfile::TempDir,
    Entity<crate::state::AppState>,
    Library,
    MeetingId,
) {
    use crate::{state::AppState, test_support};
    let dir = tempfile::tempdir().unwrap();
    let library = Library::open(dir.path().join("lib")).unwrap();
    let mut config = broscribe_core::config::Config::default();
    config.visual_context.meetings = true;
    let init = test_support::app_init_fake(
        test_support::test_paths(dir.path()),
        config,
        library,
        |req: &crate::jobs::FakeCliRequest<'_>, _: &mut dyn FnMut(&[u8])| {
            assert_ne!(
                req.words().first().map(|word| word.as_ref()),
                Some("search")
            );
            Ok(serde_json::json!({}))
        },
    );
    cx.update(crate::ui::theme::init);
    let state = cx.new(|cx| AppState::new(init, cx));
    let library = state.read_with(cx, |s, _| s.library().clone());
    let id = broscribe_core::test_support::saved_screen_text(&library);
    (dir, state, library, id)
}

#[cfg(test)]
#[gpui::test]
fn screen_edits_need_confirmation_and_reopen_separately_after_source_removal(
    cx: &mut gpui::TestAppContext,
) {
    use crate::ui::{
        a11y_tree::draw_and_read,
        kit::dialog_gate::{click, draw},
    };
    use crate::views::meeting::{MeetingTab, MeetingView};
    let (_dir, state, lib, id) = saved_recording(cx);
    state.update(cx, |state, cx| {
        state.navigate(
            Route::Search {
                query: String::new(),
            },
            cx,
        )
    });
    {
        let (search, cx) =
            cx.add_window_view(|window, cx| SearchView::new(state.clone(), window, cx));
        search.update_in(cx, |view, window, cx| view.show(String::new(), window, cx));
        cx.run_until_parked();
        click(cx, "search-screen-toggle", Role::Button);
        cx.simulate_input("BUG-42");
        cx.run_until_parked();
        click(cx, "screen-search-submit", Role::Button);
        click(cx, "screen-note", Role::Button);
        cx.update(|window, cx| {
            let input = &search
                .read(cx)
                .screen
                .as_ref()
                .unwrap()
                .draft
                .as_ref()
                .unwrap()
                .input;
            assert!(input.focus_handle(cx).is_focused(window));
            assert_eq!(input.read(cx).value().as_ref(), "Status BUG-42");
        });
        cx.simulate_keystrokes("escape");
        draw(cx);
        cx.update(|window, cx| {
            let panel = search.read(cx).screen.as_ref().unwrap();
            assert!(panel.draft.is_none() && panel.note_focus.is_focused(window));
        });
        click(cx, "screen-task", Role::Button);
        state.update(cx, |_, cx| {
            cx.emit(AppEvent::LibraryChanged(crate::watch::Changes {
                pending: true,
                ..Default::default()
            }))
        });
        draw(cx);
        cx.update(|window, cx| {
            let panel = search.read(cx).screen.as_ref().unwrap();
            assert!(panel.draft.is_none() && panel.focused(window, cx));
            assert_eq!(panel.status, Some(Key::ScreenDraftClosed));
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        click(cx, "screen-task", Role::Button);
        let input = search.read_with(cx, |view, _| {
            view.screen
                .as_ref()
                .unwrap()
                .draft
                .as_ref()
                .unwrap()
                .input
                .clone()
        });
        input.update_in(cx, |input, window, cx| input.set_value("   ", window, cx));
        click(cx, "screen-save", Role::Button);
        assert!(search.read_with(cx, |v, _| {
            v.screen.as_ref().unwrap().draft.as_ref().unwrap().invalid
        }));
        input.update_in(cx, |input, window, cx| {
            input.set_value("Verify the estimate", window, cx)
        });
        assert!(
            lib.write(|tx| visual::screen_copies(tx, &id))
                .unwrap()
                .items
                .is_empty()
        );
        click(cx, "screen-save", Role::Button);
        search.read_with(cx, |v, _| {
            let panel = v.screen.as_ref().unwrap();
            assert_eq!(panel.saved.as_ref(), Some(&id));
            assert!(panel.page.is_none() && panel.draft.is_none() && v.query.is_empty());
        });
        // Fill a second page before removing the source.
        lib.write(|tx| {
            let source = visual::screen_copies(tx, &id)?.items.remove(0).source;
            for n in 1..=5 {
                visual::save_screen_copy(
                    tx,
                    ScreenCopy {
                        source: source.clone(),
                        destination: ScreenDestination::Note,
                        text: format!("Follow up {n}"),
                    },
                )?;
            }
            Ok(())
        })
        .unwrap();
        click(cx, "screen-search-submit", Role::Button);
        click(cx, "screen-note", Role::Button);
        std::fs::remove_file(
            lib.meeting_dir(&id)
                .unwrap()
                .join(broscribe_core::cleanup::VISUAL_CONTEXT),
        )
        .unwrap();
        click(cx, "screen-save", Role::Button);
        search.read_with(cx, |v, _| {
            let panel = v.screen.as_ref().unwrap();
            assert!(panel.page.is_none() && panel.draft.is_none());
            assert_eq!(panel.status, Some(Key::SearchScreenUnavailable));
        });
    }
    assert_eq!(
        lib.write(|tx| visual::screen_copies(tx, &id))
            .unwrap()
            .items
            .len(),
        6
    );
    state.update(cx, |s, cx| s.open_meeting(id.clone(), cx));
    let (meeting, cx) = cx.add_window_view(|w, cx| MeetingView::new(state, id, w, cx));
    cx.run_until_parked();
    meeting.update(cx, |view, cx| view.set_tab(MeetingTab::Overview, cx));
    cx.simulate_resize(gpui::size(1280_u32.into(), 1150_u32.into()));
    // Close the summary so its provider setup prompt doesn't push later
    // disclosures out of the viewport.
    click(cx, "about-summary", Role::Button);
    let tree = cx.update(draw_and_read);
    assert!(tree.all("screen-copy-0").is_empty());
    let point = kit::dialog_gate::center(cx, "about-screen", Role::Button);
    let area = cx.debug_bounds("meeting-about").unwrap();
    assert!(area.contains(&point), "{area:?} {point:?}");
    // The wide layout keeps Summary visible while using the speaker rail.
    meeting.update(cx, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
    click(cx, "about-screen", Role::Button);
    let first = cx.update(draw_and_read);
    click(cx, "screen-copies-next", Role::Button);
    let second = cx.update(draw_and_read);
    assert!(second.all("screen-copy-0").is_empty());
    assert!((0..6).any(|i| {
        let page = if i < 5 { &first } else { &second };
        page.read(page.find(&format!("screen-copy-{i}"))).1 == "Local task · Verify the estimate"
    }));
    assert_eq!(second.all("screen-copy-5").len(), 1);
    click(cx, "screen-copies-prev", Role::Button);
    assert_eq!(cx.update(draw_and_read).all("screen-copy-0").len(), 1);
    meeting.update(cx, |view, cx| view.set_tab(MeetingTab::Notes, cx));
    meeting.update(cx, |view, cx| view.set_tab(MeetingTab::Overview, cx));
    assert!(cx.update(draw_and_read).all("screen-copy-0").is_empty());
}

#[cfg(test)]
#[gpui::test]
fn saved_text_uses_its_own_query_and_rechecks_before_jumping(cx: &mut gpui::TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    use std::sync::Mutex;
    let (_dir, state, library, id) = saved_recording(cx);
    let path = library
        .meeting_dir(&id)
        .unwrap()
        .join(broscribe_core::cleanup::VISUAL_CONTEXT);
    let (view, cx) = cx.add_window_view(|window, cx| SearchView::new(state.clone(), window, cx));
    let jumps = Arc::new(Mutex::new(Vec::new()));
    let record = jumps.clone();
    let _events = cx.update(|_, cx| {
        cx.subscribe(&state, move |_, event: &AppEvent, _| {
            if let AppEvent::OpenMeetingTime { id, at, speaker } = event {
                assert!(speaker.is_none());
                record.lock().unwrap().push((id.clone(), *at));
            }
        })
    });
    for removed in [false, true] {
        state.update(cx, |state, cx| {
            state.navigate(
                Route::Search {
                    query: String::new(),
                },
                cx,
            )
        });
        view.update_in(cx, |v, window, cx| v.show(String::new(), window, cx));
        cx.run_until_parked();
        click(cx, "search-screen-toggle", Role::Button);
        cx.simulate_input("BUG-42");
        cx.run_until_parked();
        kit::dialog_gate::draw(cx);
        cx.update(|window, cx| assert!(view.read(cx).screen.as_ref().unwrap().focused(window, cx)));
        view.read_with(cx, |v, cx| {
            assert_eq!(
                v.screen.as_ref().unwrap().input.read(cx).value().as_ref(),
                "BUG-42"
            )
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.query.is_empty());
            let panel = v.screen.as_ref().unwrap();
            assert_eq!(
                panel.page.as_ref().map(|p| p.text.as_str()),
                Some("Status BUG-42"),
                "{:?}",
                panel.status
            );
        });
        if removed {
            std::fs::remove_file(&path).unwrap();
        } else {
            kit::dialog_gate::draw(cx);
            cx.update(|window, cx| {
                window.focus_next(cx); // Search
                window.focus_next(cx); // Next
                window.draw(cx).clear(cx);
            });
            cx.simulate_keystrokes("enter");
            cx.simulate_event(gpui::KeyUpEvent {
                keystroke: gpui::Keystroke::parse("enter").unwrap(),
            });
            cx.run_until_parked();
            kit::dialog_gate::draw(cx);
            cx.update(|window, cx| {
                assert!(view.read(cx).screen.as_ref().unwrap().focused(window, cx))
            });
        }
        click(cx, "screen-open", Role::Button);
        assert_eq!(&*jumps.lock().unwrap(), &[(id.clone(), 12.0)]);
        if removed {
            view.read_with(cx, |v, _| {
                let panel = v.screen.as_ref().unwrap();
                assert!(panel.page.is_none() && panel.status == Some(Key::SearchScreenUnavailable));
            });
            cx.simulate_keystrokes("escape");
            assert!(view.read_with(cx, |v, _| v.screen.is_none()));
        }
    }
}
