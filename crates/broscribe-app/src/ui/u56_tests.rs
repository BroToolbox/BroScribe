//! U56 mounted checks in the main window: focus targets when views open and
//! close (ACC-07), Activity’s Escape (ACC-24) and layouts at 200 %
//! text (ACC-31).

use broscribe_core::config::ReadingSize;
use gpui::{Focusable as _, TestAppContext, VisualTestContext, px, size};

use super::tests::{shell_state, split_meeting, split_shell};
use super::*;

/// The main window inside gpui-component's `Root`, as the app opens it, so
/// Tab, popovers, dialogs and the theme's rem size behave as they ship.
pub(crate) fn root_shell<'a>(
    state: &Entity<AppState>,
    cx: &'a mut TestAppContext,
) -> (Entity<MainWindow>, &'a mut VisualTestContext) {
    use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};
    let state = state.clone();
    cx.update(|cx| {
        theme::init(cx);
        cx.bind_keys(crate::menu::key_bindings(cx));
    });
    let main = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (_, vcx) = cx.add_window_view({
        let main = main.clone();
        move |window, cx| {
            let view = cx.new(|cx| {
                MainWindow::new(
                    state,
                    SetupDeps {
                        mic: Arc::new(FakeMicCapture::new(16_000)),
                        system: Arc::new(FakeSystemInfo::default()),
                    },
                    window,
                    cx,
                )
            });
            *main.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        }
    });
    let main = main.borrow_mut().take().expect("the main window was built");
    vcx.update(|window, _| window.activate_window());
    vcx.run_until_parked();
    (main, vcx)
}

#[gpui::test]
fn settings_covers_a_mounted_meeting_and_review_returns_to_notes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = shell_state(cx, dir.path());
    let id = split_meeting(&state, "Synthetic notes", cx);
    state.update(cx, |state, cx| {
        state.navigate(Route::meeting(id.clone()), cx)
    });
    let (main, visual) = root_shell(&state, cx);
    let view = main.read_with(visual, |main, _| main.meeting_view().unwrap().clone());
    view.update(visual, |view, cx| {
        view.set_tab(crate::views::meeting::MeetingTab::Transcript, cx)
    });
    main.update_in(visual, |main, window, cx| {
        assert!(state.read(cx).meeting_in_view(&id, cx));
        main.open_settings_with_follow_up(
            Some(SettingsPage::General),
            true,
            crate::views::settings::SettingsPageFollowUp::None,
            window,
            cx,
        );
        assert!(!state.read(cx).meeting_in_view(&id, cx));
        main.leave_settings_then(PendingLeaveAction::ReviewNotes(id.clone()), window, cx);
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        window.draw(cx).clear(cx);
        assert!(state.read(cx).meeting_in_view(&id, cx));
        assert_eq!(
            view.read(cx).tab(),
            crate::views::meeting::MeetingTab::Notes
        );
        assert_eq!(crate::views::meeting::pending_notes(cx), None);
    });
    visual.simulate_input("Synthetic draft");
    visual.run_until_parked();
    visual.update(|_, cx| assert_eq!(crate::views::meeting::pending_notes(cx), Some(id.clone())));
}

fn job(state: &Entity<AppState>, vcx: &mut VisualTestContext, id: &str) {
    let feed = state.read_with(vcx, |state, _| state.activity().clone());
    feed.update(vcx, |feed, cx| {
        feed.authorize_daemon_for_tests(
            crate::jobs::activity::DaemonActivitySnapshot::default(),
            cx,
        );
    });
    state.update(vcx, |state, cx| {
        state.daemon_progress(
            &broscribe_ipc::JobProgress {
                job_id: id.into(),
                kind: "record-final".into(),
                meeting_id: None,
                phase: "started".into(),
                fraction: None,
                failure_attempt: None,
                message: None,
                retention_stop: None,
            },
            cx,
        )
    });
    vcx.run_until_parked();
}

/// ACC-24: Activity opens from the sidebar keyboard navigation, F6 cycles
/// between sidebar and Activity page, and narrow sidebar overlays close on
/// Escape back to the sidebar toggle.
#[gpui::test]
fn activity_sidebar_navigation_and_overlay_escape(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = shell_state(cx, dir.path());
    let (main, vcx) = root_shell(&state, cx);
    vcx.simulate_resize(size(px(1200.), px(760.)));
    // Start in the sidebar, move to Activity with End, and verify Activity loads.
    vcx.update(|window, cx| main.read(cx).sidebar_rows[0].clone().focus(window, cx));
    job(&state, vcx, "synthetic-a");
    job(&state, vcx, "synthetic-b");
    vcx.simulate_keystrokes("end");
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert_eq!(state.read(cx).route(), &Route::Activity);
        assert!(main.read(cx).sidebar_rows[SidebarPlace::Activity as usize].is_focused(window));
        let tree = super::a11y_tree::draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("activity-jobs")),
            ("List", "Background jobs")
        );
    });
    // F6 reaches the Activity page content, Shift-F6 returns to the sidebar Activity row.
    vcx.simulate_keystrokes("f6");
    vcx.run_until_parked();
    assert!(vcx.update(|window, cx| main.read(cx).content_focus.contains_focused(window, cx)));
    vcx.simulate_keystrokes("shift-f6");
    vcx.run_until_parked();
    assert!(vcx.update(|window, cx| {
        main.read(cx).sidebar_rows[SidebarPlace::Activity as usize].is_focused(window)
    }));
    // Below 65.0 rem, ToggleSidebar opens an overlay that closes on Escape back to the toggle.
    vcx.simulate_resize(size(px(960.), px(760.)));
    vcx.run_until_parked();
    vcx.dispatch_action(crate::menu::ToggleSidebar);
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("sidebar-overlay").is_some());
    vcx.simulate_keystrokes("escape");
    vcx.run_until_parked();
    assert!(vcx.debug_bounds("sidebar-overlay").is_none());
    assert!(vcx.update(|window, cx| main.read(cx).sidebar_toggle_focus.is_focused(window)));
}

/// ACC-07: each view takes focus on its main target when it opens: the
/// Library list (with the meeting you came from selected), the opened
/// meeting's transcript, the People list and the Review queue. Coming back
/// from a meeting to the Library lands on the list, not the sidebar.
#[gpui::test]
fn navigation_focuses_each_views_main_target(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = shell_state(cx, dir.path());
    let newer = split_meeting(&state, "Synthetic newer meeting", cx);
    let library = state.read_with(cx, |state, _| state.library().clone());
    broscribe_core::ops::with_index(&library, |tx, index| {
        let mut meeting = tx.library().load_meeting(&newer)?;
        meeting.segments.push(broscribe_core::schema::Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id: 0,
            track: "mixed".into(),
            speaker: None,
            start: 0.,
            end: 1.,
            text: "Invented line for the focus check.".into(),
            words: Vec::new(),
        });
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    let (main, vcx) = split_shell(&state, cx);
    vcx.update(|window, cx| main.update(cx, |main, cx| main.focus_on_open(window, cx)));
    // One pane at a time, so opening a meeting replaces the list.
    vcx.simulate_resize(size(px(700.), px(760.)));
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        assert!(main.read(cx).library.focus_handle(cx).is_focused(window));
    });
    vcx.simulate_keystrokes("down enter");
    vcx.run_until_parked();
    vcx.update(|window, cx| window.draw(cx).clear(cx));
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let shell = main.read(cx);
        let meeting = shell.meeting_view().expect("the meeting opened").clone();
        assert!(
            meeting.read(cx).detail_focus().is_focused(window),
            "the opened meeting's transcript has focus"
        );
    });

    vcx.dispatch_action(crate::menu::NavigateBack);
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let shell = main.read(cx);
        assert!(shell.library.focus_handle(cx).is_focused(window));
        assert_eq!(shell.library.read(cx).selected_meeting(), Some(&newer));
    });

    state.update(vcx, |state, cx| state.navigate(Route::people(), cx));
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let people = main.read(cx).people.clone().expect("People opened");
        assert!(
            people.focus_handle(cx).is_focused(window),
            "the People list"
        );
    });

    state.update(vcx, |state, cx| state.navigate(Route::Review, cx));
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let review = main.read(cx).review_view().expect("Review opened").clone();
        assert!(review.focus_handle(cx).contains_focused(window, cx));
    });

    state.update(vcx, |state, cx| state.navigate(Route::Meetings, cx));
    vcx.run_until_parked();
    vcx.update(|window, cx| {
        let shell = main.read(cx);
        assert!(shell.library.focus_handle(cx).is_focused(window));
        assert_eq!(shell.library.read(cx).selected_meeting(), Some(&newer));
    });
}

/// ACC-31: at 200 % the window's rem doubles and named controls fit between
/// the window edges at its default and minimum sizes.
#[gpui::test]
fn the_main_window_fits_at_200_percent_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = shell_state(cx, dir.path());
    split_meeting(
        &state,
        "Synthetic meeting with a rather long title to wrap",
        cx,
    );
    let (_, vcx) = root_shell(&state, cx);
    let standard = vcx.update(|window, _| window.rem_size());
    let data_dir = state.read_with(vcx, |s, _| s.paths().data_dir.clone());
    std::fs::create_dir_all(&data_dir).unwrap();
    let (saved, ()) = broscribe_core::config::Config::update(&data_dir, |config| {
        config.appearance.reading_size = ReadingSize::Largest;
        Ok(())
    })
    .unwrap();
    state.update(vcx, |s, cx| s.set_config(saved, cx));
    vcx.run_until_parked();
    for (width, height) in [(1120., 720.), (1000., 600.), (600., 420.)] {
        vcx.simulate_resize(size(px(width), px(height)));
        vcx.run_until_parked();
        vcx.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(vcx.update(|window, _| window.rem_size()), standard * 2.);
        // Nothing named runs off the window's right edge.
        vcx.update(|window, _| {
            for node in gpui::base::test_support::snapshots(window) {
                let named = node.label().is_some_and(|label| !label.is_empty());
                let bounds = node.bounds();
                if named && bounds.size.width > px(0.) {
                    assert!(
                        bounds.left() >= px(-0.5) && bounds.right() <= px(width) + px(0.5),
                        "{:?} {bounds:?} runs past {width} px at 200 %",
                        node.label(),
                    );
                }
            }
        });
    }
}

/// Tab from the toolbar reaches the sidebar's one stop and the Library
/// list's one stop in the split view (design §4 Main window navigation).
#[gpui::test]
fn tab_reaches_the_sidebar_and_library_list_stops_in_the_split(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let state = shell_state(cx, dir.path());
    split_meeting(&state, "Synthetic tab meeting", cx);
    let (main, vcx) = root_shell(&state, cx);
    // The toolbar draws its Main menu button where there is no menu bar.
    vcx.update(|_, cx| {
        main.update(cx, |main, cx| {
            main.host = broscribe_platform::HostPlatform::Windows;
            cx.notify();
        })
    });
    vcx.simulate_resize(size(px(1400.), px(900.)));
    vcx.update(|window, cx| main.update(cx, |main, cx| main.focus_on_open(window, cx)));
    vcx.run_until_parked();
    let mut sidebar = false;
    let mut list = false;
    // A div that tracks a view's own handle takes its stop from the handle,
    // not from `tab_index`, so the lists set it there. Toolbar buttons stay
    // stops beside them.
    let mut toggle = false;
    let mut menu = false;
    for _ in 0..30 {
        vcx.simulate_keystrokes("tab");
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let shell = main.read(cx);
            sidebar |= shell.sidebar_rows.iter().any(|row| row.is_focused(window));
            list |= shell.library.focus_handle(cx).is_focused(window);
            toggle |= shell.sidebar_toggle_focus.is_focused(window);
            menu |= shell.main_menu_focus.is_focused(window);
        });
    }
    assert!(
        sidebar && list && toggle && menu,
        "Tab reached sidebar: {sidebar}, list: {list}, sidebar toggle: {toggle}, main menu: {menu}"
    );
}
