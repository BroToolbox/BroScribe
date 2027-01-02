//! Saved excerpts have their own local field. Do not copy words to or
//! from the toolbar, whose query can go to a remote embedding provider.
use super::{SearchEvent, SearchView};
use crate::i18n::{self, Key};
use crate::state::{AppEvent, Route};
use crate::ui::{format::format_clock, kit, text_line};
use broscribe_core::{
    Library, MeetingId, Result,
    ledger::visual::{ScreenHit, ScreenIndex},
    schema,
};
use chrono::{DateTime, FixedOffset};
use gpui::component::input::{InputEvent, InputState};
use gpui::{
    AppContext as _, Context, Div, Entity, Focusable as _, InteractiveElement as _,
    ParentElement as _, Role, Styled as _, Subscription, Task, Window, div,
};
use std::sync::Arc;

const LIMIT: usize = 20;

pub(super) struct Panel {
    input: Entity<InputState>,
    _subscriptions: [Subscription; 2],
    task: Option<Task<()>>,
    status: Option<Key>,
    page: Option<Page>,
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
    Show(Arc<[ScreenHit]>, usize),
    Open(ScreenHit),
}

enum Reply {
    Message(Key),
    Show(Page),
    Open(MeetingId, f64, DateTime<FixedOffset>),
}

impl Request {
    fn run(self, lib: &Library) -> Result<Reply> {
        lib.write(|tx| {
            let (hits, index) = match self {
                Self::Find(query) => {
                    let hits = ScreenIndex::rebuild(tx)?.search(tx, &query, LIMIT + 1)?;
                    if hits.is_empty() {
                        return Ok(Reply::Message(Key::SelectNoMatches));
                    }
                    (Arc::from(hits), 0)
                }
                Self::Show(hits, index) => (hits, index),
                Self::Open(hit) => {
                    return Ok(hit
                        .with_excerpt(tx, |meeting, cue, end| {
                            Reply::Open(meeting.clone(), cue.first_ms as f64 / 1000., end)
                        })?
                        .unwrap_or(Reply::Message(Key::SearchScreenUnavailable)));
                }
            };
            Ok(hits[index]
                .with_excerpt(tx, |_, cue, end| {
                    Reply::Show(Page {
                        hits: hits.clone(),
                        index,
                        text: cue.text.clone(),
                        app: cue.app.as_str().to_owned(),
                        at: cue.first_ms as f64 / 1000.,
                        end,
                    })
                })?
                .unwrap_or(Reply::Message(Key::SearchScreenUnavailable)))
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
        let changes = cx.subscribe(&self.state, |view, _, event: &AppEvent, cx| {
            match event {
                AppEvent::ForgetSearches => view.screen = None,
                AppEvent::LibraryChanged(change) if change.pending => {
                    if let Some(panel) = &mut view.screen {
                        panel.clear();
                    }
                }
                _ => return,
            }
            cx.notify();
        });
        input.focus_handle(cx).focus(window, cx);
        self.screen = Some(Panel {
            input,
            _subscriptions: [edit, changes],
            task: None,
            status: None,
            page: None,
        });
    }

    pub(super) fn find_screen(&mut self, cx: &mut Context<Self>) {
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
        self.screen_request(Request::Find(query), cx);
    }

    fn screen_request(&mut self, request: Request, cx: &mut Context<Self>) {
        let Some(panel) = &mut self.screen else {
            return;
        };
        panel.clear();
        panel.status = Some(Key::CommonLoading);
        let state = self.state.read(cx);
        let lib = state.library().clone();
        let visit = state.route_visit();
        let work = cx.background_spawn(async move { request.run(&lib) });
        // The panel owns both the foreground continuation and the expiry
        // timer. Editing, leaving or replacing the panel cancels both.
        panel.task = Some(cx.spawn(async move |view, cx| {
            let reply = work
                .await
                .unwrap_or(Reply::Message(Key::SearchScreenUnavailable));
            let Ok(Some(wait)) = view.update(cx, |view, cx| {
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
                match reply {
                    Reply::Message(key) => panel.status = Some(key),
                    Reply::Show(page) if page.end > schema::now() => {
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
            let _ = view.update(cx, |view, cx| {
                if let Some(panel) = &mut view.screen {
                    panel.page = None;
                    panel.status = Some(Key::SearchScreenUnavailable);
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

impl Panel {
    pub(super) fn focused(&self, window: &Window, cx: &gpui::App) -> bool {
        self.input.focus_handle(cx).is_focused(window) && !self.input.read(cx).is_composing()
    }

    pub(super) fn clear(&mut self) {
        self.task = None;
        self.status = None;
        self.page = None;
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
                            .on_click(cx.listener(|view, _, _, cx| view.find_screen(cx))),
                    ),
            );
        if let Some(key) = self.status {
            return column.child(
                text_line("screen-search-status", Role::Status, t(key)).whitespace_normal(),
            );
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
        if page.hits.len() > LIMIT {
            column = column.child(
                text_line("screen-search-more", Role::Label, t(Key::SearchScreenMore))
                    .whitespace_normal(),
            );
        }
        let mut buttons = div().flex().flex_wrap().gap(kit::SPACE_2);
        for (id, label, step) in [
            ("screen-prev", Key::MeetingTranscriptPrevious, -1),
            ("screen-next", Key::MeetingTranscriptNext, 1),
            ("screen-open", Key::ActionsOpenMeeting, 0),
        ] {
            let Some(target) = page.index.checked_add_signed(step).filter(|i| *i < count) else {
                continue;
            };
            let hits = page.hits.clone();
            let index = page.index;
            buttons = buttons.child(
                kit::Button::new(id)
                    .debug_selector(move || id.into())
                    .label(t(label))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        let Some(panel) = &view.screen else { return };
                        let Some(page) = &panel.page else {
                            return;
                        };
                        if page.index != index || !Arc::ptr_eq(&page.hits, &hits) {
                            return;
                        }
                        // The current button may disappear while loading or at the last hit.
                        panel.input.focus_handle(cx).focus(window, cx);
                        view.screen_request(
                            if step == 0 {
                                Request::Open(hits[index].clone())
                            } else {
                                Request::Show(hits.clone(), target)
                            },
                            cx,
                        );
                    })),
            );
        }
        column.child(buttons)
    }
}

#[cfg(test)]
#[gpui::test]
fn saved_text_uses_its_own_query_and_rechecks_before_jumping(cx: &mut gpui::TestAppContext) {
    use crate::{state::AppState, test_support, ui::kit::dialog_gate::click};
    use std::sync::Mutex;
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
