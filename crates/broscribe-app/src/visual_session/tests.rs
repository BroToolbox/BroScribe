use super::*;
use crate::ui::kit::{dialog_gate, focus_harness};
use broscribe_core::config::VisualContextRequests;
use broscribe_platform::{
    fakes::FakeLocalTextReader,
    visual_context::{Method, Observation, Region, Request, Target},
};
use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext, WindowVisibility};
use std::time::{Duration, Instant};

fn selection() -> Scope {
    Scope {
        session: "synthetic-session".into(),
        profile: "synthetic-profile".into(),
        purpose: Purpose::Meeting,
        allow_local_ocr: true,
        target: Target {
            app_id: "Example.Slides".into(),
            pid: 73,
            window_id: 17,
            incarnation: 2,
            width: 800,
            height: 600,
            region: Some(Region {
                x: 20,
                y: 30,
                width: 400,
                height: 300,
            }),
        },
    }
}

fn live(scope: &Scope) -> Live<'_> {
    static ENABLED: VisualContextRequests = VisualContextRequests {
        dictation: true,
        meetings: true,
        excluded_apps: std::collections::BTreeSet::new(),
    };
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
    let reader = ContextReader::new(FakeLocalTextReader {
        inspect: |request: &Request, _: Method| {
            Some(Observation {
                target: request.scope().target.clone(),
                unobscured: true,
                permitted: true,
                isolated: true,
                protected: false,
            })
        },
        read: |_: &Request, _: Method| Some("Example text".into()),
    })
    .unwrap();
    focus_harness::root_window(cx, 520., 420., |window, cx| {
        cx.new(|cx| VisualSession::new(reader, window, cx))
    })
}

fn offer(
    view: &Entity<VisualSession>,
    scope: &Scope,
    visual: &mut VisualTestContext,
) -> FocusHandle {
    let handle = visual.update(|window, cx| {
        view.update(cx, |this, cx| {
            assert!(this.offer(
                scope,
                Live {
                    indicator: None,
                    ..live(scope)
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
            Preview::Ready(Method::Accessibility, "Example text") => true,
            _ => panic!("missing local preview"),
        })
    }) {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[gpui::test]
fn keyboard_consent_pause_and_revoke_show_the_exact_selection(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let scope = selection();
    let cancel = offer(&view, &scope, visual);
    assert_inactive(&view, live(&scope), visual);
    visual.update(|window, cx| {
        assert!(cancel.is_focused(window));
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        let labels: Vec<_> = tree.nodes.iter().map(|n| n.name.as_str()).collect();
        assert!(labels.contains(
            &"Example.Slides · Window 17 · Area 400 by 300 px at (20, 30) from the top left"
        ));
        assert!(labels.contains(&i18n::t(Key::VisualMeeting, cx)));
        assert!(labels.contains(&i18n::t(Key::VisualOcr, cx)));
        assert!(labels.iter().all(|s| !s.contains("synthetic-")));
    });
    assert!(kit::tab_to(visual, "Allow access"));
    focus_harness::press(visual, "enter");
    dialog_gate::draw(visual);
    assert!(!view.read_with(visual, |v, _| v.started));
    expect_text(&view, &scope, visual);
    assert!(kit::tab_to(visual, "Pause access"));
    focus_harness::press(visual, "enter");
    dialog_gate::draw(visual);
    assert_inactive(&view, live(&scope), visual);
    // The second press of a double click on Review may land on the newly
    // rendered Allow button, with a perfectly current callback.
    let position = dialog_gate::center(visual, "visual-change", Role::Button);
    dialog_gate::click(visual, "visual-change", Role::Button);
    let modifiers = gpui::Modifiers::none();
    use gpui::MouseButton::{Left, Right};
    // macOS may report a Control-modified release as a single right click.
    for (button, click_count) in [(Left, 2), (Right, 1), (Left, 1)] {
        visual.simulate_event(gpui::MouseDownEvent {
            button: Left,
            position,
            modifiers,
            click_count: 2,
            first_mouse: false,
        });
        visual.simulate_event(gpui::MouseUpEvent {
            button,
            position,
            modifiers,
            click_count,
        });
        dialog_gate::draw(visual);
        assert_inactive(&view, live(&scope), visual);
    }
    dialog_gate::click(visual, "visual-change", Role::Button);
    expect_text(&view, &scope, visual);
    dialog_gate::click(visual, "visual-stop", Role::Button);
    assert_inactive(&view, live(&scope), visual);
}

#[gpui::test]
fn stale_actions_and_changed_evidence_cannot_reauthorize_a_selection(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let mut scope = selection();
    scope.purpose = Purpose::Dictation;
    scope.target.region = None;
    scope.allow_local_ocr = false;
    visual.update(|window, cx| {
        view.update(cx, |v, cx| {
            assert!(!v.offer(
                &scope,
                Live {
                    excluded: true,
                    ..live(&scope)
                },
                window,
                cx
            ));
            assert!(v.panel.is_none());
        })
    });
    let stale = offer(&view, &scope, visual);
    let position = dialog_gate::center(visual, "visual-stop", Role::Button);
    let modifiers = gpui::Modifiers::none();
    let button = gpui::MouseButton::Left;
    visual.simulate_mouse_down(position, button, modifiers);
    visual.update(|window, cx| {
        view.update(cx, |v, cx| {
            assert!(v.offer(&scope, live(&scope), window, cx))
        });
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
    assert_inactive(&view, live(&scope), visual);
    for invalid in [
        Live {
            current: None,
            ..live(&scope)
        },
        Live {
            indicator: None,
            ..live(&scope)
        },
    ] {
        offer(&view, &scope, visual);
        dialog_gate::click(visual, "visual-change", Role::Button);
        assert_inactive(&view, invalid, visual);
        assert_inactive(&view, live(&scope), visual);
    }
}

#[gpui::test]
fn cancel_shortcuts_return_focus_to_the_opener(cx: &mut TestAppContext) {
    cx.update(|cx| cx.bind_keys(crate::menu::key_bindings(cx)));
    let (view, visual) = controls(cx);
    let scope = selection();
    assert!(kit::tab_to(visual, focus_harness::OUTSIDE));
    let opener = visual.update(|window, cx| window.focused(cx).unwrap());
    for key in ["secondary-.", "escape"] {
        offer(&view, &scope, visual);
        dialog_gate::click(visual, "visual-change", Role::Button);
        expect_text(&view, &scope, visual);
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
    let scope = selection();
    let presented = offer(&view, &scope, visual);
    visual.update(|window, cx| {
        view.update(cx, |v, cx| {
            v.advance(&presented, window, cx);
            assert!(matches!(
                v.poll(
                    Live {
                        indicator: None,
                        ..live(&scope)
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
    expect_text(&view, &scope, visual);
}

#[gpui::test]
fn losing_the_indicator_ends_access_even_if_it_returns(cx: &mut TestAppContext) {
    let (view, visual) = controls(cx);
    let scope = selection();
    visual.simulate_scale_factor_change(1.5);
    for loss in ["minimize", "clip", "close"] {
        offer(&view, &scope, visual);
        dialog_gate::click(visual, "visual-change", Role::Button);
        expect_text(&view, &scope, visual);
        match loss {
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
