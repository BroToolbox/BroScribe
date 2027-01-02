use super::*;
use crate::ui::kit::{dialog_gate, focus_harness};
use broscribe_platform::{
    fakes::FakeLocalTextReader,
    visual_context::{
        DesktopSubscription, DocumentArea, DocumentInspection, InspectDocument, Method,
        Observation, Region, Request, Target, WindowCandidate,
    },
};
use gpui::{TestAppContext, VisualTestContext, WindowVisibility};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

fn target() -> Target {
    Target {
        app_id: "Example.Slides".into(),
        pid: if std::process::id() == 73 { 74 } else { 73 },
        window_id: 17,
        editor: None,
        incarnation: 2,
        width: 800,
        height: 600,
        region: Some(Region {
            x: 20,
            y: 30,
            width: 400,
            height: 300,
        }),
    }
}

fn capture(
    view: &Entity<VisualSession>,
    purpose: Purpose,
    visual: &mut VisualTestContext,
) -> CaptureOwner {
    let interval = match purpose {
        Purpose::Meeting => CaptureInterval::Meeting(std::num::NonZeroU64::MIN),
        Purpose::Dictation => {
            CaptureInterval::Dictation(broscribe_core::dictation::DictationId::generate())
        }
    };
    let elapsed = (purpose == Purpose::Meeting).then_some(Duration::from_secs(12));
    view.update(visual, |_, cx| CaptureOwner::new(interval, elapsed, cx))
}

static ENABLED: VisualContextRequests = VisualContextRequests {
    dictation: true,
    meetings: true,
    excluded_apps: std::collections::BTreeSet::new(),
};

fn binding(owner: &CaptureOwner, lifetime: &Arc<()>) -> policy::Binding {
    policy::Binding {
        token: Arc::downgrade(lifetime),
        expire: Arc::new(|| {}),
        end: owner.end.downgrade(),
        lease: Rc::new(Subscription::new(|| {})),
        probes: Default::default(),
    }
}

fn picker(owner: &CaptureOwner, policy: &CaptureOwner) -> VisualPicker {
    VisualPicker::new(
        owner.handle(),
        binding(policy, &policy.lifetime),
        Some(candidate("Example.Slides", target().pid, 17)),
        ENABLED.clone(),
        || true,
    )
}

#[derive(Default)]
struct Watch {
    lifetime: Arc<()>,
    changed: Arc<AtomicBool>,
}

impl DesktopSubscription for Watch {}

struct Windows {
    inspect: std::sync::Mutex<Option<(InspectDocument, Scenario, Watch)>>,
    rows: std::sync::Mutex<Vec<WindowCandidate>>,
    cover_left_edge: Arc<AtomicBool>,
}

impl VisualPicker {
    fn filter_windows(self, rows: Vec<WindowCandidate>) -> WindowList {
        self.test_windows(Arc::new(Windows {
            rows: rows.into(),
            inspect: Default::default(),
            cover_left_edge: Default::default(),
        }))
    }
}

struct SlidePanel;

impl broscribe_platform::DocumentPanelProbe for SlidePanel {
    fn present(&self) -> bool {
        true
    }

    fn set_slide_keyboard(&self, _: bool) -> bool {
        true
    }

    fn has_indicator(&self, status: &str, revoke: &str) -> bool {
        status == "On-screen text access is on" && revoke == "Revoke access"
    }
}

impl broscribe_platform::WindowInspector for Windows {
    fn bind_document_panel(
        &mut self,
        _: &dyn broscribe_platform::overlay::HasWindowHandle,
        pid: u32,
    ) -> Option<Box<dyn broscribe_platform::DocumentPanelProbe>> {
        (pid == target().pid).then(|| Box::new(SlidePanel) as _)
    }

    fn windows(&self) -> broscribe_platform::Result<Vec<broscribe_platform::WindowInfo>> {
        panic!("a document picker must not ask for titles")
    }

    fn document_windows(&self) -> broscribe_platform::Result<Vec<WindowCandidate>> {
        Ok(self.rows.lock().unwrap().clone())
    }

    fn document_inspector(
        &self,
        purpose: Purpose,
        row: &WindowCandidate,
        interrupt: Arc<dyn Fn() + Send + Sync>,
        current: &dyn Fn() -> bool,
    ) -> Option<DocumentInspection> {
        assert!(purpose == Purpose::Meeting);
        assert!(current() && row.window_id == 18);
        let (inspect, scenario, watch) = self.inspect.lock().unwrap().take()?;
        let changed = watch.changed.clone();
        Some(DocumentInspection {
            inspect,
            watch_document: Box::new(move |current| current() && !changed.load(Ordering::SeqCst)),
            attach: Box::new(move || {
                match scenario {
                    Scenario::FocusUnavailable => return None,
                    Scenario::FocusOnAttach => interrupt(),
                    _ => {}
                }
                Some(Box::new(watch))
            }),
        })
    }

    fn document_area_clear(&self, window: &WindowCandidate, area: DocumentArea) -> bool {
        if !self.rows.lock().unwrap().contains(window) {
            return false;
        }
        let frame = broscribe_platform::AxRect {
            width: 800.,
            height: 600.,
            ..Default::default()
        };
        let projected = area.project(frame, 1).unwrap();
        !self.cover_left_edge.load(Ordering::SeqCst)
            || projected.disjoint(broscribe_platform::AxRect { width: 2., ..frame })
    }
}

fn candidate(app: &str, pid: u32, window_id: u64) -> WindowCandidate {
    WindowCandidate {
        app_id: app.into(),
        pid,
        window_id,
    }
}

fn selection(owner: &CaptureOwner, policy: &CaptureOwner) -> VisualSelection {
    select_region(picker(owner, policy))
}

fn select_region(picker: VisualPicker) -> VisualSelection {
    let mut window = target();
    let area = Area::Region(window.region.take().unwrap());
    picker
        .filter_windows(vec![candidate(
            &window.app_id,
            window.pid,
            window.window_id,
        )])
        .select(0, window, area, true)
        .unwrap()
}

fn live(scope: &Scope) -> Live<'_> {
    Live {
        current: Some(scope),
        indicator: Some(scope),
        requests: &ENABLED,
        accessibility_permission: true,
        local_ocr_permission: true,
        excluded: false,
        paused: false,
    }
}

fn controls(cx: &mut TestAppContext) -> (Entity<VisualSession>, &mut VisualTestContext) {
    controls_with_text(cx, "Example text", Method::Accessibility)
}

fn controls_with_text<'a>(
    cx: &'a mut TestAppContext,
    text: &'static str,
    via: Method,
) -> (Entity<VisualSession>, &'a mut VisualTestContext) {
    let reader = ContextReader::new(FakeLocalTextReader {
        inspect: |request: &Request, _: Method| {
            Some(Observation {
                target: request.scope().target.clone(),
                range_changed: false,
                unobscured: true,
                permitted: true,
                isolated: true,
                protected: false,
            })
        },
        read: move |_: &Request, method: Method| Some(if method == via { text } else { "" }.into()),
    })
    .unwrap();
    focus_harness::root_window(cx, 520., 420., |window, cx| {
        cx.new(|cx| VisualSession::new(reader, window, cx))
    })
}

fn offer(
    view: &Entity<VisualSession>,
    selection: &VisualSelection,
    visual: &mut VisualTestContext,
) -> FocusHandle {
    let handle = visual.update(|window, cx| {
        view.update(cx, |this, cx| {
            assert!(this.offer(
                selection,
                Live {
                    indicator: None,
                    ..live(selection.scope())
                },
                window,
                cx
            ));
            this.panel.as_ref().unwrap().safe.clone()
        })
    });
    dialog_gate::draw(visual);
    handle
}

fn assert_inactive(view: &Entity<VisualSession>, live: Live<'_>, visual: &mut VisualTestContext) {
    visual.update(|window, cx| {
        view.update(cx, |this, cx| {
            assert!(matches!(this.poll(live, window, cx), Preview::Inactive));
            assert!(!this.started);
        })
    });
}

fn expect_text(view: &Entity<VisualSession>, scope: &Scope, visual: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !visual.update(|window, cx| {
        view.update(cx, |this, cx| match this.poll(live(scope), window, cx) {
            Preview::Pending => false,
            Preview::Slide(Method::Accessibility, slide) => {
                assert_eq!(slide.cues.title.as_deref(), Some("Example text"));
                assert!(slide.first_seen >= Duration::from_secs(12));
                true
            }
            _ => panic!("missing local preview"),
        })
    }) {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[gpui::test]
fn window_choice_is_an_exact_unexpired_row_and_never_widens_a_crop(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Meeting, visual);
    let policy = capture(&view, Purpose::Meeting, visual);
    let listed = |visual: &mut VisualTestContext, shared| {
        let mut picker = picker(&owner, &policy);
        picker.shared_window = shared;
        picker
            .requests
            .excluded_apps
            .insert("example.private".to_owned().try_into().unwrap());
        let pid = target().pid;
        let inspector = Windows {
            inspect: Default::default(),
            cover_left_edge: Default::default(),
            rows: vec![
                candidate("Example.Slides", pid, 18),
                candidate("Example.Slides", pid, 17),
                candidate("Example.Private", 37, 19),
                candidate("Example.Slides", pid, 20),
                candidate("Example.Private", 37, 20),
                candidate("Example.Other", std::process::id(), 21),
                candidate("bad/id", 81, 22),
                candidate("Example.Other", 0, 23),
            ]
            .into(),
        };
        let task = visual.update(|_, cx| picker.windows(Box::new(inspector), cx));
        let clock = visual.update(|_, cx| cx.background_executor().clone());
        while clock.tick() {}
        futures::executor::block_on(task).unwrap()
    };
    let pid = target().pid;
    for rejected in [
        None,
        Some(candidate("Example.Slides", pid + 1, 17)),
        Some(candidate("Example.Other", pid, 17)),
        Some(candidate("Example.Private", 37, 19)),
        Some(candidate("Example.Slides", pid, 20)),
        Some(candidate("Example.Other", std::process::id(), 21)),
        Some(candidate("bad/id", 81, 22)),
        Some(candidate("Example.Other", 0, 23)),
    ] {
        assert!(listed(visual, rejected).entries().is_empty());
    }
    let list =
        |visual: &mut VisualTestContext| listed(visual, Some(candidate("Example.Slides", pid, 17)));
    let choices = list(visual);
    let mut window = target();
    let region = window.region.take().unwrap();
    assert_eq!(
        choices
            .entries()
            .iter()
            .map(|w| w.window_id)
            .collect::<Vec<_>>(),
        [17]
    );
    assert!(
        choices
            .select(
                0,
                Target {
                    window_id: 18,
                    ..window.clone()
                },
                Area::WholeWindow,
                false
            )
            .is_none()
    );
    assert!(
        list(visual)
            .select(
                0,
                window.clone(),
                Area::Region(Region {
                    x: u32::MAX,
                    ..region
                }),
                false
            )
            .is_none()
    );
    assert!(
        list(visual)
            .select(0, target(), Area::WholeWindow, false)
            .is_none()
    );
    let chosen = list(visual)
        .select(0, window.clone(), Area::Region(region), false)
        .unwrap();
    assert!(chosen.scope().target == target() && !chosen.scope().allow_local_ocr);
    let stale = list(visual);
    drop(policy);
    assert!(stale.entries().is_empty());
    assert!(stale.select(0, window, Area::WholeWindow, false).is_none());
}

#[gpui::test]
fn keyboard_consent_pause_and_revoke_show_the_exact_selection(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Meeting, visual);
    let handle = selection(&owner, &owner);
    let scope = handle.scope();
    let cancel = offer(&view, &handle, visual);
    assert_inactive(&view, live(scope), visual);
    visual.update(|window, cx| {
        assert!(cancel.is_focused(window));
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        let labels: Vec<_> = tree.nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(labels.contains(
            &"Example.Slides · Window 17 · Area 400 by 300 px at (20, 30) from the top left"
        ));
        assert!(labels.contains(&i18n::t(Key::VisualMeeting, cx)));
        assert!(labels.contains(&i18n::t(Key::VisualOcr, cx)));
        assert!(labels.iter().all(|s| !s.contains(scope.profile.as_str())));
    });
    assert!(kit::tab_to(visual, "Allow access"));
    focus_harness::press(visual, "enter");
    dialog_gate::draw(visual);
    assert!(!view.read_with(visual, |v, _| v.started));
    expect_text(&view, scope, visual);
    assert!(kit::tab_to(visual, "Pause access"));
    focus_harness::press(visual, "enter");
    dialog_gate::draw(visual);
    assert_inactive(&view, live(scope), visual);
    // The second press of a double click on Review may land on the newly
    // rendered Allow button, with a perfectly current callback.
    let position = dialog_gate::center(visual, "visual-change", Role::Button);
    dialog_gate::click(visual, "visual-change", Role::Button);
    let modifiers = gpui::Modifiers::none();
    use gpui::MouseButton::{Left, Right};
    // macOS may report a Control-modified release as a single right click.
    for (down, button, click_count) in [(2, Left, 2), (1, Right, 1), (2, Left, 1), (1, Left, 2)] {
        visual.simulate_event(gpui::MouseDownEvent {
            button: Left,
            position,
            modifiers,
            click_count: down,
            first_mouse: false,
        });
        visual.simulate_event(gpui::MouseUpEvent {
            button,
            position,
            modifiers,
            click_count,
        });
        dialog_gate::draw(visual);
        assert_inactive(&view, live(scope), visual);
    }
    dialog_gate::click(visual, "visual-change", Role::Button);
    expect_text(&view, scope, visual);
    dialog_gate::click(visual, "visual-stop", Role::Button);
    assert_inactive(&view, live(scope), visual);
}

struct TestHost {
    scope: Scope,
    focused: Cell<bool>,
}

impl PreviewHost for TestHost {
    fn live(&self, _: &Window, _: &App) -> Option<Live<'_>> {
        self.focused.get().then(|| live(&self.scope))
    }
}

#[gpui::test]
fn presentation_tracks_one_share_from_opening_through_consent(cx: &mut TestAppContext) {
    use crate::daemon::{DaemonClient, recording_state};
    use crate::test_support::{FakeTransport, activity_state};
    use broscribe_ipc::protocol::{Call, Event};
    use broscribe_platform::fakes::{FakeDesktopInterruptions, FakeLibraryWatcher};

    cx.executor().allow_parking();
    let (dir, state) = activity_state(cx);
    let transport = FakeTransport::with_handler(|call| {
        Ok(if matches!(call, Call::CaptureInterval) {
            serde_json::json!(CaptureInterval::Meeting(std::num::NonZeroU64::MIN))
        } else {
            serde_json::Value::Null
        })
    });
    let daemon = cx.update(|cx| DaemonClient::detached(transport, cx));
    let Event::State(mut snapshot) = recording_state("a") else {
        unreachable!()
    };
    snapshot.library = dir.path().join("lib").to_string_lossy().into_owned();
    let watcher = FakeLibraryWatcher::default();
    let desktop = FakeDesktopInterruptions::default();
    state.update(cx, |s, cx| {
        let mut config = broscribe_core::config::Config::default();
        config.visual_context = ENABLED.clone();
        config.save(&dir.path().join("data")).unwrap();
        s.set_config(config, cx);
        s.attach_daemon(daemon.clone(), cx);
        s.attach_watcher(&watcher, cx).unwrap();
        s.visual_policy.set_desktop(Some(Box::new(desktop.clone())));
    });
    daemon.update(cx, |d, cx| d.received(Event::State(snapshot), cx));
    let (view, visual) = controls(cx);
    visual.update(|window, _| window.activate_a11y_for_tests());
    let shared = candidate("Example.Slides", target().pid, 18);
    let covered = Arc::new(AtomicBool::new(false));
    let changed = Arc::new(AtomicBool::new(false));
    let open = |share: &mut PresentationShare, visual: &mut VisualTestContext| {
        let windows = Windows {
            rows: vec![
                candidate("Example.Slides", target().pid, 17),
                shared.clone(),
            ]
            .into(),
            inspect: Some((
                Box::new(|row: &WindowCandidate, _: &dyn Fn() -> bool| {
                    Some(Target {
                        window_id: row.window_id,
                        region: None,
                        ..target()
                    })
                }) as InspectDocument,
                Scenario::Stable,
                Watch {
                    changed: changed.clone(),
                    ..Default::default()
                },
            ))
            .into(),
            cover_left_edge: covered.clone(),
        };
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.revoke(window, cx);
                let choice = presentation::Choice::pin(
                    &state,
                    share,
                    Box::new(windows),
                    Box::new(broscribe_platform::fakes::FakeAppUiReader::default()),
                    cx,
                )
                .unwrap();
                choice.mount(this, window, cx);
            });
        });
        visual.run_until_parked();
        dialog_gate::draw(visual);
    };
    let labels = |visual: &mut VisualTestContext| {
        visual.update(|window, _| window.debug_a11y_tree_json().unwrap())
    };

    // Sharing ends before the desktop subscription is ready. An identical
    // new window share cannot supply the old click with authority.
    let mut ready = desktop.defer_next();
    let mut first = PresentationShare::new(shared.clone());
    open(&mut first, visual);
    drop(first);
    let mut next = PresentationShare::new(shared.clone());
    let _ = ready.try_recv().unwrap().unwrap().send(());
    visual.run_until_parked();
    assert!(desktop.callback().is_none());
    assert!(!labels(visual).contains("Example.Slides"));

    let review = |share: &mut PresentationShare, visual: &mut VisualTestContext| {
        open(share, visual);
        assert!(!labels(visual).contains("Window 17"));
        assert!(kit::tab_to(visual, "Window 18 · Example.Slides"));
        focus_harness::press(visual, "enter");
        dialog_gate::draw(visual);
        let ocr = visual.update(|_, cx| i18n::t(Key::VisualUseOcr, cx));
        assert!(!labels(visual).contains(ocr));
        assert!(kit::tab_to(visual, "Custom area"));
        visual.simulate_keystrokes("right");
        assert!(kit::tab_to(visual, "Review request"));
        focus_harness::press(visual, "enter");
        dialog_gate::draw(visual);
        view.read_with(visual, |v, _| {
            assert!(!v.started);
            v.panel.as_ref().unwrap().scope.session.clone()
        })
    };
    let expect_slide = |visual: &mut VisualTestContext| {
        let deadline = Instant::now() + Duration::from_secs(4);
        while !labels(visual).contains("Example text") {
            assert!(Instant::now() < deadline);
            visual.run_until_parked();
            std::thread::yield_now();
        }
    };
    let assert_dismissed = |visual: &mut VisualTestContext| {
        assert!(!labels(visual).contains("Example text"));
        assert!(view.read_with(visual, |v, _| v.panel.is_none() && !v.started));
        assert!(daemon.read_with(visual, |d, _| d.visual_capture().unwrap().active()));
    };

    let session = review(&mut next, visual);
    dialog_gate::click(visual, "visual-change", Role::Button);
    expect_slide(visual);
    std::thread::spawn(move || {
        drop(next);
        assert!(!session.active(), "invalidate before the next GPUI turn");
    })
    .join()
    .unwrap();
    visual.run_until_parked();
    assert_dismissed(visual);

    let clock = visual.update(|_, cx| cx.background_executor().clone());
    let mut share = PresentationShare::new(shared.clone());
    // Choosing the option does not release the keyboard during consent.
    review(&mut share, visual);
    dialog_gate::click(visual, "visual-slide-keyboard", Role::CheckBox);
    visual.deactivate_window();
    assert_dismissed(visual);
    visual.update(|window, _| window.activate_window());
    visual.run_until_parked();

    // A native request alone is insufficient if GPUI still sees the
    // popup holding the keyboard.
    review(&mut share, visual);
    dialog_gate::click(visual, "visual-slide-keyboard", Role::CheckBox);
    dialog_gate::click(visual, "visual-change", Role::Button);
    clock.advance_clock(Duration::from_millis(250));
    visual.run_until_parked();
    assert_dismissed(visual);

    let session = review(&mut share, visual);
    dialog_gate::click(visual, "visual-slide-keyboard", Role::CheckBox);
    dialog_gate::click(visual, "visual-change", Role::Button);
    visual.deactivate_window();
    visual.simulate_visibility_change(WindowVisibility::Hidden);
    assert!(!view.read_with(visual, |v, _| v.started));
    visual.simulate_visibility_change(WindowVisibility::Visible);
    clock.advance_clock(Duration::from_millis(250));
    expect_slide(visual);
    // Keep the share and controls intact. No focus event, redraw or
    // scheduled text refresh tells the panel that the slide is covered.
    clock.advance_clock(Duration::from_millis(250));
    visual.run_until_parked();
    assert!(session.active() && labels(visual).contains("Example text"));
    covered.store(true, Ordering::SeqCst);
    clock.advance_clock(Duration::from_millis(250));
    visual.run_until_parked();
    assert!(!session.active());
    assert_dismissed(visual);

    // The same window can switch files even before the user grants access.
    visual.update(|window, _| window.activate_window());
    visual.run_until_parked();
    covered.store(false, Ordering::SeqCst);
    let session = review(&mut share, visual);
    changed.store(true, Ordering::SeqCst);
    clock.advance_clock(Duration::from_millis(250));
    visual.run_until_parked();
    assert!(!session.active());
    assert_dismissed(visual);
}

#[gpui::test]
fn slide_cues_follow_consent_and_disappear_on_pause_or_lost_sharing(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    for (via, source) in [
        (Method::Accessibility, "Accessibility"),
        (Method::LocalOcr, "Local OCR"),
    ] {
        let (view, visual) = controls_with_text(
            cx,
            "Roadmap\rprivate notes\nBUG-42\nUnits | 8\nreturn 8;",
            via,
        );
        let owner = capture(&view, Purpose::Meeting, visual);
        let selected = selection(&owner, &owner);
        let host = Rc::new(TestHost {
            scope: selected.scope().clone(),
            focused: Cell::new(true),
        });
        let labels = |visual: &mut VisualTestContext| {
            visual.update(|window, _| window.debug_a11y_tree_json().unwrap())
        };
        visual.update(|window, cx| {
            assert!(view.update(cx, |this, cx| this.offer_meeting(
                &selected,
                host.clone(),
                window,
                cx
            )));
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
        });
        assert!(!labels(visual).contains("BUG-42"));
        assert!(!view.read_with(visual, |v, _| v.started));
        dialog_gate::click(visual, "visual-change", Role::Button);
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            visual.run_until_parked();
            let shown = labels(visual);
            assert!(!shown.contains("private notes"));
            if shown.contains("BUG-42") {
                assert!(shown.contains("Example.Slides · Window 17 · Area 400 by 300 px"));
                assert!(shown.contains(&format!("Possible slide content · {source} · About 0:1")));
                for label in [
                    "Title · Roadmap",
                    "Tickets · BUG-42",
                    "Table · Units | 8",
                    "Code · return 8;",
                    "Pause access",
                    "Revoke access",
                ] {
                    assert!(shown.contains(label), "missing {label}");
                }
                break;
            }
            assert!(Instant::now() < deadline, "missing slide preview");
            std::thread::sleep(Duration::from_millis(1));
        }
        if via == Method::LocalOcr {
            dialog_gate::click(visual, "visual-change", Role::Button);
            assert!(labels(visual).contains("On-screen text access is paused"));
            assert!(!labels(visual).contains("BUG-42"));
            assert!(view.read_with(visual, |v, _| !v.started && v.redraw.is_none()));
            // Sharing ends while paused. Review must not offer that source again.
            host.focused.set(false);
            dialog_gate::click(visual, "visual-change", Role::Button);
        } else {
            // Even without user interaction, a scheduled refresh must ask
            // the host for new evidence before showing anything again.
            host.focused.set(false);
            let clock = visual.update(|_, cx| cx.background_executor().clone());
            clock.advance_clock(Duration::from_secs(3));
            visual.run_until_parked();
        }
        assert!(!labels(visual).contains("BUG-42"));
        assert!(view.read_with(visual, |v, _| v.panel.is_none()
            && !v.started
            && v.redraw.is_none()));
    }
}

#[gpui::test]
fn dictation_displays_only_terms_until_revoked_or_focus_changes(cx: &mut TestAppContext) {
    // The local reader wakes the panel from a real worker thread.
    cx.executor().allow_parking();
    for (input, expected) in [
        (
            "Use BroScribe with the API. BroScribe",
            "Terms from the selection · BroScribe · API",
        ),
        ("Backup codes ABCXYZ", "No terms to preview."),
    ] {
        let (view, visual) = controls_with_text(cx, input, Method::Accessibility);
        let editor = crate::test_support::fake_target();
        let choose = |owner: &CaptureOwner| {
            VisualPicker::new(
                owner.handle().for_editor(&editor).unwrap(),
                binding(owner, &owner.lifetime),
                None,
                ENABLED.clone(),
                || true,
            )
            .filter_windows(vec![candidate("org.example.notes", editor.pid, 7)])
            .select(
                0,
                Target {
                    app_id: "org.example.notes".into(),
                    pid: editor.pid,
                    window_id: 7,
                    editor: editor.control.clone(),
                    region: None,
                    ..target()
                },
                Area::WholeWindow,
                false,
            )
            .unwrap()
        };
        for lose_focus in [true, false] {
            let owner = capture(&view, Purpose::Dictation, visual);
            let selection = choose(&owner);
            let waiting = choose(&owner);
            let scope = selection.scope();
            let host = Rc::new(TestHost {
                scope: scope.clone(),
                focused: Cell::new(true),
            });
            visual.update(|window, cx| {
                assert!(view.update(cx, |this, cx| this.offer_dictation(
                    &selection,
                    host.clone(),
                    window,
                    cx
                )));
            });
            // Reading the last frame must not draw another one. Each new
            // render deliberately hides the terms until rechecked.
            let labels = |visual: &mut VisualTestContext| {
                visual.update(|window, _| window.debug_a11y_tree_json().unwrap())
            };
            visual.update(|window, cx| {
                window.activate_a11y_for_tests();
                window.draw(cx).clear(cx);
            });
            assert!(!labels(visual).contains(expected));
            assert!(scope.can_start());
            dialog_gate::click(visual, "visual-change", Role::Button);
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                visual.run_until_parked();
                let shown = labels(visual);
                assert!(!shown.contains(input) && !shown.contains("ABCXYZ"));
                if shown.contains(expected) {
                    assert!(shown.contains("Revoke access"));
                    assert!(!shown.contains("Pause access"));
                    break;
                }
                assert!(Instant::now() < deadline, "missing term preview");
                std::thread::sleep(Duration::from_millis(1));
            }
            if lose_focus {
                host.focused.set(false);
                view.update(visual, |_, cx| cx.notify());
            } else {
                dialog_gate::click(visual, "visual-stop", Role::Button);
            }
            dialog_gate::draw(visual);
            assert!(!labels(visual).contains(expected));
            assert!(view.read_with(visual, |v, _| v.panel.is_none() && v.redraw.is_none()));
            assert_inactive(&view, live(scope), visual);
            assert!(owner.handle().for_editor(&editor).is_none());
            visual.update(|window, cx| {
                view.update(cx, |this, cx| {
                    assert!(!this.offer(&waiting, live(waiting.scope()), window, cx));
                })
            });
        }
    }
}

#[gpui::test]
fn stale_actions_and_changed_evidence_cannot_reauthorize_a_selection(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Dictation, visual);
    let editor = crate::test_support::fake_target();
    let pid = target().pid;
    let windows = || {
        VisualPicker::new(
            owner.handle().for_editor(&editor).unwrap(),
            binding(&owner, &owner.lifetime),
            None,
            ENABLED.clone(),
            || true,
        )
        .filter_windows(vec![
            candidate("org.example.notes", editor.pid, 7),
            candidate("org.example.notes", editor.pid, 8),
            candidate("Example.Slides", pid, 17),
        ])
    };
    let current = Target {
        app_id: "org.example.notes".into(),
        pid: editor.pid,
        window_id: 7,
        editor: editor.control.clone(),
        region: None,
        ..target()
    };
    assert_eq!(windows().entries().len(), 1);
    let mut changed = current.clone();
    changed.editor = Some(broscribe_platform::FocusedControl::new(2u32));
    assert!(
        windows()
            .select(0, changed, Area::WholeWindow, false)
            .is_none()
    );
    let handle = windows()
        .select(0, current, Area::WholeWindow, false)
        .unwrap();
    let scope = handle.scope();
    visual.update(|window, cx| {
        view.update(cx, |v, cx| {
            assert!(!v.offer(
                &handle,
                Live {
                    excluded: true,
                    ..live(scope)
                },
                window,
                cx
            ));
            assert!(v.panel.is_none());
        })
    });
    let stale = offer(&view, &handle, visual);
    let position = dialog_gate::center(visual, "visual-stop", Role::Button);
    let modifiers = gpui::Modifiers::none();
    let button = gpui::MouseButton::Left;
    visual.simulate_mouse_down(position, button, modifiers);
    visual.update(|window, cx| {
        view.update(cx, |v, cx| {
            assert!(v.offer(&handle, live(scope), window, cx))
        });
        stale.dispatch_action(&gpui::base::actions::Cancel, window, cx);
        // Release over the old Cancel button before GPUI draws its replacement.
        window.dispatch_event(
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                position,
                button,
                modifiers,
                click_count: 1,
            }),
            cx,
        );
    });
    dialog_gate::draw(visual);
    assert!(view.read_with(visual, |v, _| v.panel.is_some()));
    visual.update(|window, cx| view.update(cx, |this, cx| this.advance(&stale, window, cx)));
    assert_inactive(&view, live(scope), visual);
    let mut different = ENABLED.clone();
    different.meetings = false;
    for invalid in [
        Live {
            requests: &different,
            ..live(scope)
        },
        Live {
            current: None,
            ..live(scope)
        },
        Live {
            indicator: None,
            ..live(scope)
        },
    ] {
        offer(&view, &handle, visual);
        dialog_gate::click(visual, "visual-change", Role::Button);
        assert_inactive(&view, invalid, visual);
        assert_inactive(&view, live(scope), visual);
    }
}

#[gpui::test]
fn cancelling_before_paint_or_by_shortcut_returns_focus_to_the_opener(cx: &mut TestAppContext) {
    cx.update(|cx| cx.bind_keys(crate::menu::key_bindings(cx)));
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Meeting, visual);
    let handle = selection(&owner, &owner);
    let scope = handle.scope();
    assert!(kit::tab_to(visual, focus_harness::OUTSIDE));
    let opener = visual.update(|window, cx| window.focused(cx).unwrap());
    // An interruption can arrive after construction but before first paint.
    visual.update(|window, cx| {
        let list = picker(&owner, &owner).filter_windows(Vec::new());
        let chooser = cx.new(|cx| VisualChooser::new(list, window, cx));
        assert!(!opener.is_focused(window));
        chooser.update(cx, |v, cx| v.cancel(window, cx));
        assert!(opener.is_focused(window));
    });
    for key in ["secondary-.", "escape"] {
        offer(&view, &handle, visual);
        dialog_gate::click(visual, "visual-change", Role::Button);
        expect_text(&view, scope, visual);
        visual.simulate_keystrokes(key);
        dialog_gate::draw(visual);
        assert!(view.read_with(visual, |v, _| v.panel.is_none()), "{key}");
        assert!(
            visual.update(|window, _| opener.is_focused(window)),
            "{key}"
        );
    }
}

#[gpui::test]
fn polling_before_paint_waits_for_the_indicator(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Meeting, visual);
    let handle = selection(&owner, &owner);
    let scope = handle.scope();
    let presented = offer(&view, &handle, visual);
    visual.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.advance(&presented, window, cx);
            assert!(matches!(
                v.poll(
                    Live {
                        indicator: None,
                        ..live(scope)
                    },
                    window,
                    cx
                ),
                Preview::Inactive
            ));
            assert!(v.panel.is_some() && !v.started);
        })
    });
    dialog_gate::draw(visual);
    expect_text(&view, scope, visual);
}

#[gpui::test]
fn losing_the_indicator_ends_access_even_if_it_returns(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Meeting, visual);
    let handle = selection(&owner, &owner);
    let scope = handle.scope();
    visual.simulate_scale_factor_change(1.5);
    assert!(kit::tab_to(visual, focus_harness::OUTSIDE));
    let opener = visual.update(|window, cx| window.focused(cx).unwrap());
    for loss in ["deactivate", "minimize", "clip", "close"] {
        offer(&view, &handle, visual);
        dialog_gate::click(visual, "visual-change", Role::Button);
        expect_text(&view, scope, visual);
        // Start another presentation. Neither the old text nor a queued
        // approval may reappear when visibility returns.
        visual.update(|window, cx| {
            view.update(cx, |v, cx| {
                assert!(matches!(v.poll(live(scope), window, cx), Preview::Pending));
            })
        });
        match loss {
            "deactivate" => {
                visual.deactivate_window();
                assert!(view.read_with(visual, |v, _| v.panel.is_none() && !v.started));
                visual.update(|window, cx| {
                    assert!(window.is_visible() && !window.is_window_active());
                    assert!(opener.is_focused(window));
                    view.update(cx, |v, cx| {
                        assert!(!v.offer(&handle, live(scope), window, cx));
                    });
                    window.activate_window();
                });
            }
            "minimize" => {
                visual.simulate_visibility_change(WindowVisibility::Hidden);
                visual.simulate_visibility_change(WindowVisibility::Visible);
            }
            "clip" => {
                focus_harness::resize(visual, 520., 55.);
                focus_harness::resize(visual, 520., 420.);
            }
            _ => {
                visual.update(|window, _| window.remove_window());
            }
        }
        visual.run_until_parked();
        assert!(
            view.read_with(visual, |v, _| v.panel.is_none() && !v.started),
            "{loss}"
        );
    }
}

#[gpui::test]
fn desktop_interruption_expires_a_live_preview_and_stale_probes(cx: &mut TestAppContext) {
    let (_dir, state) = crate::test_support::activity_state(cx);
    let desktop = broscribe_platform::fakes::FakeDesktopInterruptions::default();
    state.update(cx, |s, _| {
        s.visual_policy.set_desktop(Some(Box::new(desktop.clone())))
    });
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Meeting, visual);
    let request = |visual: &mut VisualTestContext| {
        let handle = owner.handle();
        let (binding, mut listening) =
            state.update(visual, |s, cx| s.visual_policy.arm(&handle, cx).unwrap());
        assert_eq!(listening.try_recv(), Ok(Some(())));
        VisualPicker::new(
            handle,
            binding,
            Some(candidate("Example.Slides", target().pid, 17)),
            ENABLED.clone(),
            || true,
        )
    };
    let choice = select_region(request(visual));
    let scope = choice.scope().clone();
    offer(&view, &choice, visual);
    drop(choice);
    dialog_gate::click(visual, "visual-change", Role::Button);
    expect_text(&view, &scope, visual);
    let interrupt = desktop.callback().unwrap();
    let delivery = visual.update(|_, cx| {
        cx.background_spawn(async move {
            interrupt();
            interrupt();
            assert!(
                !scope.session.active(),
                "worker must expire before UI dispatch"
            );
        })
    });
    visual.run_until_parked();
    futures::executor::block_on(delivery);
    assert!(desktop.callback().is_none());
    assert!(owner.handle().active());
    assert!(view.read_with(visual, |v, _| v.panel.is_none() && !v.started));

    let old = request(visual);
    let pending = visual.update(|_, cx| old.probe(cx, |_| panic!("stale probe ran")));
    state.update(visual, |s, _| s.visual_policy.revoke());
    let next = request(visual);
    let busy = visual.update(|_, cx| next.probe(cx, |_| panic!("overlapping probe ran")));
    visual.run_until_parked();
    assert_eq!(futures::executor::block_on(pending), None::<()>);
    assert_eq!(futures::executor::block_on(busy), None::<()>);
    let stale = visual.update(|_, cx| old.probe(cx, |_| panic!("expired probe ran")));
    let retry = visual.update(|_, cx| next.probe(cx, |_| 1));
    let clock = visual.update(|_, cx| cx.background_executor().clone());
    while clock.tick() {}
    assert_eq!(futures::executor::block_on(stale), None::<()>);
    assert_eq!(futures::executor::block_on(retry), Some(1));
    // Let enumeration finish, then withhold the list from its caller
    // until the deadline. The list must not arrive with selectable rows.
    let rows = Windows {
        rows: vec![candidate("Example.Slides", target().pid, 17)].into(),
        inspect: Default::default(),
        cover_left_edge: Default::default(),
    };
    let delayed = visual.update(|_, cx| next.windows(Box::new(rows), cx));
    while clock.tick() {}
    clock.advance_clock(Duration::from_secs(3));
    let Err(error) = futures::executor::block_on(delayed) else {
        panic!("received a window list after the delivery deadline");
    };
    assert_eq!(error.code(), "window_list_unavailable");
    visual.run_until_parked();
    assert!(desktop.callback().is_none());

    // Keep the selection alive across a failed worker check. Restoring the
    // settings must not revive it, even before GPUI handles the expiry.
    let handle = owner.handle();
    let (binding, mut listening) =
        state.update(visual, |s, cx| s.visual_policy.arm(&handle, cx).unwrap());
    assert_eq!(listening.try_recv(), Ok(Some(())));
    let valid = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let check = valid.clone();
    let held = select_region(VisualPicker::new(
        handle,
        binding,
        Some(candidate("Example.Slides", target().pid, 17)),
        ENABLED.clone(),
        move || check.load(std::sync::atomic::Ordering::SeqCst),
    ));
    let session = held.scope().session.clone();
    assert!(session.active());
    assert!(!session.settings_current());
    valid.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(!session.settings_current());
    assert!(!held.picker.active());
    assert!(owner.handle().active());
}

#[gpui::test]
fn policy_expiry_clears_the_preview_without_ending_the_capture(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Meeting, visual);
    let policy = capture(&view, Purpose::Meeting, visual);
    let first = selection(&owner, &policy);
    let scope = first.scope();
    offer(&view, &first, visual);
    dialog_gate::click(visual, "visual-change", Role::Button);
    expect_text(&view, scope, visual);
    visual.update(|_, _| drop(policy));
    assert!(owner.handle().active() && !first.picker.active());
    assert!(view.read_with(visual, |v, _| v.panel.is_none() && !v.started));

    let policy = capture(&view, Purpose::Meeting, visual);
    let mut current = selection(&owner, &policy);
    visual.update(|window, cx| {
        view.update(cx, |v, cx| {
            assert!(!v.offer(&current, live(scope), window, cx));
            // An out-of-date host must not omit an exclusion checked on disk.
            current
                .picker
                .requests
                .excluded_apps
                .insert(broscribe_core::config::VisualAppId::parse("example.slides").unwrap());
            assert!(!v.offer(&current, live(current.scope()), window, cx));
        })
    });
}

#[gpui::test]
fn ending_capture_clears_the_preview_and_invalidates_the_picker(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let owner = capture(&view, Purpose::Meeting, visual);
    let handle = selection(&owner, &owner);
    let scope = handle.scope();
    assert!(kit::tab_to(visual, focus_harness::OUTSIDE));
    let opener = visual.update(|window, cx| window.focused(cx).unwrap());
    offer(&view, &handle, visual);
    dialog_gate::click(visual, "visual-change", Role::Button);
    expect_text(&view, scope, visual);
    // Controller transitions take place in a GPUI update. The weak
    // session expires even before GPUI can deliver the release callback.
    visual.update(|_, _| {
        drop(owner);
        assert!(!handle.picker.active());
    });
    assert!(view.read_with(visual, |v, _| v.panel.is_none() && !v.started));
    assert!(visual.update(|window, _| opener.is_focused(window)));

    let resumed = capture(&view, Purpose::Meeting, visual);
    let current = selection(&resumed, &resumed);
    let fresh = current.scope();
    let another = capture(&view, Purpose::Meeting, visual);
    visual.update(|window, cx| {
        view.update(cx, |v, cx| {
            assert!(!v.offer(&handle, live(scope), window, cx));
            // Same profile and purpose, both still active. Only their
            // capture identities distinguish these two requests.
            assert!(!v.offer(&selection(&another, &resumed), live(fresh), window, cx));
            for other in [
                Scope {
                    purpose: Purpose::Dictation,
                    ..fresh.clone()
                },
                Scope {
                    profile: "other".into(),
                    ..fresh.clone()
                },
            ] {
                assert!(!v.offer(&current, live(&other), window, cx));
            }
        })
    });
    offer(&view, &current, visual);
    assert_inactive(&view, live(fresh), visual);
}

struct ChooserHost(FocusHandle, Option<Entity<VisualChooser>>);

impl Render for ChooserHost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .track_focus(&self.0)
            .children(self.1.clone())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scenario {
    Stable,
    Unsupported,
    FocusUnavailable,
    FocusOnAttach,
    ExpireOnOpen,
    ExpireOnReview,
    SwitchDocument,
    SwitchAfterReview,
    Resize,
    Hide,
    DuplicateId,
    CoveredEdge,
}

type ChooserFixture<'a> = (
    CaptureOwner,
    FocusHandle,
    std::sync::mpsc::Receiver<Option<Rc<VisualSelection>>>,
    &'a mut VisualTestContext,
    Weak<()>,
);

fn chooser(cx: &mut TestAppContext, scenario: Scenario) -> ChooserFixture<'_> {
    let (host, visual) = focus_harness::root_window(cx, 540., 500., |_, cx| {
        cx.new(|cx| ChooserHost(cx.focus_handle(), None))
    });
    // Open the chooser only after the test harness activates its window.
    let session = host.update(visual, |_, cx| {
        CaptureOwner::new(
            CaptureInterval::Meeting(std::num::NonZeroU64::MIN),
            Some(Duration::from_secs(12)),
            cx,
        )
    });
    let watch = Watch::default();
    let watching = Arc::downgrade(&watch.lifetime);
    let (opener, view) = visual.update(|window, cx| {
        let opener = host.read(cx).0.clone();
        opener.focus(window, cx);
        // Model the preferences watcher expiring the worker token while
        // its corresponding GPUI entity is still alive.
        let mut expiry = matches!(
            scenario,
            Scenario::ExpireOnOpen | Scenario::ExpireOnReview | Scenario::FocusOnAttach
        )
        .then(|| Arc::new(()));
        let mut policy = binding(&session, expiry.as_ref().unwrap_or(&session.lifetime));
        if scenario == Scenario::FocusOnAttach {
            let token = std::sync::Mutex::new(expiry.take());
            policy.expire = Arc::new(move || drop(token.lock().unwrap().take()));
        }
        let picker = VisualPicker::new(
            session.handle(),
            policy,
            Some(candidate("Example.Slides", target().pid, 18)),
            ENABLED.clone(),
            || true,
        );
        let source = Arc::new(Windows {
            inspect: Default::default(),
            cover_left_edge: Arc::new(AtomicBool::new(scenario == Scenario::CoveredEdge)),
            rows: vec![
                candidate("Example.Slides", target().pid, 17),
                candidate("Example.Slides", target().pid, 18),
            ]
            .into(),
        });
        let list = picker.test_windows(source.clone());
        let mut checks = 0;
        if scenario != Scenario::Unsupported {
            let weak = Arc::downgrade(&source);
            *source.inspect.lock().unwrap() = Some((
                Box::new(move |row, current| {
                    assert!(current());
                    let source = weak.upgrade().unwrap();
                    let mut observed = Target {
                        window_id: row.window_id,
                        region: None,
                        ..target()
                    };
                    checks += 1;
                    if checks > 1 {
                        match scenario {
                            Scenario::SwitchDocument => observed.incarnation += 1,
                            Scenario::SwitchAfterReview if checks > 2 => observed.incarnation += 1,
                            Scenario::Resize => observed.width += 1,
                            Scenario::Hide => source.rows.lock().unwrap().clear(),
                            Scenario::DuplicateId => source.rows.lock().unwrap().push(candidate(
                                "Other",
                                82,
                                row.window_id,
                            )),
                            Scenario::ExpireOnReview => drop(expiry.take()),
                            _ => {}
                        }
                    } else if scenario == Scenario::ExpireOnOpen {
                        drop(expiry.take());
                    }
                    Some(observed)
                }),
                scenario,
                watch,
            ));
        }
        let view = cx.new(|cx| VisualChooser::new(list, window, cx));
        host.update(cx, |host, cx| {
            host.1 = Some(view.clone());
            cx.notify();
        });
        (opener, view)
    });
    dialog_gate::draw(visual);
    let (send, events) = std::sync::mpsc::channel();
    visual.update(|_, cx| {
        cx.subscribe(&view, move |_, event, _| {
            let choice = match event {
                ChooserEvent::Review(selection) => Some(selection.clone()),
                ChooserEvent::Cancelled => None,
            };
            send.send(choice).unwrap();
        })
        .detach();
    });
    assert!(kit::tab_to(visual, "Window 18 · Example.Slides"));
    focus_harness::press(visual, "enter");
    dialog_gate::draw(visual);
    (session, opener, events, visual, watching)
}

fn second_press(visual: &mut VisualTestContext, id: &str, role: Role) {
    let position = dialog_gate::center(visual, id, role);
    visual.simulate_event(gpui::MouseDownEvent {
        button: gpui::MouseButton::Left,
        position,
        click_count: 2,
        modifiers: gpui::Modifiers::none(),
        first_mouse: false,
    });
    visual.simulate_event(gpui::MouseUpEvent {
        button: gpui::MouseButton::Left,
        position,
        click_count: 2,
        modifiers: gpui::Modifiers::none(),
    });
}

#[gpui::test]
fn chooser_rechecks_the_document_and_list_before_sending_a_review(cx: &mut TestAppContext) {
    for scenario in [
        Scenario::Unsupported,
        Scenario::FocusUnavailable,
        Scenario::SwitchDocument,
        Scenario::Resize,
        Scenario::Hide,
        Scenario::DuplicateId,
        Scenario::CoveredEdge,
        Scenario::ExpireOnReview,
    ] {
        let (_owner, opener, events, visual, _) = chooser(cx, scenario);
        if !matches!(scenario, Scenario::Unsupported | Scenario::FocusUnavailable) {
            assert!(kit::tab_to(visual, "Custom area"));
            visual.simulate_keystrokes("right");
            dialog_gate::click(visual, "visual-review", Role::Button);
        }
        if scenario != Scenario::ExpireOnReview {
            // The second press on Review can land on Close after a fast failure.
            second_press(visual, "visual-back", Role::Button);
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("visual-step")),
                    ("Status", i18n::t(Key::VisualUnavailable, cx)),
                );
            });
            assert!(events.try_recv().is_err());
            dialog_gate::click(visual, "visual-back", Role::Button);
        }
        assert!(events.try_recv().unwrap().is_none());
        assert!(events.try_recv().is_err());
        assert!(visual.update(|window, _| opener.is_focused(window)));
    }
}

#[gpui::test]
fn chooser_cannot_widen_bad_input_and_reviews_only_the_displayed_window(cx: &mut TestAppContext) {
    // The leftmost two pixels are covered, outside the chosen crop.
    let (owner, _, events, visual, watching) = chooser(cx, Scenario::CoveredEdge);
    // A second press from the row must not widen the area or opt into OCR.
    for (id, role) in [
        ("visual-whole", Role::RadioButton),
        ("visual-ocr", Role::CheckBox),
    ] {
        second_press(visual, id, role);
    }
    assert!(kit::tab_to(visual, "Left (px)"));
    visual.simulate_input("2");
    assert!(kit::tab_to(visual, "Top (px)"));
    visual.simulate_input("3");
    assert!(kit::tab_to(visual, "Width (px)"));
    visual.simulate_input("801");
    assert!(kit::tab_to(visual, "Height (px)"));
    visual.simulate_input("200");
    dialog_gate::click(visual, "visual-review", Role::Button);
    assert!(events.try_recv().is_err());
    assert!(kit::tab_to(visual, "Width (px)"));
    visual.simulate_keystrokes("secondary-a");
    visual.simulate_input("400");
    dialog_gate::click(visual, "visual-ocr", Role::CheckBox);
    dialog_gate::click(visual, "visual-review", Role::Button);
    let choice = events.try_recv().unwrap().unwrap();
    assert!(choice.scope().allow_local_ocr);
    assert!(
        choice.scope().target
            == Target {
                window_id: 18,
                region: Some(Region {
                    x: 2,
                    y: 3,
                    width: 400,
                    height: 200
                }),
                ..target()
            }
    );
    // The host can still offer the exact selection after its event callback
    // returns. No preview starts until the separate consent step.
    let (panel, visual) = controls(cx);
    let cancel = offer(&panel, &choice, visual);
    assert!(visual.update(|window, _| cancel.is_focused(window)));
    assert_inactive(&panel, live(choice.scope()), visual);
    dialog_gate::click(visual, "visual-change", Role::Button);
    expect_text(&panel, choice.scope(), visual);
    assert!(watching.upgrade().is_some());
    // Let GPUI dispatch the release while the stale choice is still alive.
    visual.update(|_, _| drop(owner));
    assert!(!choice.picker.active());
    assert!(watching.upgrade().is_none());
}

#[gpui::test]
fn allowing_a_request_cannot_follow_a_tab_switch_after_review(cx: &mut TestAppContext) {
    let (_owner, _, events, visual, _) = chooser(cx, Scenario::SwitchAfterReview);
    assert!(kit::tab_to(visual, "Custom area"));
    visual.simulate_keystrokes("right");
    dialog_gate::click(visual, "visual-review", Role::Button);
    let choice = events.try_recv().unwrap().unwrap();
    let (panel, visual) = controls(cx);
    offer(&panel, &choice, visual);
    dialog_gate::click(visual, "visual-change", Role::Button);
    // Both the host and the text adapter still report the original scope.
    // Only the chooser's stateful inspector knows about the new tab.
    let deadline = Instant::now() + Duration::from_secs(2);
    while visual.update(|window, cx| {
        panel.update(cx, |this, cx| {
            assert!(
                this.panel
                    .as_ref()
                    .is_some_and(|p| p.phase == Phase::Allowed)
            );
            match this.poll(live(choice.scope()), window, cx) {
                Preview::Pending => true,
                Preview::Inactive => false,
                _ => panic!("a different tab reached the preview"),
            }
        })
    }) {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(panel.read_with(visual, |this, _| this.panel.is_none()));
}

#[gpui::test]
fn chooser_requires_explicit_whole_window_and_expires_with_the_session(cx: &mut TestAppContext) {
    for cancel in [false, true] {
        let (owner, _, events, visual, _) = chooser(cx, Scenario::Stable);
        assert!(kit::tab_to(visual, "Custom area"));
        visual.simulate_keystrokes("right");
        assert!(kit::tab_to(visual, "Review request"));
        if cancel {
            drop(owner);
            visual.run_until_parked();
            focus_harness::press(visual, "enter");
            assert!(events.try_recv().unwrap().is_none());
        } else {
            focus_harness::press(visual, "enter");
            let choice = events.try_recv().unwrap().unwrap();
            let scope = choice.scope();
            assert!(scope.target.region.is_none() && !scope.allow_local_ocr);
        }
        assert!(events.try_recv().is_err());
    }
    let (_owner, opener, events, visual, _) = chooser(cx, Scenario::Stable);
    visual.deactivate_window();
    visual.update(|window, _| {
        assert!(!window.is_window_active() && opener.is_focused(window));
        window.activate_window();
    });
    visual.run_until_parked();
    assert!(events.try_recv().unwrap().is_none());
    for scenario in [Scenario::ExpireOnOpen, Scenario::FocusOnAttach] {
        let (_owner, _, events, ..) = chooser(cx, scenario);
        assert!(events.try_recv().unwrap().is_none());
    }
}

#[gpui::test]
fn chooser_reveals_each_area_control_by_keyboard(cx: &mut TestAppContext) {
    cx.update(|cx| cx.bind_keys(crate::menu::key_bindings(cx)));
    let (_owner, opener, events, visual, _) = chooser(cx, Scenario::Stable);
    kit::assert_tab_region_at_both_sizes(
        visual,
        "Document area",
        "visual-choices",
        &[
            "Custom area",
            "Left (px)",
            "Top (px)",
            "Width (px)",
            "Height (px)",
            "Use local image recognition",
            "Cancel",
            "Review request",
        ],
    );
    assert!(kit::tab_to(visual, "Width (px)"));
    visual.simulate_keystrokes("escape");
    assert!(events.try_recv().unwrap().is_none());
    assert!(visual.update(|window, _| opener.is_focused(window)));
    let (_owner, opener, events, visual, _) = chooser(cx, Scenario::Stable);
    assert!(kit::tab_to(visual, "Top (px)"));
    visual.simulate_keystrokes("secondary-.");
    assert!(events.try_recv().unwrap().is_none());
    assert!(visual.update(|window, _| opener.is_focused(window)));
}

#[gpui::test]
fn presentation_saves_only_reviewed_cues_after_a_fresh_check(cx: &mut TestAppContext) {
    use broscribe_core::{Library, cleanup, config::Config, ledger, lifecycle, maintenance};
    use std::fs;

    cx.executor().allow_parking();
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let _lease = maintenance::ModeLease::acquire(&data, Duration::ZERO).unwrap();
    let library = Library::open(tmp.path().join("library"))
        .unwrap()
        .with_cleanup_profile(&data);
    fs::write(Config::path(&data), "[visual_context]\nmeetings = true\n").unwrap();
    let session = "s-20261116-100000-abcd";
    let start = "2026-11-16T10:00:00Z";
    let journals = lifecycle::journal_root(&data);
    let dir = journals.join(session);
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join(lifecycle::SESSION_MANIFEST),
        serde_json::json!({
            "version": lifecycle::SESSION_MANIFEST_VERSION,
            "session_id": session, "started_at": start, "state": "recording", "owner_pid": 4242,
            "meta": { "library_root": library.root().canonicalize().unwrap() },
        })
        .to_string(),
    )
    .unwrap();
    ledger::Store::journal(&journals, library.root())
        .record(
            &ledger::Owner::Session(session.into()),
            &dir,
            ledger::Kind::Journal,
        )
        .unwrap();
    let path = dir.join(cleanup::VISUAL_CONTEXT);

    // Every repaint starts a worker check and hides the text. Hit the
    // actual control that just painted, without forcing a second redraw.
    let wait = |visual: &mut VisualTestContext, expected: &str| {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            visual.run_until_parked();
            let labels = visual.update(|window, _| window.debug_a11y_tree_json().unwrap());
            if labels.contains(expected) {
                return labels;
            }
            assert!(Instant::now() < until, "missing {expected} in {labels}");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let click = |visual: &mut VisualTestContext, id: &str| {
        let center = visual.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::Button)
                        && node.path().last().is_some_and(|p| p.to_string() == id)
                })
                .unwrap_or_else(|| panic!("missing {id}"))
                .bounds()
                .center()
        });
        visual.simulate_click(center, gpui::Modifiers::none());
    };
    let (view, visual) = controls_with_text(
        cx,
        "Roadmap\nBUG-42\nUnits | 8\nreturn 8;",
        Method::Accessibility,
    );
    let owner = capture(&view, Purpose::Meeting, visual);
    let open = |visual: &mut VisualTestContext| {
        let mut choice = picker(&owner, &owner);
        choice.save = Some(review::Destination {
            library: library.clone(),
            session: session.into(),
            start: start.parse().unwrap(),
            expiry: "2099-12-01T10:00:00Z".parse().unwrap(),
        });
        let selected = select_region(choice);
        let host = Rc::new(TestHost {
            scope: selected.scope().clone(),
            focused: Cell::new(true),
        });
        visual.update(|window, cx| {
            assert!(view.update(cx, |v, cx| v.offer_meeting(
                &selected,
                host.clone(),
                window,
                cx
            )));
            window.activate_a11y_for_tests();
            window.draw(cx).clear(cx);
        });
        dialog_gate::click(visual, "visual-change", Role::Button);
        host
    };
    assert!(kit::tab_to(visual, focus_harness::OUTSIDE));
    let opener = visual.update(|window, cx| window.focused(cx).unwrap());
    open(visual);
    wait(visual, "Title · Roadmap");
    assert!(kit::tab_to(visual, "Include"));
    focus_harness::press(visual, "space");
    wait(visual, "Selected · 1");
    visual.simulate_keystrokes("escape");
    assert!(view.read_with(visual, |v, _| v.panel.is_none()));
    assert!(visual.update(|window, _| opener.is_focused(window)));
    assert!(!path.exists());

    let host = open(visual);
    wait(visual, "Title · Roadmap");
    click(visual, "cue-next");
    wait(visual, "Tickets · BUG-42");
    click(visual, "cue-toggle");
    wait(visual, "Selected · 1");
    click(visual, "cue-review");
    wait(visual, "Save selection locally");
    assert!(!path.exists());
    click(visual, "visual-change");
    wait(visual, "On-screen text access is paused");
    dialog_gate::click(visual, "visual-change", Role::Button);
    dialog_gate::click(visual, "visual-change", Role::Button);
    assert!(wait(visual, "Title · Roadmap").contains("Selected · 0"));
    click(visual, "cue-toggle");
    wait(visual, "Selected · 1");
    click(visual, "cue-review");
    wait(visual, "Review 1 of 1");
    // Sharing ends after the final page paints but before the save click.
    host.focused.set(false);
    click(visual, "cue-save");
    visual.run_until_parked();
    assert!(view.read_with(visual, |v, _| v.panel.is_none()));
    assert!(!path.exists());

    open(visual);
    wait(visual, "Title · Roadmap");
    click(visual, "cue-toggle");
    wait(visual, "Selected · 1");
    click(visual, "cue-next");
    wait(visual, "Tickets · BUG-42");
    click(visual, "cue-toggle");
    wait(visual, "Selected · 2");
    click(visual, "cue-review");
    let first = wait(visual, "Review 1 of 2");
    assert!(first.contains("Roadmap") && !first.contains("Save selection locally"));
    click(visual, "cue-continue");
    let last = wait(visual, "Review 2 of 2");
    let deadline = visual.update(|_, cx| {
        crate::ui::format::local_date_time_in(
            i18n::locale(cx),
            &"2099-12-01T10:00:00Z".parse().unwrap(),
        )
    });
    assert!(last.contains("BUG-42") && last.contains(&deadline));
    assert!(!path.exists());
    click(visual, "cue-save");
    wait(visual, "Selection saved locally.");
    let doc: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let cues = doc["excerpts"].as_array().unwrap();
    assert_eq!(cues.len(), 2);
    assert_eq!(cues[0]["text"], "Roadmap");
    assert_eq!(cues[1]["text"], "BUG-42");
    assert_eq!(cues[1]["kind"], "ticket");
    assert_eq!(cues[1]["app"], "example.slides");
    assert_eq!(cues[1]["method"], "accessibility");
    assert_eq!(cues[1]["area"], "region");
    assert!(cues[1]["first_ms"].as_u64().unwrap() >= 12_000);
    assert_eq!(cues[1]["last_ms"], doc["capture_ms"]);
}
