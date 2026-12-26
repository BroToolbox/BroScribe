//! Settings host inside [`MainWindow`].

use gpui::component::Root;
use gpui::{AnyWindowHandle, App, Entity, Global, WeakEntity, Window, WindowHandle};

use crate::state::{AppState, Route, SettingsPage, SummarySettingsSection};
use crate::ui::{MainWindow, PendingLeaveAction};
use crate::views::settings::{SettingsExit, SettingsPageFollowUp, SettingsView};
use crate::views::setup::SetupDeps;

use super::windows;

struct MainSettingsHost {
    window: WindowHandle<Root>,
    view: WeakEntity<MainWindow>,
}

impl Global for MainSettingsHost {}

pub(crate) fn register_main_window(
    window: WindowHandle<Root>,
    view: WeakEntity<MainWindow>,
    cx: &mut App,
) {
    cx.set_global(MainSettingsHost { window, view });
}

fn live_host(cx: &App) -> Option<(WindowHandle<Root>, Entity<MainWindow>)> {
    let host = cx.try_global::<MainSettingsHost>()?;
    let view = host.view.upgrade()?;
    Some((host.window, view))
}

pub(crate) fn live_main_window(cx: &App) -> Option<WindowHandle<Root>> {
    live_host(cx).map(|(window, _)| window)
}

pub(crate) fn take_closed_main_window(id: gpui::WindowId, cx: &mut App) -> bool {
    let matches = cx
        .try_global::<MainSettingsHost>()
        .is_some_and(|host| host.window.window_id() == id);
    if matches {
        cx.remove_global::<MainSettingsHost>();
    }
    matches
}

fn host_settings_entity(cx: &App) -> Option<Entity<SettingsView>> {
    let (_, main) = live_host(cx)?;
    main.read(cx).settings_entity()
}

#[cfg(test)]
pub(crate) fn host_settings_open_for_test(cx: &App) -> bool {
    live_host(cx).is_some_and(|(_, main)| main.read(cx).is_settings_open())
}

pub(crate) fn finish_leave_settings(window: &mut Window, cx: &mut App) {
    let Some((_, main)) = live_host(cx) else {
        return;
    };
    main.update(cx, |main, cx| {
        main.leave_settings(window, cx);
    });
}

pub(crate) fn clear_pending_leave(cx: &mut App) {
    if let Some((_, main)) = live_host(cx) {
        main.update(cx, |main, _| main.clear_pending_leave());
    }
}

pub(crate) fn leave_to_route(route: Route, _window: &mut Window, cx: &mut App) -> bool {
    leave_to(PendingLeaveAction::Route(route), cx)
}

pub(crate) fn leave_to(action: PendingLeaveAction, cx: &mut App) -> bool {
    let Some((handle, main)) = live_host(cx) else {
        return false;
    };
    cx.defer(move |cx| {
        let _ = AnyWindowHandle::from(handle).update(cx, |_, window, cx| {
            main.update(cx, |main, cx| {
                main.leave_settings_then(action, window, cx);
            });
        });
    });
    true
}

pub(crate) fn navigate_route(route: Route, cx: &mut App) -> bool {
    let Some((handle, main)) = live_host(cx) else {
        return false;
    };
    if !main.read(cx).is_settings_open() {
        return false;
    }
    let attempt = move |cx: &mut App, route: Route| {
        AnyWindowHandle::from(handle).update(cx, |_, window, cx| {
            main.update(cx, |main, cx| {
                main.leave_settings_then(PendingLeaveAction::Route(route), window, cx);
            });
            window.activate_window();
        })
    };
    if attempt(cx, route.clone()).is_ok() {
        return true;
    }
    if cx
        .windows()
        .into_iter()
        .any(|live| live.window_id() == handle.window_id())
    {
        cx.defer(move |cx| {
            let _ = attempt(cx, route);
        });
        return true;
    }
    false
}

pub(crate) fn has_unsaved_edits(cx: &App) -> bool {
    host_settings_entity(cx).is_some_and(|view| view.read(cx).has_unsaved_edits(cx))
}

pub fn prepare_to_quit(on_resolved: SettingsExit, cx: &mut App) -> bool {
    let Some((handle, main)) = live_host(cx) else {
        return true;
    };
    let Some(view) = main.read(cx).settings_entity() else {
        return true;
    };
    if !main.read(cx).is_settings_open() && !view.read(cx).needs_quit_guard(cx) {
        return true;
    }
    let prompt_or_open = move |cx: &mut App, continue_if_ready: bool| {
        AnyWindowHandle::from(handle).update(cx, |_, window, cx| {
            let ready = view.update(cx, |settings, cx| {
                settings.prepare_to_quit(window, cx, on_resolved)
            });
            if !ready {
                main.update(cx, |main, cx| {
                    main.open_settings_after_guard(window, cx);
                });
                cx.activate(true);
                window.activate_window();
            } else if continue_if_ready {
                on_resolved(window, cx);
            }
            ready
        })
    };
    match prompt_or_open(cx, false) {
        Ok(ready) => ready,
        Err(_) => {
            // Re-entrant update of MainWindow itself: defer only if the window is still open.
            let still_live = cx
                .windows()
                .into_iter()
                .any(|live| live.window_id() == handle.window_id());
            if !still_live {
                return true;
            }
            cx.defer(move |cx| {
                let _ = prompt_or_open(cx, true);
            });
            false
        }
    }
}

pub struct LibrarySwitchQuit(Entity<SettingsView>);

impl LibrarySwitchQuit {
    pub(crate) fn cancel(self, cx: &mut App) {
        self.0.update(cx, SettingsView::cancel_library_switch);
    }

    pub fn resume(self, cx: &mut App) {
        self.0.update(cx, SettingsView::resume_library_switch);
    }
}

pub fn hold_library_switch_for_quit(cx: &mut App) -> Option<LibrarySwitchQuit> {
    let view = host_settings_entity(cx)?;
    view.update(cx, |view, _| view.hold_library_switch_for_quit())
        .then_some(LibrarySwitchQuit(view))
}

pub(crate) fn library_switch_blocks_quit(cx: &App) -> bool {
    host_settings_entity(cx).is_some_and(|view| view.read(cx).library_switch_blocks_leave())
}

pub fn show_calendar(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    provider: &str,
    cx: &mut App,
) -> gpui::Result<()> {
    show_with_follow_up(
        state,
        deps,
        Some(SettingsPage::Calendars),
        SettingsPageFollowUp::CalendarProvider(provider.to_owned()),
        cx,
    )
}

pub fn show_summary_section(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    section: SummarySettingsSection,
    cx: &mut App,
) -> gpui::Result<()> {
    show_with_follow_up(
        state,
        deps,
        Some(SettingsView::page_for_summary_section(section)),
        SettingsPageFollowUp::SummarySection(section),
        cx,
    )
}

pub fn show_word_list(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<()> {
    show_with_follow_up(
        state,
        deps,
        Some(SettingsPage::SpeechAndVoices),
        SettingsPageFollowUp::WordList,
        cx,
    )
}

pub(crate) fn show_your_voice(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<()> {
    show_with_follow_up(
        state,
        deps,
        Some(SettingsPage::SpeechAndVoices),
        SettingsPageFollowUp::YourVoice,
        cx,
    )
}

pub fn show_updates(state: &Entity<AppState>, deps: &SetupDeps, cx: &mut App) -> gpui::Result<()> {
    let recording = state
        .read(cx)
        .daemon()
        .is_some_and(|daemon| daemon.read(cx).panel.recording.is_some());
    let check = !recording
        && crate::views::update::UpdateNotices::current(cx)
            .is_none_or(|notices| notices.menu_state(false) == crate::menu::UpdateMenu::Check);
    let follow_up = if check {
        SettingsPageFollowUp::CheckUpdates
    } else {
        SettingsPageFollowUp::None
    };
    show_with_follow_up(state, deps, Some(SettingsPage::Updates), follow_up, cx)
}

pub fn show(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    page: Option<SettingsPage>,
    cx: &mut App,
) -> gpui::Result<()> {
    show_with_follow_up(state, deps, page, SettingsPageFollowUp::None, cx)
}

fn show_with_follow_up(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    page: Option<SettingsPage>,
    follow_up: SettingsPageFollowUp,
    cx: &mut App,
) -> gpui::Result<()> {
    windows::activate_for_regular_window(cx);
    if let Some((handle, main)) = live_host(cx) {
        let open = move |cx: &mut App, follow_up: SettingsPageFollowUp| {
            AnyWindowHandle::from(handle).update(cx, |_, window, cx| {
                main.update(cx, |main, cx| {
                    main.open_settings_with_follow_up(page, true, follow_up, window, cx)
                });
                window.activate_window();
            })
        };
        if open(cx, follow_up.clone()).is_ok() {
            return Ok(());
        }
        if cx
            .windows()
            .into_iter()
            .any(|live| live.window_id() == handle.window_id())
        {
            cx.defer(move |cx| {
                let _ = open(cx, follow_up);
            });
            return Ok(());
        }
    }
    let handle = match crate::ui::open_main_window(state, deps, cx) {
        Ok(handle) => handle,
        Err(error) => {
            windows::settle_presence(cx);
            return Err(error);
        }
    };
    if let Some((registered, main)) = live_host(cx)
        && registered == handle
    {
        AnyWindowHandle::from(handle).update(cx, |_, window, cx| {
            main.update(cx, |main, cx| {
                main.open_settings_with_follow_up(page, true, follow_up, window, cx)
            });
            window.activate_window();
        })?;
    } else {
        let _ = AnyWindowHandle::from(handle).update(cx, |_, window, _| window.activate_window());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::{Library, config::Config};
    use broscribe_platform::fakes::{FakeMicCapture, FakePaths, FakeSystemInfo};
    use broscribe_platform::resolve_paths;
    use gpui::component::ActiveTheme as _;
    use gpui::{AppContext as _, TestAppContext, VisualContext as _, VisualTestContext, px};
    use std::sync::Arc;

    fn test_state_and_deps(
        dir: &std::path::Path,
        cx: &mut TestAppContext,
    ) -> (Entity<AppState>, SetupDeps) {
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    resolve_paths(&FakePaths::new(dir)).unwrap(),
                    Config::default(),
                    Library::open(dir.join("library")).unwrap(),
                    dir.join("synthetic-cli"),
                ),
                cx,
            )
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        (state, deps)
    }

    #[gpui::test]
    fn settings_shortcut_reuses_the_window_and_reopens_the_last_pane(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        crate::test_support::open_meetings(&state, cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(|cx| {
            gpui::init(cx);
            crate::ui_state::install(&data, cx);
            let state = state.clone();
            let deps = deps.clone();
            crate::menu::install_app_menu(
                Some(&state.clone()),
                move |action, cx| {
                    if action == crate::menu::AppCommand::Settings {
                        show(&state, &deps, None, cx).unwrap();
                    }
                },
                cx,
            );
        });

        let main_window = cx.update(|cx| crate::ui::open_main_window(&state, &deps, cx).unwrap());
        cx.dispatch_action(main_window.into(), crate::menu::OpenSettings);
        let handle = cx.update(|cx| live_host(cx).unwrap().0);
        assert_eq!(handle.window_id(), main_window.window_id());
        assert_eq!(
            VisualTestContext::from_window(handle.into(), cx)
                .window_title()
                .as_deref(),
            Some(windows::title("General").as_str())
        );
        VisualTestContext::from_window(handle.into(), cx).deactivate_window();
        Config::update(&data, |config| {
            config.consent_reminder = true;
            Ok(())
        })
        .unwrap();
        handle
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        assert!(state.read_with(cx, |state, _| state.config().consent_reminder));
        cx.update(|cx| show_calendar(&state, &deps, "google", cx).unwrap());
        assert_eq!(
            cx.update(|cx| live_host(cx).unwrap().0.window_id()),
            handle.window_id()
        );
        assert_eq!(
            VisualTestContext::from_window(handle.into(), cx)
                .window_title()
                .as_deref(),
            Some(windows::title("Calendars").as_str())
        );
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::Updates), cx).unwrap());
        assert_eq!(
            VisualTestContext::from_window(handle.into(), cx)
                .window_title()
                .as_deref(),
            Some(windows::title("Updates").as_str())
        );
        handle
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        let saved = crate::ui_state::UiState::load(&data.join(crate::ui_state::FILE_NAME));
        assert!(saved.main_window.is_some());
        assert_eq!(saved.settings_page.as_deref(), Some("updates"));
        cx.update(|cx| crate::ui_state::install(&data, cx));
        let empty = cx.add_empty_window().window_handle();
        cx.dispatch_action(empty, crate::menu::OpenSettings);
        let reopened = cx.update(|cx| live_host(cx).unwrap().0);
        assert_ne!(reopened.window_id(), handle.window_id());
        assert_eq!(
            VisualTestContext::from_window(reopened.into(), cx)
                .window_title()
                .as_deref(),
            Some(windows::title("Updates").as_str())
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.route().clone()),
            crate::state::Route::Meetings
        );
    }

    /// ACC-07: Settings opens with focus on the page's first control, also
    /// when another window opens it at a page, and moving through the page
    /// list keeps focus in the list.
    #[gpui::test]
    fn settings_opens_on_the_first_control_of_its_page(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::General), cx).unwrap());
        let (handle, main, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        // The first frame draws the page, the next starts on its first control.
        let settle = |vcx: &mut VisualTestContext| {
            vcx.run_until_parked();
            vcx.update(|window, cx| {
                window.draw(cx).clear(cx);
                window.simulate_next_frame(cx);
                window.draw(cx).clear(cx);
            });
        };
        // The focused element, by the ID the accessibility tree records.
        let focused_id = |vcx: &mut VisualTestContext| {
            vcx.update(|window, cx| {
                window.activate_a11y_for_tests();
                window.draw(cx).clear(cx);
                let tree: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                let focus = tree["gpui_focus"].as_str().expect("something has focus");
                tree["nodes"][focus]["element_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
        };
        let in_pane = |vcx: &mut VisualTestContext| {
            vcx.update(|window, cx| {
                let (pane, _) = view.read(cx).page_focus_for_test();
                let list = main.read(cx).settings_list_focus();
                assert!(!pane.is_focused(window), "moved past the anchor");
                assert!(pane.contains_focused(window, cx), "inside the page");
                assert!(!list.is_focused(window));
            });
        };
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        settle(vcx);
        in_pane(vcx);
        // App language is General's first focusable control; the settings-login
        // switch further down also renders from config while its CLI read is pending.
        assert_eq!(focused_id(vcx), "Name(\"app-language\")");
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let switch = &tree.nodes[tree.find("settings-login")];
            assert_eq!(switch.role, "Switch");
            assert!(
                switch.actions.iter().any(|action| action == "Focus"),
                "settings-login switch should support Focus while CLI read is pending: {:?}",
                switch.actions
            );
        });
        vcx.simulate_resize(windows::px_size((720., 600.)));
        vcx.update(|_, cx| {
            let size = broscribe_core::config::ReadingSize::Largest;
            state.update(cx, |state, cx| {
                let mut config = state.config().clone();
                config.appearance.reading_size = size;
                state.set_config(config, cx);
            });
            crate::ui::apply_reading_size(size, cx);
        });
        settle(vcx);
        vcx.update(|window, _| {
            let nodes = gpui::base::test_support::snapshots(window);
            let bounds = |id| {
                nodes
                    .iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                    })
                    .unwrap_or_else(|| panic!("{id} was not laid out"))
                    .bounds()
            };
            let note = bounds("settings-login-note");
            let switch = bounds("settings-login");
            assert!(note.right() <= window.viewport_size().width, "{note:?}");
            assert!(switch.right() <= window.viewport_size().width, "{switch:?}");
            assert!(note.right() <= switch.left(), "{note:?}, {switch:?}");
        });
        // Focus the Settings sidebar list, move to About, and open its first control.
        vcx.update(|window, cx| {
            main.read(cx)
                .settings_list_focus()
                .clone()
                .focus(window, cx);
        });
        vcx.simulate_keystrokes("end");
        settle(vcx);
        vcx.update(|window, cx| {
            let (_, page) = view.read(cx).page_focus_for_test();
            assert_eq!(page, SettingsPage::About);
            assert!(main.read(cx).settings_list_focus().is_focused(window));
        });
        vcx.simulate_keystrokes("enter");
        settle(vcx);
        in_pane(vcx);
        assert_eq!(focused_id(vcx), "Name(\"about-open-setup\")");

        vcx.update(|_, cx| {
            let size = broscribe_core::config::ReadingSize::Standard;
            state.update(cx, |state, cx| {
                let mut config = state.config().clone();
                config.appearance.reading_size = size;
                state.set_config(config, cx);
            });
            crate::ui::apply_reading_size(size, cx);
        });

        // Opened at another page from elsewhere: that page's first control, in the same window.
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::Storage), cx).unwrap());
        assert_eq!(
            cx.update(|cx| live_host(cx).unwrap().0.window_id()),
            handle.window_id()
        );
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        settle(vcx);
        in_pane(vcx);
        // Storage starts with the library folder's reveal button.
        assert_eq!(focused_id(vcx), "Name(\"reveal-library\")");

        // Arrows in the page list change the page and keep focus there.
        vcx.update(|window, cx| {
            main.read(cx)
                .settings_list_focus()
                .clone()
                .focus(window, cx);
        });
        vcx.simulate_keystrokes("down");
        settle(vcx);
        vcx.update(|window, cx| {
            let (_, page) = view.read(cx).page_focus_for_test();
            assert_ne!(page, SettingsPage::Storage);
            assert!(main.read(cx).settings_list_focus().is_focused(window));
        });
    }

    #[gpui::test]
    fn main_window_settings_shell_and_guards(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        use gpui::Role;

        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });

        // Tray-only Settings launch opens MainWindow directly in Settings.
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::General), cx).unwrap());
        let (handle, main, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);

        // Wide layout (>= 1040 px) renders all 14 ordered sections and short-height Owned scroll.
        vcx.simulate_resize(windows::px_size((1280., 360.)));
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list = &tree.nodes[tree.find("settings-sidebar-owner")];
            assert_eq!(list.role, "ListBox");
            assert_eq!(list.name, "Settings panes");
            let names: Vec<_> = list
                .children
                .iter()
                .map(|idx| tree.nodes[*idx].name.as_str())
                .collect();
            let expected: Vec<_> = SettingsPage::ALL.iter().map(|p| p.title()).collect();
            assert_eq!(names, expected);
            assert!(
                tree.nodes
                    .iter()
                    .any(|n| n.role == "Button" && n.name == "Back to app")
            );
        });
        for (size, w, h) in [
            (ReadingSize::Standard, 1280., 320.),
            (ReadingSize::Largest, 2400., 520.),
        ] {
            vcx.simulate_resize(windows::px_size((w, h)));
            vcx.update(|window, cx| {
                crate::ui::apply_reading_size(size, cx);
                window.set_rem_size(cx.theme().font_size);
                window.refresh();
            });
            crate::ui::kit::assert_owned_region(
                vcx,
                &format!("settings sidebar at {size:?}"),
                "settings-sidebar-pages",
                "Settings panes",
                &vec!["down"; 13],
                &vec!["up"; 13],
            );
        }
        vcx.update(|window, cx| {
            crate::ui::apply_reading_size(ReadingSize::Standard, cx);
            window.set_rem_size(cx.theme().font_size);
        });

        // Narrow width (< 1040 px) collapses sidebar into the icon rail and keeps tooltips.
        vcx.simulate_resize(windows::px_size((900., 700.)));
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let list = &tree.nodes[tree.find("settings-sidebar-owner")];
            assert_eq!(list.children.len(), 14);
        });
        let rail_width = vcx
            .debug_bounds("settings-sidebar-pages")
            .unwrap()
            .size
            .width;
        assert!(
            rail_width < px(96.),
            "expected narrow rail, got {rail_width:?}"
        );

        // Back to app and Escape return to the previous app route cleanly.
        vcx.simulate_resize(windows::px_size((1280., 800.)));
        crate::ui::kit::dialog_gate::click(vcx, "settings-back-to-app", Role::Button);
        vcx.run_until_parked();
        vcx.update(|_, cx| assert!(!main.read(cx).is_settings_open()));

        cx.update(|cx| show(&state, &deps, Some(SettingsPage::Dictation), cx).unwrap());
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("settings-dictation-shortcuts-heading");
        });
        vcx.simulate_keystrokes("escape");
        vcx.run_until_parked();
        vcx.update(|_, cx| assert!(!main.read(cx).is_settings_open()));

        // Dirty summary instructions block Back to app, Escape, section switch, and Window close.
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::SummariesAndAi), cx).unwrap());
        vcx.update(|window, cx| {
            view.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("Unsaved instructions", window, cx);
            });
        });
        crate::ui::kit::dialog_gate::click(vcx, "settings-back-to-app", Role::Button);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
            assert!(main.read(cx).is_settings_open());
        });
        vcx.simulate_keystrokes("escape");
        vcx.update(|window, cx| {
            use gpui::component::WindowExt as _;
            assert!(!window.has_active_dialog(cx));
        });

        // Section switch hits the same guard cleanly.
        vcx.update(|window, cx| {
            let switched = main.update(cx, |m, cx| {
                m.select_settings_page(SettingsPage::Notifications, false, window, cx)
            });
            assert!(!switched);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
        });
        crate::ui::kit::dialog_gate::click(vcx, "summary-close-discard", Role::Button);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(view.read(cx).current_page(), SettingsPage::Notifications);
        });

        // LibrarySwitch::Waiting allows Back to app while blocking MainWindow close.
        vcx.update(|_, cx| {
            view.update(cx, |s, cx| {
                s.set_library_switch_waiting_for_test(dir.path().join("next-lib"), cx);
            });
        });
        crate::ui::kit::dialog_gate::click(vcx, "settings-back-to-app", Role::Button);
        vcx.run_until_parked();
        vcx.update(|_, cx| assert!(!main.read(cx).is_settings_open()));
        assert!(
            !vcx.simulate_close(),
            "pending library switch blocks window close"
        );
        vcx.update(|_, cx| assert!(main.read(cx).is_settings_open()));
    }

    #[gpui::test]
    fn setup_show_adopts_single_main_window_and_protects_dirty_drafts(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });

        // Setup opens Settings directly while Shell's window slot starts as None.
        let mut shell_window = None;
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::SummariesAndAi), cx).unwrap());
        let (handle, main, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.update(|window, cx| {
            view.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("Draft from setup link", window, cx);
            });
        });

        // Opening Main via Shell adopts the live host handle instead of creating a second window.
        cx.update(|cx| {
            crate::ui::show_main_window(&mut shell_window, &state, &deps, cx);
        });
        assert_eq!(shell_window, Some(handle));
        vcx.update(|_, cx| {
            let (current_handle, current_main) = live_host(cx).unwrap();
            assert_eq!(current_handle, handle);
            assert_eq!(current_main, main);
            assert!(!prepare_to_quit(|_, _| {}, cx));
        });
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
        });
    }

    #[gpui::test]
    fn prepare_to_quit_fails_closed_when_called_reentrantly_from_main_window(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });

        cx.update(|cx| show(&state, &deps, Some(SettingsPage::SummariesAndAi), cx).unwrap());
        let (handle, main, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.update(|window, cx| {
            view.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("Unsaved on quit", window, cx);
            });
        });

        // Invoking prepare_to_quit while MainWindow is already updating cannot acquire the window
        // handle synchronously; it must fail closed (false) and defer opening the guard prompt.
        let ready = cx.update(|cx| {
            handle
                .update(cx, |_, _, cx| prepare_to_quit(|_, _| {}, cx))
                .unwrap()
        });
        assert!(!ready);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            use gpui::component::WindowExt as _;
            assert!(window.has_active_dialog(cx));
            assert!(main.read(cx).is_settings_open());
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
        });
    }

    #[gpui::test]
    fn hidden_meeting_and_rename_shortcuts_are_blocked_behind_settings(cx: &mut TestAppContext) {
        use broscribe_core::MeetingId;
        use gpui::Role;

        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let seed = {
            let library = state.read_with(cx, |state, _| state.library().clone());
            crate::views::person_picker::fixtures::seed(&library)
        };
        let _meeting_id: MeetingId = seed.meeting.clone();
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
            state.update(cx, |state, cx| {
                state.open_meeting(seed.meeting.clone(), cx);
            });
        });

        let handle = cx.update(|cx| crate::ui::open_main_window(&state, &deps, cx).unwrap());
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            window.draw(cx).clear(cx);
        });

        cx.update(|cx| show(&state, &deps, Some(SettingsPage::About), cx).unwrap());
        vcx.run_until_parked();

        // Dispatch DeleteMeeting and RenameMeeting while Settings is open over the Meeting route.
        cx.dispatch_action(handle.into(), crate::menu::DeleteMeeting);
        cx.dispatch_action(handle.into(), crate::menu::RenameMeeting);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            use gpui::component::WindowExt as _;
            let main = live_host(cx).unwrap().1;
            assert!(main.read(cx).is_settings_open());
            assert!(
                !window.has_active_dialog(cx),
                "hidden meeting delete dialog must not open while Settings is shown"
            );
            let focused_id = {
                window.activate_a11y_for_tests();
                window.draw(cx).clear(cx);
                let tree: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                tree["gpui_focus"]
                    .as_str()
                    .and_then(|node| tree["nodes"][node]["element_id"].as_str())
                    .unwrap_or_default()
                    .to_owned()
            };
            assert!(
                !focused_id.contains("rename"),
                "hidden meeting rename must not steal focus inside Settings: {focused_id}"
            );
        });

        // After leaving Settings back to the meeting, DeleteMeeting works normally.
        crate::ui::kit::dialog_gate::click(vcx, "settings-back-to-app", Role::Button);
        vcx.run_until_parked();
        cx.dispatch_action(handle.into(), crate::menu::DeleteMeeting);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            use gpui::component::WindowExt as _;
            assert!(
                window.has_active_dialog(cx),
                "DeleteMeeting must work once Settings is closed"
            );
            window.close_dialog(cx);
        });
    }

    #[gpui::test]
    fn guarded_deep_link_app_section_navigation_and_in_flight_save(cx: &mut TestAppContext) {
        use broscribe_core::config::Locale;
        use gpui::Role;

        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        crate::test_support::open_meetings(&state, cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });

        // 1. Deep-link show_calendar while instructions are dirty defers target until guard resolves.
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::SummariesAndAi), cx).unwrap());
        let (handle, main, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.update(|window, cx| {
            view.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("Unsaved instructions", window, cx);
            });
        });
        cx.update(|cx| show_calendar(&state, &deps, "google", cx).unwrap());
        vcx.update(|window, cx| {
            assert_eq!(view.read(cx).current_page(), SettingsPage::SummariesAndAi);
            assert_eq!(view.read(cx).calendar_target_for_test(cx), None);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
        });
        crate::ui::kit::dialog_gate::click(vcx, "summary-close-discard", Role::Button);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert_eq!(view.read(cx).current_page(), SettingsPage::Calendars);
            assert_eq!(
                view.read(cx).calendar_target_for_test(cx).as_deref(),
                Some("google")
            );
        });

        // 2. Clicking Privacy -> Open People works cleanly and respects dirty instructions: Cancel keeps original route; Don't save navigates.
        vcx.simulate_resize(windows::px_size((1280., 1800.)));
        vcx.update(|window, cx| {
            main.update(cx, |m, cx| {
                assert!(m.select_settings_page(SettingsPage::Privacy, false, window, cx));
            });
        });
        vcx.run_until_parked();
        crate::ui::kit::dialog_gate::click(vcx, "privacy-open-people", Role::Button);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(!main.read(cx).is_settings_open());
            assert_eq!(
                state.read(cx).route(),
                &crate::state::Route::People { person: None }
            );
            state.update(cx, |s, cx| s.navigate(crate::state::Route::Meetings, cx));
            show(&state, &deps, Some(SettingsPage::Privacy), cx).unwrap();
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            view.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("Keep People blocked", window, cx);
            });
        });
        crate::ui::kit::dialog_gate::click(vcx, "privacy-open-people", Role::Button);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
            assert_eq!(state.read(cx).route(), &crate::state::Route::Meetings);
        });
        crate::ui::kit::dialog_gate::click(vcx, "summary-close-cancel", Role::Button);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(main.read(cx).is_settings_open());
            assert_eq!(state.read(cx).route(), &crate::state::Route::Meetings);
            assert!(!SettingsView::has_pending_page_for_test(cx));
        });
        crate::ui::kit::dialog_gate::click(vcx, "privacy-open-people", Role::Button);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
        });
        crate::ui::kit::dialog_gate::click(vcx, "summary-close-discard", Role::Button);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(!main.read(cx).is_settings_open());
            assert_eq!(
                state.read(cx).route(),
                &crate::state::Route::People { person: None }
            );
        });

        // 3. Competing Back to app while instructions_saving is true does not erase PendingPageSwitch.
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::SummariesAndAi), cx).unwrap());
        vcx.update(|window, cx| {
            view.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("Saving in flight", window, cx);
            });
            main.update(cx, |m, cx| {
                assert!(!m.select_settings_page(SettingsPage::Updates, false, window, cx));
            });
            assert!(SettingsView::has_pending_page_for_test(cx));
            view.update(cx, |s, cx| s.set_instructions_saving_for_test(true, cx));
            assert!(!main.update(cx, |m, cx| m.leave_settings(window, cx)));
            assert!(
                SettingsView::has_pending_page_for_test(cx),
                "blocked leave must preserve PendingPageSwitch while save is in flight"
            );
            view.update(cx, |s, cx| s.set_instructions_saving_for_test(false, cx));
            let _ = Locale::EnUs;
        });
    }

    #[gpui::test]
    fn settings_f6_advances_to_content_and_leave_deactivates_observer(cx: &mut TestAppContext) {
        use gpui::Role;

        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        crate::test_support::open_meetings(&state, cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });

        cx.update(|cx| show(&state, &deps, Some(SettingsPage::General), cx).unwrap());
        let (handle, main, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.update(|_, cx| assert!(view.read(cx).is_active_for_test()));

        // Focus Back to app inside the Settings sidebar, press F6 -> focus moves into content (area 2).
        assert!(crate::ui::kit::tab_to(vcx, "Back to app"));
        cx.dispatch_action(handle.into(), crate::menu::FocusNextArea);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let (pane, _) = view.read(cx).page_focus_for_test();
            assert!(
                pane.is_focused(window) || pane.contains_focused(window, cx),
                "F6 from settings-back-to-app should advance to Settings content"
            );
        });

        // Leaving Settings marks the embedded SettingsView inactive so background activation sleeps.
        crate::ui::kit::dialog_gate::click(vcx, "settings-back-to-app", Role::Button);
        vcx.run_until_parked();
        vcx.update(|_, cx| {
            assert!(!main.read(cx).is_settings_open());
            assert!(!view.read(cx).is_active_for_test());
        });
    }

    fn install_test_app(
        cx: &mut TestAppContext,
    ) -> (tempfile::TempDir, Entity<AppState>, SetupDeps) {
        let dir = tempfile::tempdir().unwrap();
        let (state, deps) = test_state_and_deps(dir.path(), cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui_state::install(&data, cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });
        (dir, state, deps)
    }

    #[gpui::test]
    fn navigate_route_leaves_settings_even_when_underlying_route_matches(cx: &mut TestAppContext) {
        use gpui::Role;

        let (_dir, state, deps) = install_test_app(cx);
        crate::test_support::open_meetings(&state, cx);
        let seed = {
            let library = state.read_with(cx, |state, _| state.library().clone());
            crate::views::person_picker::fixtures::seed(&library)
        };

        cx.update(|cx| show(&state, &deps, Some(SettingsPage::General), cx).unwrap());
        let (handle, main, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.run_until_parked();

        // Underlying route is already Route::Meetings; navigate_route must still leave Settings.
        cx.update(|cx| {
            assert_eq!(state.read(cx).route(), &Route::Meetings);
            assert!(main.read(cx).is_settings_open());
            assert!(navigate_route(Route::Meetings, cx));
        });
        vcx.run_until_parked();
        cx.update(|cx| {
            assert!(!main.read(cx).is_settings_open());
            assert_eq!(state.read(cx).route(), &Route::Meetings);
        });

        // Same behavior for an already-selected meeting route.
        cx.update(|cx| {
            state.update(cx, |s, cx| s.open_meeting(seed.meeting.clone(), cx));
        });
        vcx.run_until_parked();
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::General), cx).unwrap());
        vcx.run_until_parked();
        cx.update(|cx| {
            assert!(main.read(cx).is_settings_open());
            assert!(navigate_route(Route::meeting(seed.meeting.clone()), cx));
        });
        vcx.run_until_parked();
        cx.update(|cx| {
            assert!(!main.read(cx).is_settings_open());
            assert_eq!(
                state.read(cx).route(),
                &Route::meeting(seed.meeting.clone())
            );
        });

        // With dirty instructions, matching route navigation goes through the discard guard.
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::SummariesAndAi), cx).unwrap());
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            view.update(cx, |s, cx| {
                s.set_summary_instructions_for_test("Unsaved route guard", window, cx);
            });
            assert!(navigate_route(Route::meeting(seed.meeting.clone()), cx));
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            use gpui::component::WindowExt as _;
            assert!(window.has_active_dialog(cx));
            assert!(main.read(cx).is_settings_open());
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("summary-instructions-save-title");
        });
        crate::ui::kit::dialog_gate::click(vcx, "summary-close-cancel", Role::Button);
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            use gpui::component::WindowExt as _;
            assert!(!window.has_active_dialog(cx));
            assert!(main.read(cx).is_settings_open());
            assert!(navigate_route(Route::Meetings, cx));
        });
        vcx.run_until_parked();
        crate::ui::kit::dialog_gate::click(vcx, "summary-close-discard", Role::Button);
        vcx.run_until_parked();
        cx.update(|cx| {
            assert!(!main.read(cx).is_settings_open());
            assert_eq!(state.read(cx).route(), &Route::Meetings);
        });
    }

    #[gpui::test]
    fn cold_open_show_your_voice_keeps_focus_in_your_voice_after_settling(cx: &mut TestAppContext) {
        let (_dir, state, deps) = install_test_app(cx);
        cx.update(|cx| {
            assert!(live_host(cx).is_none());
            show_your_voice(&state, &deps, cx).unwrap();
        });
        let (handle, main, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.simulate_resize(windows::px_size((1250., 900.)));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
        });
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let _ = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(main.read(cx).is_settings_open());
            assert_eq!(
                view.read(cx).current_page(),
                SettingsPage::SpeechAndVoices
            );
            assert!(!view.read(cx).has_pending_focus_target());
            let yv = view.read(cx).your_voice_focus_for_test();
            assert!(
                yv.is_focused(window) || yv.contains_focused(window, cx),
                "cold open to Your voice should settle focus inside Your voice instead of clobbering it with first_control"
            );
        });
    }

    #[gpui::test]
    fn sync_route_clean_leave_preserves_forward_history_without_double_sync(
        cx: &mut TestAppContext,
    ) {
        let (_dir, state, deps) = install_test_app(cx);
        crate::test_support::open_meetings(&state, cx);
        let handle = cx.update(|cx| crate::ui::open_main_window(&state, &deps, cx).unwrap());
        let main = cx.update(|cx| live_host(cx).unwrap().1);
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.run_until_parked();

        // Build history: Meetings -> Today -> Review, then Go Back to Today (forward = [Review]).
        cx.update(|cx| state.update(cx, |s, cx| s.navigate(Route::Today, cx)));
        vcx.run_until_parked();
        cx.update(|cx| state.update(cx, |s, cx| s.navigate(Route::Review, cx)));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            main.update(cx, |m, cx| m.navigate_history_for_test(false, window, cx));
        });
        vcx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(state.read(cx).route(), &Route::Today);
            assert_eq!(
                main.read(cx).history_for_test(),
                (vec![Route::Meetings], vec![Route::Review])
            );
            show(&state, &deps, Some(SettingsPage::General), cx).unwrap();
        });
        vcx.run_until_parked();

        // Navigating history back while Settings is open leaves cleanly once and preserves forward.
        vcx.update(|window, cx| {
            assert!(main.read(cx).is_settings_open());
            main.update(cx, |m, cx| m.navigate_history_for_test(false, window, cx));
        });
        vcx.run_until_parked();
        cx.update(|cx| {
            assert!(!main.read(cx).is_settings_open());
            assert_eq!(state.read(cx).route(), &Route::Meetings);
            assert_eq!(
                main.read(cx).history_for_test(),
                (vec![], vec![Route::Review, Route::Today])
            );
        });
    }

    #[gpui::test]
    fn prepare_to_quit_respects_instructions_saving_and_defers_resolution(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicBool, Ordering};

        static QUIT_RESOLVED: AtomicBool = AtomicBool::new(false);
        fn mark_resolved(_: &mut Window, _: &mut App) {
            QUIT_RESOLVED.store(true, Ordering::SeqCst);
        }

        QUIT_RESOLVED.store(false, Ordering::SeqCst);
        let (_dir, state, deps) = install_test_app(cx);
        cx.update(|cx| show(&state, &deps, Some(SettingsPage::SummariesAndAi), cx).unwrap());
        let (handle, _, view) = cx.update(|cx| {
            let (handle, main) = live_host(cx).unwrap();
            let view = main.read(cx).settings_entity().unwrap();
            (handle, main, view)
        });
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        vcx.run_until_parked();

        vcx.update(|_, cx| {
            view.update(cx, |s, cx| s.set_instructions_saving_for_test(true, cx));
            assert!(view.read(cx).needs_quit_guard(cx));
            assert!(!prepare_to_quit(mark_resolved, cx));
            assert!(!QUIT_RESOLVED.load(Ordering::SeqCst));
        });

        // Re-entrant call while instructions_saving is true fails closed and schedules deferral.
        // If the in-flight save clears before the deferred tick runs, on_resolved completes quit.
        let ready = cx.update(|cx| {
            let ready = handle
                .update(cx, |_, _, cx| prepare_to_quit(mark_resolved, cx))
                .unwrap();
            view.update(cx, |s, cx| s.set_instructions_saving_for_test(false, cx));
            ready
        });
        assert!(!ready);
        vcx.run_until_parked();
        assert!(QUIT_RESOLVED.load(Ordering::SeqCst));
    }
}
