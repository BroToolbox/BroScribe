//! Settings host inside [`MainWindow`].

use gpui::component::Root;
use gpui::{AnyWindowHandle, App, Entity, Global, WeakEntity, Window, WindowHandle};

use crate::state::{AppState, SettingsPage, SummarySettingsSection};
use crate::ui::MainWindow;
use crate::views::settings::{SettingsExit, SettingsView};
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

fn host_settings_entity(cx: &App) -> Option<Entity<SettingsView>> {
    let (_, main) = live_host(cx)?;
    main.read(cx).settings_entity()
}

pub(crate) fn finish_leave_settings(window: &mut Window, cx: &mut App) {
    let Some((_, main)) = live_host(cx) else {
        return;
    };
    main.update(cx, |main, cx| main.complete_leave_settings(window, cx));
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
    AnyWindowHandle::from(handle)
        .update(cx, |_, window, cx| {
            let ready = view.update(cx, |settings, cx| {
                settings.prepare_to_quit(window, cx, on_resolved)
            });
            if !ready {
                main.update(cx, |main, cx| {
                    main.open_settings(None, false, window, cx);
                });
                cx.activate(true);
                window.activate_window();
            }
            ready
        })
        .unwrap_or(true)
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

pub fn show_calendar(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    provider: &str,
    cx: &mut App,
) -> gpui::Result<()> {
    show(state, deps, Some(SettingsPage::Calendars), cx)?;
    if let Some(view) = host_settings_entity(cx) {
        view.update(cx, |view, cx| view.set_calendar_target(provider, cx));
    }
    Ok(())
}

pub fn show_summary_section(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    section: SummarySettingsSection,
    cx: &mut App,
) -> gpui::Result<()> {
    show(
        state,
        deps,
        Some(SettingsView::page_for_summary_section(section)),
        cx,
    )?;
    if let Some((handle, main)) = live_host(cx)
        && let Some(view) = main.read(cx).settings_entity()
    {
        handle.update(cx, |_, window, cx| {
            view.update(cx, |view, cx| {
                view.focus_summary_section(section, window, cx)
            });
        })?;
    }
    Ok(())
}

pub fn show_word_list(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<()> {
    show(state, deps, Some(SettingsPage::SpeechAndVoices), cx)?;
    if let Some((handle, main)) = live_host(cx)
        && let Some(view) = main.read(cx).settings_entity()
    {
        handle.update(cx, |_, window, cx| {
            view.update(cx, |view, cx| view.focus_word_list(window, cx));
        })?;
    }
    Ok(())
}

pub(crate) fn show_your_voice(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<()> {
    show(state, deps, Some(SettingsPage::SpeechAndVoices), cx)?;
    if let Some((handle, main)) = live_host(cx)
        && let Some(view) = main.read(cx).settings_entity()
    {
        handle.update(cx, |_, window, cx| {
            view.update(cx, |view, cx| view.focus_your_voice(window, cx));
        })?;
    }
    Ok(())
}

pub fn show_updates(state: &Entity<AppState>, deps: &SetupDeps, cx: &mut App) -> gpui::Result<()> {
    let recording = state
        .read(cx)
        .daemon()
        .is_some_and(|daemon| daemon.read(cx).panel.recording.is_some());
    let check = !recording
        && crate::views::update::UpdateNotices::current(cx)
            .is_none_or(|notices| notices.menu_state(false) == crate::menu::UpdateMenu::Check);
    show(state, deps, Some(SettingsPage::Updates), cx)?;
    if check && let Some(view) = host_settings_entity(cx) {
        view.update(cx, |view, cx| view.check_for_updates_from_menu(cx));
    }
    Ok(())
}

pub fn show(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    page: Option<SettingsPage>,
    cx: &mut App,
) -> gpui::Result<()> {
    windows::activate_for_regular_window(cx);
    if let Some((handle, main)) = live_host(cx)
        && handle
            .update(cx, |_, window, cx| {
                main.update(cx, |main, cx| main.open_settings(page, true, window, cx));
                window.activate_window();
            })
            .is_ok()
    {
        return Ok(());
    }
    let handle = match crate::ui::open_main_window(state, deps, cx) {
        Ok(handle) => handle,
        Err(error) => {
            windows::settle_presence(cx);
            return Err(error);
        }
    };
    handle.update(cx, |root, window, cx| {
        if let Ok(main) = root.view().clone().downcast::<MainWindow>() {
            main.update(cx, |main, cx| main.open_settings(page, true, window, cx));
        }
        window.activate_window();
    })?;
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
                let (pane, _, _) = view.read(cx).page_focus_for_test();
                let list = main.read(cx).settings_list_focus();
                assert!(!pane.is_focused(window), "moved past the anchor");
                assert!(pane.contains_focused(window, cx), "inside the page");
                assert!(!list.is_focused(window));
            });
        };
        let vcx = &mut VisualTestContext::from_window(handle.into(), cx);
        settle(vcx);
        in_pane(vcx);
        // The loaded config supplies the switch while its CLI read is pending.
        assert_eq!(focused_id(vcx), "Name(\"settings-login\")");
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
            assert!(switch.right() <= note.left(), "{switch:?}, {note:?}");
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
            let (_, _, page) = view.read(cx).page_focus_for_test();
            assert_eq!(page, Some(SettingsPage::About));
            assert!(main.read(cx).settings_list_focus().is_focused(window));
        });
        vcx.simulate_keystrokes("enter");
        settle(vcx);
        in_pane(vcx);
        assert_eq!(focused_id(vcx), "Name(\"settings-doctor\")");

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
            let (_, _, page) = view.read(cx).page_focus_for_test();
            assert_ne!(page, Some(SettingsPage::Storage));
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
            tree.find("settings-dictation-placeholder");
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
}
