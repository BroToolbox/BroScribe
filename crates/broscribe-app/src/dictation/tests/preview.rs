use super::*;
use crate::test_support::fake_target;
use crate::ui::a11y_tree;
use crate::ui::kit::{self, dialog_gate, focus_harness};
use crate::visual_session::{DictationPanel, DictationSurface, VisualSession};
use broscribe_platform::{
    DictationPanelProbe, WindowInspector,
    fakes::{FakeDesktopInterruptions, FakeLocalTextReader},
    visual_context::{
        ContextReader, DesktopSubscription, DocumentArea, DocumentInspection, Method, Observation,
        Purpose, Request, Target, WindowCandidate,
    },
};
use gpui::{Role, VisualTestContext};
use std::cell::Cell;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[derive(Clone, Default)]
struct Notes {
    changed: Arc<AtomicBool>,
    hidden: Arc<AtomicBool>,
    covered: Arc<AtomicBool>,
    inaccessible: Arc<AtomicBool>,
}
impl DesktopSubscription for Notes {}

impl DictationPanelProbe for Notes {
    fn present(&self) -> bool {
        !self.hidden.load(Ordering::SeqCst)
    }

    fn has_indicator(&self, status: &str, revoke: &str) -> bool {
        assert_eq!(status, "On-screen text access is on");
        assert_eq!(revoke, "Revoke access");
        !self.inaccessible.load(Ordering::SeqCst)
    }
}

impl WindowInspector for Notes {
    fn bind_dictation_panel(
        &mut self,
        _: &dyn broscribe_platform::overlay::HasWindowHandle,
        pid: u32,
    ) -> Option<Box<dyn DictationPanelProbe>> {
        assert_eq!(pid, fake_target().pid);
        Some(Box::new(self.clone()))
    }

    fn windows(&self) -> broscribe_platform::Result<Vec<broscribe_platform::WindowInfo>> {
        panic!("no titles")
    }

    fn document_windows(&self) -> broscribe_platform::Result<Vec<WindowCandidate>> {
        Ok([7, 8]
            .map(|window_id| WindowCandidate {
                pid: fake_target().pid,
                app_id: "org.example.notes".into(),
                window_id,
            })
            .into())
    }

    fn document_inspector(
        &self,
        purpose: Purpose,
        row: &WindowCandidate,
        _: Arc<dyn Fn() + Send + Sync>,
        _: &dyn Fn() -> bool,
    ) -> Option<DocumentInspection> {
        assert!(purpose == Purpose::Dictation && row.window_id == 7);
        let changed = self.changed.clone();
        Some(DocumentInspection {
            watch_document: Box::new(move |current| current() && !changed.load(Ordering::SeqCst)),
            inspect: Box::new(|row, _| {
                Some(Target {
                    app_id: row.app_id.clone(),
                    pid: row.pid,
                    window_id: row.window_id,
                    editor: fake_target().control,
                    incarnation: 2,
                    width: 800,
                    height: 600,
                    region: None,
                })
            }),
            attach: Box::new(|| Some(Box::<Notes>::default())),
        })
    }

    fn document_area_clear(&self, row: &WindowCandidate, _: DocumentArea) -> bool {
        assert_eq!(row.window_id, 7);
        !self.covered.load(Ordering::SeqCst)
    }
}

fn labels(visual: &mut VisualTestContext) -> String {
    visual.update(|window, _| window.debug_a11y_tree_json().unwrap())
}

fn review(visual: &mut VisualTestContext) {
    assert!(kit::tab_to(visual, "Window 7 · org.example.notes"));
    assert!(!labels(visual).contains("Window 8"));
    focus_harness::press(visual, "enter");
    dialog_gate::draw(visual);
    assert!(kit::tab_to(visual, "Custom area"));
    assert!(!labels(visual).contains("Use local image recognition"));
    visual.simulate_keystrokes("right");
    dialog_gate::click(visual, "visual-review", Role::Button);
    assert!(labels(visual).contains("org.example.notes · Window 7 · Entire window"));
    assert!(labels(visual).contains("Allow access"));
}

type ActiveCapture = Arc<Mutex<Option<DictationId>>>;

fn listening(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    desktop: FakeDesktopInterruptions,
) -> (Entity<AppState>, DictationFakes, ActiveCapture) {
    cx.executor().allow_parking();
    let active = Arc::new(Mutex::new(None));
    let (state, fakes) = visual_setup(cx, dir, active.clone(), desktop);
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Allowed;
    begin(&fakes, &active, cx);
    (state, fakes, active)
}

fn begin(fakes: &DictationFakes, active: &Mutex<Option<DictationId>>, cx: &mut TestAppContext) {
    assert!(fakes.monitor.emit(HotkeyAction::Toggle));
    cx.run_until_parked();
    let id = started(fakes, cx);
    *active.lock().unwrap() = Some(id.clone());
    send(
        fakes,
        LinkEvent::Dictation(DictationEvent::Level {
            dictation_id: id,
            level: 0.8,
            input: Some(broscribe_ipc::dictation::DictationInput {
                mic_fallback: false,
                channel_fallback: false,
                first_signal_age_ms: Some(0),
            }),
        }),
        cx,
    );
}

fn counting_reader(readable: bool) -> (ContextReader, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let reads = count.clone();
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
        read: move |request: &Request, method: Method| {
            assert!(method == Method::Accessibility && !request.scope().allow_local_ocr);
            reads.fetch_add(1, Ordering::SeqCst);
            readable.then(|| "Use BroScribe with the API".into())
        },
    })
    .unwrap();
    (reader, count)
}

#[gpui::test]
fn dictation_preview_reads_once_after_shortcut_selection_and_consent(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let desktop = FakeDesktopInterruptions::default();
    let (state, fakes, _) = listening(cx, dir.path(), desktop.clone());
    let (reader, count) = counting_reader(true);
    let (view, visual) = focus_harness::root_window(cx, 540., 500., |window, cx| {
        cx.new(|cx| VisualSession::new(reader, window, cx))
    });
    visual.update(|window, _| window.activate_a11y_for_tests());
    let surface = Rc::new(Cell::new(DictationSurface::Editor));
    let open = |visual: &mut VisualTestContext| {
        let surface = surface.clone();
        visual.update(|window, cx| {
            view.update(cx, |this, cx| {
                this.choose_dictation(
                    &state,
                    Box::<Notes>::default(),
                    move |_, _, _| surface.get(),
                    window,
                    cx,
                )
            });
        });
        visual.run_until_parked();
        dialog_gate::draw(visual);
    };

    // A denied replacement also invalidates a picker in another view.
    let prior = state.update(visual, |s, cx| {
        s.visual_picker(crate::visual_session::VisualSource::Dictation, cx)
    });
    visual.run_until_parked();
    let prior = futures::FutureExt::now_or_never(prior).unwrap().unwrap();
    assert!(prior.active());
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Denied;
    open(visual);
    assert!(!prior.active());
    focus_harness::press(visual, "escape");
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Allowed;

    // Cancel even before desktop monitoring is armed.
    let mut waiting = desktop.defer_next();
    open(visual);
    let ready = waiting.try_recv().unwrap().unwrap();
    assert!(!fakes.monitor.emit(HotkeyAction::Cancel));
    focus_harness::press(visual, "escape");
    let _ = ready.send(());
    visual.run_until_parked();
    dialog_gate::draw(visual);
    assert!(!labels(visual).contains("Window 7"));
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(true))
    );

    open(visual);
    review(visual);
    assert!(!fakes.monitor.emit(HotkeyAction::Cancel));
    dialog_gate::click(visual, "visual-stop", Role::Button);
    assert!(!labels(visual).contains("Allow access"));
    open(visual);
    review(visual);
    // A visible editor alone is insufficient even when Allow was clicked.
    dialog_gate::click(visual, "visual-change", Role::Button);
    assert!(!labels(visual).contains("Revoke access"));
    open(visual);
    review(visual);
    surface.set(DictationSurface::Unavailable);
    dialog_gate::click(visual, "visual-change", Role::Button);
    assert!(!labels(visual).contains("Revoke access"));
    surface.set(DictationSurface::Editor);
    open(visual);
    review(visual);
    surface.set(DictationSurface::EditorWithIndicator);
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Denied;
    dialog_gate::click(visual, "visual-change", Role::Button);
    assert!(!labels(visual).contains("Revoke access"));
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Allowed;

    open(visual);
    review(visual);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    dialog_gate::click(visual, "visual-change", Role::Button);
    wait_for_terms(visual);
    assert!(!fakes.monitor.emit(HotkeyAction::Cancel));
    // The controller sees permission disappear and return before the next
    // frame. The original shortcut must not regain access.
    fakes.controller.update(visual, |ctl, cx| {
        for permission in [PermissionState::Denied, PermissionState::Allowed] {
            fakes.privacy.permissions.lock().unwrap().accessibility = permission;
            ctl.refresh_permissions(cx);
        }
        assert!(!ctl.visual_access());
    });
    visual.run_until_parked();
    dialog_gate::draw(visual);
    assert!(!labels(visual).contains("Terms from the selection"));
    assert!(!labels(visual).contains("Revoke access"));
    open(visual);
    assert!(!labels(visual).contains("Window 7"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(phase(&fakes, visual), Some(Phase::Listening));
    focus_harness::press(visual, "escape");
    assert!(fakes.monitor.emit(HotkeyAction::Cancel));
    visual.run_until_parked();
    assert_eq!(phase(&fakes, visual), None);
}

#[gpui::test]
fn popup_waits_for_focus_and_returns_escape_without_stopping_the_mic(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes, _) = listening(cx, dir.path(), Default::default());
    cx.update(crate::ui::theme::init);
    let (reader, count) = counting_reader(true);
    let hidden = Arc::new(AtomicBool::new(false));
    let notes = Notes {
        hidden: hidden.clone(),
        ..Default::default()
    };
    let panel = DictationPanel::with_adapters(&state, reader, move || Box::new(notes.clone()));
    let open = |cx: &mut TestAppContext| cx.update(|cx| panel.open(cx));
    let first = open(cx).unwrap();
    cx.run_until_parked();
    assert!(open(cx).is_none());
    assert!(!fakes.monitor.emit(HotkeyAction::Cancel));
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    assert!(!cx.windows().contains(&first));
    assert_eq!(
        fakes.monitor.calls().last(),
        Some(&HotkeyCall::CancelActive(true))
    );

    let second = open(cx).unwrap();
    assert_ne!(first, second);
    let _visual = review_popup(second, cx);
    cx.simulate_keystrokes(second, "escape");
    assert!(!cx.windows().contains(&second));
    assert_eq!(phase(&fakes, cx), Some(Phase::Listening));

    // Losing the panel at consent must close it without spending the
    // attempt. The same shortcut can still request a fresh chooser.
    let waiting = open(cx).unwrap();
    let _visual = review_popup(waiting, cx);
    hidden.store(true, Ordering::SeqCst);
    cx.executor().advance_clock(Duration::from_millis(250));
    cx.run_until_parked();
    assert!(!cx.windows().contains(&waiting));
    hidden.store(false, Ordering::SeqCst);

    let blocked = open(cx).unwrap();
    let mut visual = review_popup(blocked, cx);
    cover_with_dialog(blocked, &mut visual, cx);

    let third = open(cx).unwrap();
    assert!(fakes.monitor.emit(HotkeyAction::Toggle));
    cx.run_until_parked();
    assert!(!cx.windows().contains(&third));
    assert!(open(cx).is_none());
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

fn wait_for_terms(visual: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        visual.run_until_parked();
        let frame = labels(visual);
        assert!(!frame.contains("Use BroScribe"));
        if frame.contains("Terms from the selection · BroScribe · API") {
            break;
        }
        assert!(Instant::now() < deadline, "missing spelling preview");
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn review_popup(handle: gpui::AnyWindowHandle, cx: &mut TestAppContext) -> VisualTestContext {
    let mut visual = VisualTestContext::from_window(handle, cx);
    focus_harness::resize(&mut visual, 540., 500.);
    visual.update(|window, _| {
        window.activate_a11y_for_tests();
        window.activate_window();
    });
    visual.run_until_parked();
    dialog_gate::draw(&mut visual);
    review(&mut visual);

    visual
}

fn recording_popup(fakes: &DictationFakes, cx: &mut TestAppContext) -> VisualTestContext {
    use crate::views::dictation::popup::DictationPopup;
    let controller = fakes.controller.clone();
    let window = cx.add_window(|window, cx| {
        let view = cx.new(|cx| DictationPopup::new(controller, false, window, cx));
        gpui::component::Root::new(view, window, cx)
    });
    let mut popup = VisualTestContext::from_window(window.into(), cx);
    popup.update(|window, _| window.activate_a11y_for_tests());
    dialog_gate::draw(&mut popup);
    popup
}

#[gpui::test]
fn recording_popup_offers_only_the_current_shortcuts_unused_request(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    cx.executor().allow_parking();
    let active = Arc::new(Mutex::new(None));
    let (state, fakes) = visual_setup(cx, dir.path(), active.clone(), Default::default());
    cx.update(crate::ui::theme::init);
    let (reader, count) = counting_reader(true);
    let panel = DictationPanel::with_adapters(&state, reader, || Box::new(Notes::default()));
    fakes.controller.update(cx, |ctl, _| {
        assert!(!ctl.has_preview_panel());
        assert_ne!(ctl.permissions.accessibility, PermissionState::Allowed);
        ctl.preview = Some(Rc::new(panel));
    });
    // Grant access in System Settings and return directly to the editor.
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Allowed;
    begin(&fakes, &active, cx);
    let serial = fakes
        .controller
        .read_with(cx, |ctl, _| ctl.session().unwrap().serial);
    let mut popup = recording_popup(&fakes, cx);
    let terms = "Choose on-screen text for this dictation";
    assert!(labels(&mut popup).contains(terms));
    for enabled in [false, true] {
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.visual_context.dictation = enabled;
            state.set_config(config, cx);
        });
        cx.run_until_parked();
        dialog_gate::draw(&mut popup);
        assert_eq!(labels(&mut popup).contains(terms), enabled);
    }
    let initial = cx.windows();
    crate::test_support::click_id(&mut popup, "dictation-popup-terms");
    let handle = cx
        .windows()
        .into_iter()
        .find(|w| !initial.contains(w))
        .unwrap();
    let mut visual = review_popup(handle, cx);
    dialog_gate::draw(&mut popup);
    assert!(!labels(&mut popup).contains(terms));
    assert_eq!(count.load(Ordering::SeqCst), 0);
    dialog_gate::click(&mut visual, "visual-change", Role::Button);
    wait_for_terms(&mut visual);
    cx.simulate_keystrokes(handle, "escape");
    cx.run_until_parked();
    assert!(!cx.windows().contains(&handle));
    dialog_gate::draw(&mut popup);
    assert!(!labels(&mut popup).contains(terms));

    assert!(fakes.monitor.emit(HotkeyAction::Cancel));
    cx.run_until_parked();
    begin(&fakes, &active, cx);
    let fresh = cx.windows();
    cx.update(|cx| DictationController::open_preview(&fakes.controller, serial, cx));
    assert_eq!(cx.windows().len(), fresh.len());
    dialog_gate::draw(&mut popup);
    assert!(labels(&mut popup).contains(terms));

    // A revocation after paint must retire this request without a read.
    fakes.privacy.permissions.lock().unwrap().accessibility = PermissionState::Denied;
    crate::test_support::click_id(&mut popup, "dictation-popup-terms");
    dialog_gate::draw(&mut popup);
    assert!(!labels(&mut popup).contains(terms));
    assert_eq!(cx.windows().len(), fresh.len());
    assert_eq!(phase(&fakes, cx), Some(Phase::Listening));
    assert!(fakes.controller.read_with(cx, |ctl, _| {
        ctl.session().unwrap().visual_capture().is_none()
    }));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

fn cover_with_dialog(
    handle: gpui::AnyWindowHandle,
    visual: &mut VisualTestContext,
    cx: &mut TestAppContext,
) {
    use gpui::component::WindowExt as _;

    // Neither the native window stack nor the editor changed. Let GPUI
    // process the modal's notification before drawing its backdrop.
    visual.update(|window, cx| {
        window.open_dialog(cx, |dialog, _, _| dialog.title("Example dialog"));
        assert!(window.has_active_dialog(cx));
    });
    if cx.windows().contains(&handle) {
        visual.update(|window, cx| window.draw(cx).clear(cx));
    }
    cx.run_until_parked();
    assert!(
        !cx.windows().contains(&handle),
        "blocked controls stayed live"
    );
}

enum EndPreview {
    Escape,
    Revoke,
    LostEditor,
    LostPanel,
    LostIndicator,
    CoveredWhileIdle,
    CoveredByDialog,
    FailedRead,
}

#[gpui::test]
fn popup_closes_after_one_authorized_preview(cx: &mut TestAppContext) {
    check_dismissal(cx, EndPreview::Escape);
}

#[gpui::test]
fn popup_replaces_allow_with_revoke_after_consent(cx: &mut TestAppContext) {
    check_dismissal(cx, EndPreview::Revoke);
}

fn stop_popup(visual: &mut VisualTestContext) {
    // Both Cancel and Revoke destroy the window before another draw.
    let stop = dialog_gate::center(visual, "visual-stop", Role::Button);
    visual.simulate_click(stop, gpui::Modifiers::none());
}

#[gpui::test]
fn popup_closes_on_a_silent_document_change_while_idle(cx: &mut TestAppContext) {
    check_dismissal(cx, EndPreview::LostEditor);
}

#[gpui::test]
fn popup_closes_when_native_panel_is_lost_despite_visible_layout(cx: &mut TestAppContext) {
    check_dismissal(cx, EndPreview::LostPanel);
}

#[gpui::test]
fn popup_requires_an_accessible_indicator_before_and_after_reading(cx: &mut TestAppContext) {
    check_dismissal(cx, EndPreview::LostIndicator);
}

#[gpui::test]
fn popup_revokes_when_covered_after_terms_appear_without_another_draw(cx: &mut TestAppContext) {
    check_dismissal(cx, EndPreview::CoveredWhileIdle);
}

#[gpui::test]
fn popup_revokes_when_a_dialog_blocks_the_controls_inside_its_window(cx: &mut TestAppContext) {
    check_dismissal(cx, EndPreview::CoveredByDialog);
}

#[gpui::test]
fn popup_closes_on_failed_read_during_draw(cx: &mut TestAppContext) {
    check_dismissal(cx, EndPreview::FailedRead);
}

fn check_dismissal(cx: &mut TestAppContext, end: EndPreview) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes, active) = listening(cx, dir.path(), Default::default());
    cx.update(crate::ui::theme::init);
    let (reader, count) = counting_reader(!matches!(end, EndPreview::FailedRead));
    let changed = Arc::new(AtomicBool::new(false));
    let hidden = Arc::new(AtomicBool::new(false));
    let covered = Arc::new(AtomicBool::new(false));
    let inaccessible = Arc::new(AtomicBool::new(false));
    let notes = Notes {
        hidden: hidden.clone(),
        covered: covered.clone(),
        inaccessible: inaccessible.clone(),
        changed: changed.clone(),
    };
    let panel = DictationPanel::with_adapters(&state, reader, move || Box::new(notes.clone()));
    let open = |cx: &mut TestAppContext| cx.update(|cx| panel.open(cx));
    if matches!(end, EndPreview::LostIndicator) {
        // The layout and the editor still look good.
        // Missing native controls must still block Allow without spending
        // the one attempt for this shortcut.
        inaccessible.store(true, Ordering::SeqCst);
        let handle = open(cx).unwrap();
        let mut visual = review_popup(handle, cx);
        let allow = dialog_gate::center(&mut visual, "visual-change", Role::Button);
        visual.simulate_click(allow, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(!cx.windows().contains(&handle));
        assert_eq!(count.load(Ordering::SeqCst), 0);
        inaccessible.store(false, Ordering::SeqCst);
    }
    if matches!(end, EndPreview::Revoke) {
        let handle = open(cx).unwrap();
        let mut visual = review_popup(handle, cx);
        let tree = visual.update(a11y_tree::draw_and_read);
        for (id, label) in [("visual-stop", "Cancel"), ("visual-change", "Allow access")] {
            let button = tree.assert_button_label(id, label);
            assert!(button.actions.iter().any(|a| a == "Click"));
        }
        stop_popup(&mut visual);
        cx.run_until_parked();
        assert!(!cx.windows().contains(&handle));
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }
    let handle = open(cx).unwrap();
    let mut visual = review_popup(handle, cx);
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let allow = dialog_gate::center(&mut visual, "visual-change", Role::Button);
    visual.simulate_click(allow, gpui::Modifiers::none());
    if !matches!(end, EndPreview::FailedRead) {
        wait_for_terms(&mut visual);
        if matches!(end, EndPreview::Escape) {
            cx.simulate_keystrokes(handle, "escape");
        } else if matches!(end, EndPreview::Revoke) {
            let tree = visual.update(a11y_tree::draw_and_read);
            assert!(tree.all("visual-change").is_empty());
            let button = tree.assert_button_label("visual-stop", "Revoke access");
            assert!(button.actions.iter().any(|a| a == "Click"));
            stop_popup(&mut visual);
        } else if matches!(end, EndPreview::CoveredByDialog) {
            cover_with_dialog(handle, &mut visual, cx);
        } else if matches!(end, EndPreview::LostIndicator) {
            inaccessible.store(true, Ordering::SeqCst);
            cx.executor().advance_clock(Duration::from_millis(250));
            cx.run_until_parked();
            assert!(!cx.windows().contains(&handle));
            inaccessible.store(false, Ordering::SeqCst);
        } else if matches!(end, EndPreview::CoveredWhileIdle) {
            // GPUI and AppKit still consider the window visible. Only the
            // stack check can see the new click-through obstruction.
            cx.executor().advance_clock(Duration::from_millis(250));
            cx.run_until_parked();
            assert!(cx.windows().contains(&handle));
            covered.store(true, Ordering::SeqCst);
            cx.executor().advance_clock(Duration::from_millis(250));
            cx.run_until_parked();
            assert!(
                !cx.windows().contains(&handle),
                "covered panel kept the terms"
            );
            covered.store(false, Ordering::SeqCst);
        } else if matches!(end, EndPreview::LostEditor) {
            // A different file in the same field, with no AX event,
            // obstruction or draw. Only the worker can detect this.
            changed.store(true, Ordering::SeqCst);
            cx.executor().advance_clock(Duration::from_millis(250));
            cx.run_until_parked();
            assert!(!cx.windows().contains(&handle));
        } else {
            hidden.store(true, Ordering::SeqCst);
            visual.update(|window, cx| window.draw(cx).clear(cx));
        }
    }
    let deadline = Instant::now() + Duration::from_secs(4);
    while cx.windows().contains(&handle) {
        cx.run_until_parked();
        assert!(Instant::now() < deadline, "empty popup retained keyboard");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(open(cx).is_none());
    assert_eq!(count.load(Ordering::SeqCst), 1);
    assert_eq!(phase(&fakes, cx), Some(Phase::Listening));
    assert!(fakes.monitor.emit(HotkeyAction::Cancel));
    cx.run_until_parked();
    begin(&fakes, &active, cx);
    changed.store(false, Ordering::SeqCst);
    hidden.store(false, Ordering::SeqCst);
    let fresh = open(cx).unwrap();
    let _visual = review_popup(fresh, cx);
    cx.simulate_keystrokes(fresh, "escape");
    assert!(!cx.windows().contains(&fresh));
    assert_eq!(count.load(Ordering::SeqCst), 1);
}

#[gpui::test]
fn spelling_copies_only_on_request_and_keeps_the_saved_original(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::Copy);
}

#[gpui::test]
fn dismissing_a_proposal_never_delivers(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::Escape);
}

#[gpui::test]
fn closing_review_from_the_dictation_popup_keeps_the_saved_result(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::Close);
}

#[gpui::test]
fn idle_spelling_proposal_expires_without_delivery(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::Timeout);
}

#[gpui::test]
fn changed_document_prevents_copy_when_accepting_a_proposal(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::Changed);
}

#[gpui::test]
fn unconfirmed_speech_copies_the_original_without_pasting(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::Unconfirmed);
}

#[gpui::test]
fn unrelated_words_are_copied_without_pasting(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::Unrelated);
}

#[gpui::test]
fn recording_limit_preserves_copy_only(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::Limit);
}

#[gpui::test]
fn recording_limit_preserves_copy_only_even_if_processing_is_dropped(cx: &mut TestAppContext) {
    spelling_review(cx, ReviewEnd::LimitWithoutProcessing);
}

#[gpui::test]
fn keyboard_escape_after_opting_in_restores_ordinary_dictation_before_stop(
    cx: &mut TestAppContext,
) {
    spelling_review(cx, ReviewEnd::Withdraw);
}

enum ReviewEnd {
    Withdraw,
    Limit,
    LimitWithoutProcessing,
    Copy,
    Escape,
    Close,
    Timeout,
    Changed,
    Unconfirmed,
    Unrelated,
}

fn spelling_review(cx: &mut TestAppContext, end: ReviewEnd) {
    let dir = tempfile::tempdir().unwrap();
    let (state, fakes, active) = listening(cx, dir.path(), Default::default());
    cx.update(crate::ui::theme::init);
    let (reader, count) = counting_reader(true);
    let notes = Notes::default();
    let changed = notes.changed.clone();
    let panel = DictationPanel::with_adapters(&state, reader, move || Box::new(notes.clone()));
    let handle = cx.update(|cx| panel.open(cx)).unwrap();
    let mut visual = review_popup(handle, cx);
    let click = |visual: &mut VisualTestContext, id: &'static str| {
        let point = dialog_gate::center(visual, id, Role::Button);
        visual.simulate_click(point, gpui::Modifiers::none());
    };
    click(&mut visual, "visual-change");
    wait_for_terms(&mut visual);
    let withdraw = matches!(end, ReviewEnd::Withdraw);
    if withdraw {
        assert!(kit::tab_to(&mut visual, "Review when I stop"));
        focus_harness::press(&mut visual, "enter");
        dialog_gate::draw(&mut visual);
        assert!(labels(&mut visual).contains("Review on"));
        cx.simulate_keystrokes(handle, "escape");
        cx.run_until_parked();
        assert!(!cx.windows().contains(&handle));
    } else {
        click(&mut visual, "visual-spelling");
        dialog_gate::draw(&mut visual);
        assert!(labels(&mut visual).contains("Review on"));
    }
    let automatic = matches!(end, ReviewEnd::Limit | ReviewEnd::LimitWithoutProcessing);
    if !automatic {
        assert!(fakes.monitor.emit(HotkeyAction::Toggle));
        cx.run_until_parked();
        assert_eq!(
            commands(&fakes),
            [LinkCommand::Finish {
                check_speech: !withdraw
            }]
        );
    }
    let id = active.lock().unwrap().take().unwrap();
    if !matches!(end, ReviewEnd::LimitWithoutProcessing) {
        send(
            &fakes,
            LinkEvent::Dictation(DictationEvent::Processing {
                dictation_id: id.clone(),
            }),
            cx,
        );
    }
    let popup = matches!(end, ReviewEnd::Close).then(|| {
        let mut popup = recording_popup(&fakes, cx);
        let before = labels(&mut popup);
        assert!(before.contains("Writing…") && before.contains("Cancel dictation"));
        popup
    });
    let text = if matches!(end, ReviewEnd::Unrelated) {
        "Take notes."
    } else {
        "Use bro scribe."
    };
    let mut saved = crate::test_support::recent_entry(text, Some("Example Notes"), None);
    saved.stage = Some(broscribe_core::dictation::DictationStage::Finished);
    saved.id = id.clone();
    let store = DictationStore::new(dir.path());
    let saved = store
        .append(saved, None, chrono::Local::now().fixed_offset())
        .unwrap();
    send(
        &fakes,
        LinkEvent::Dictation(DictationEvent::Completed {
            speech_detected: !automatic && !matches!(end, ReviewEnd::Unconfirmed),
            dictation_id: id.clone(),
            entry: Box::new(saved),
        }),
        cx,
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    if matches!(
        end,
        ReviewEnd::Copy
            | ReviewEnd::Escape
            | ReviewEnd::Close
            | ReviewEnd::Timeout
            | ReviewEnd::Changed
    ) {
        while !labels(&mut visual).contains("“bro scribe” becomes “BroScribe”") {
            assert!(Instant::now() < deadline, "no spelling proposal");
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(fakes.output.take_deliveries().is_empty());
        match end {
            ReviewEnd::Timeout => cx.executor().advance_clock(Duration::from_secs(61)),
            ReviewEnd::Escape => cx.simulate_keystrokes(handle, "escape"),
            ReviewEnd::Close => {
                let mut popup = popup.unwrap();
                dialog_gate::draw(&mut popup);
                let after = labels(&mut popup);
                assert!(
                    after.contains("Review spelling") && after.contains("Close spelling review")
                );
                assert!(!after.contains("Writing…") && !after.contains("Cancel dictation"));
                crate::test_support::click_id(&mut popup, "dictation-popup-cancel");
                assert!(commands(&fakes).is_empty());
            }
            _ => {
                let button = dialog_gate::center(&mut visual, "visual-spelling", Role::Button);
                changed.store(matches!(end, ReviewEnd::Changed), Ordering::SeqCst);
                visual.simulate_click(button, gpui::Modifiers::none());
                assert!(fakes.output.take_deliveries().is_empty());
                cx.executor().advance_clock(Duration::from_millis(250));
            }
        }
    }
    while cx.windows().contains(&handle) {
        cx.run_until_parked();
        assert!(Instant::now() < deadline, "review still open");
        std::thread::sleep(Duration::from_millis(1));
    }
    cx.run_until_parked();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let deliveries = fakes.output.take_deliveries();
    match end {
        ReviewEnd::Copy => {
            assert_eq!(deliveries.len(), 1);
            let d = &deliveries[0];
            assert_eq!(d.text, "Use BroScribe.");
            assert!(!d.options.keep_clipboard);
            assert!(!d.options.paste && !d.options.press_enter && !d.options.trailing_space);
        }
        ReviewEnd::Escape | ReviewEnd::Close | ReviewEnd::Timeout | ReviewEnd::Changed => {
            assert!(deliveries.is_empty());
            assert_eq!(phase(&fakes, cx), Some(Phase::Done(Done::Saved)));
        }
        _ => {
            assert_eq!(deliveries.len(), 1);
            assert_eq!(deliveries[0].text, text);
            assert_eq!(deliveries[0].options.paste, withdraw);
            assert!(!deliveries[0].options.press_enter);
        }
    }
    assert!(
        fakes
            .controller
            .read_with(cx, |c, _| c.fresh() == Some(&id))
    );
    assert_eq!(store.get(&id).unwrap().unwrap().text, text);
}
