//! The Live view (P10-U1): the recording panel drawn in the main window.

#[cfg(test)]
mod cases {
    use super::super::*;
    use crate::ui::a11y_tree;
    use gpui::Focusable as _;
    use gpui::VisualTestContext;
    use gpui::component::WindowExt as _;

    /// An invented upcoming event, starting in an hour.
    fn upcoming_calendar() -> Value {
        let start = chrono::Utc::now() + chrono::Duration::hours(1);
        let end = start + chrono::Duration::minutes(30);
        json!({
            "read_at": chrono::Utc::now(),
            "sources": [],
            "events": [{
                "event_id": "synthetic-event",
                "title": "Orbit sync",
                "start": start,
                "end": end,
                "join_links": [],
                "app": "Teams",
                "meeting_app_detected": false,
                "attendees": [
                    { "name": "Ana Example", "email": null, "is_self": false, "person_id": null },
                    { "name": "Ben Sample", "email": null, "is_self": false, "person_id": null },
                    { "name": "Me", "email": null, "is_self": true, "person_id": null }
                ],
                "policy": null,
                "policy_overridden": false,
                "policy_applies": false,
                "effective_policy": null,
                "policy_label": ""
            }]
        })
    }

    fn no_events() -> Value {
        json!({ "read_at": chrono::Utc::now(), "sources": [], "events": [] })
    }

    fn idle() -> Event {
        daemon_state(None, json!([]), json!([]))
    }

    /// The Live view as the main window hosts it, shown as the route. The
    /// harness's plain panel window closes first.
    fn live<'a>(
        h: &Harness,
        cx: &'a mut TestAppContext,
        width: f32,
    ) -> (Entity<RecordingPanel>, &'a mut VisualTestContext) {
        h.window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        let (daemon, notifications, state, starter) = (
            h.daemon.clone(),
            h.notifications.clone(),
            h.state.clone(),
            h.starter.clone(),
        );
        let (panel, visual) = crate::ui::kit::root_window(cx, width, 820., |window, cx| {
            cx.new(|cx| RecordingPanel::embedded(daemon, notifications, state, starter, window, cx))
        });
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.present_live(true, window, cx))
        });
        visual.run_until_parked();
        (panel, visual)
    }

    /// Where `id` was drawn: a test-support node, or a debug selector.
    fn bounds(visual: &mut VisualTestContext, id: &'static str) -> gpui::Bounds<gpui::Pixels> {
        let node = visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            gpui::base::test_support::snapshots(window)
                .iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == id)
                })
                .map(|node| node.bounds())
        });
        node.or_else(|| visual.debug_bounds(id))
            .unwrap_or_else(|| panic!("missing {id}"))
    }

    fn click(visual: &mut VisualTestContext, id: &'static str) {
        let at = bounds(visual, id).center();
        visual.simulate_click(at, gpui::Modifiers::none());
        visual.run_until_parked();
    }

    /// Presses Enter on the control with this name.
    fn enter(visual: &mut VisualTestContext, label: &str) {
        assert!(crate::ui::kit::tab_to(visual, label));
        // A button acts when the key is released.
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        visual.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
        visual.run_until_parked();
    }

    fn text(visual: &mut VisualTestContext, id: &'static str) -> String {
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.read(tree.find(id)).1.to_owned()
        })
    }

    /// Whether `id` is in the accessibility tree or was drawn this frame.
    fn shown(visual: &mut VisualTestContext, id: &'static str) -> bool {
        visual.update(|window, cx| !a11y_tree::draw_and_read(window, cx).all(id).is_empty())
            || visual.debug_bounds(id).is_some()
    }

    #[gpui::test]
    fn live_idle_without_an_event_offers_start_and_no_placeholder_card(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::CalendarUpcoming { .. } => Ok(no_events()),
            _ => Ok(json!({})),
        });
        h.event(cx, idle());
        let (_, visual) = live(&h, cx, 1200.);
        assert_eq!(text(visual, "visor-state"), "Ready to record");
        assert!(shown(visual, "live-start"));
        assert!(!shown(visual, "live-next-event"));
        assert!(!shown(visual, "live-floating-controls"));
        assert_eq!(
            text(visual, "live-privacy"),
            "Audio stays on this computer. The live transcript is a draft; the final version is made when you stop."
        );
        assert!(h.agent.calls().iter().any(|call| matches!(
            call,
            Call::CalendarUpcoming {
                limit: 1,
                include_active: true,
                ..
            }
        )));
        click(visual, "live-start");
        assert!(matches!(
            h.agent.calls().last(),
            Some(Call::RecordStart(params)) if params.title.is_none() && params.language.is_none()
        ));
    }

    #[gpui::test]
    fn live_idle_with_an_event_seeds_the_title_and_records_it(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::CalendarUpcoming { .. } => Ok(upcoming_calendar()),
            _ => Ok(json!({})),
        });
        h.event(cx, idle());
        let (panel, visual) = live(&h, cx, 1200.);
        assert_eq!(text(visual, "live-next-title"), "Orbit sync");
        let line = text(visual, "live-next-line");
        assert!(line.contains("30 min"), "{line}");
        assert!(line.contains("Ana Example, Ben Sample"), "{line}");
        assert!(!line.contains("Me,"), "{line}");
        assert!(line.ends_with("Teams"), "{line}");
        assert!(text(visual, "live-header-caption").starts_with("Starts at "));
        let title = visual.update(|_, cx| {
            panel
                .read(cx)
                .live
                .as_ref()
                .map(|live| live.title_draft(cx))
        });
        assert_eq!(title.as_deref(), Some("Orbit sync"));
        click(visual, "live-record-this");
        assert!(matches!(
            h.agent.calls().last(),
            Some(Call::RecordStart(params)) if params.title_detected && params.title.as_deref() == Some("Orbit sync")
        ));
    }

    #[gpui::test]
    fn live_active_shows_controls_transcript_rail_and_sends_notes(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (panel, visual) = live(&h, cx, 1200.);
        for id in [
            "live-floating-controls",
            "live-compact",
            "panel-bookmark",
            "panel-pause",
            "panel-stop",
            "live-transcript",
            "live-rail",
            "live-bookmarks-empty",
            "live-add-note",
            "compact-meter-me",
            "compact-meter-others",
        ] {
            assert!(shown(visual, id), "{id}");
        }
        assert_eq!(text(visual, "visor-state"), "Recording");
        assert!(!shown(visual, "live-people-strip"));
        // Freeze the elapsed clock so "Note at MM:SS" cannot tick between Tab laps.
        h.daemon
            .update(visual, |daemon, _| daemon.panel.elapsed_anchor = None);
        crate::ui::kit::assert_tab_region(
            visual,
            "Live view while recording",
            "live-page",
            &["Bookmark", "Pause", "Stop and save", "Add note", "Discard"],
        );

        // Bookmark marks the moment without taking the note's text.
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.drafts.note.update(cx, |input, cx| {
                    input.set_value("Synthetic idea", window, cx)
                })
            })
        });
        click(visual, "panel-bookmark");
        assert!(matches!(
            h.agent.calls().last(),
            Some(Call::RecordBookmark { session_id, label: None }) if session_id == "s1"
        ));
        click(visual, "live-add-note");
        assert!(matches!(
            h.agent.calls().last(),
            Some(Call::RecordNote { session_id, text }) if session_id == "s1" && text == "Synthetic idea"
        ));

        // A bookmark appears in the rail.
        let mark = json!({"number": 1, "at_s": 2., "kind": "bookmark", "text": "Synthetic moment"});
        h.event(visual, recording_with_marks("s1", json!([mark])));
        assert!(!shown(visual, "live-bookmarks-empty"));
        assert!(text(visual, "live-bookmark-list").contains("Bookmarks"));

        // Narrow: the rail hides and the people move under the transcript.
        visual.simulate_resize(gpui::size(gpui::px(880.), gpui::px(820.)));
        visual.run_until_parked();
        assert!(!shown(visual, "live-rail"));
        assert!(shown(visual, "live-people-strip"));

        // Discard asks first: nothing is sent until it is confirmed.
        click(visual, "live-discard");
        assert!(visual.update(|window, cx| window.has_active_dialog(cx)));
        assert!(
            !h.agent
                .calls()
                .iter()
                .any(|call| matches!(call, Call::RecordDiscard { .. }))
        );
        visual.update(|window, cx| {
            window.close_dialog(cx);
            panel.update(cx, |panel, cx| panel.cancel_discard(cx));
        });
        visual.run_until_parked();

        // Stop and save goes to the session shown; the view stays.
        click(visual, "panel-stop");
        assert!(matches!(
            h.agent.calls().last(),
            Some(Call::RecordStop { session_id }) if session_id == "s1"
        ));
    }

    #[gpui::test]
    fn a_live_bookmark_shows_its_line_until_that_line_is_dropped(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (panel, visual) = live(&h, cx, 1200.);
        let speak = |visual: &mut VisualTestContext, seconds: std::ops::Range<usize>| {
            h.daemon.update(visual, |daemon, cx| {
                for second in seconds {
                    let id = format!("mic-{}", second * 16_000);
                    daemon.received(live_event(live_turn(&id, 1, "preview", json!({}))), cx);
                }
            });
            visual.run_until_parked();
        };
        speak(visual, 0..60);
        let mark = json!({"number": 1, "at_s": 2., "kind": "bookmark", "text": "Synthetic moment"});
        h.event(visual, recording_with_marks("s1", json!([mark])));

        let go = |visual: &mut VisualTestContext| enter(visual, "Bookmark at 2 seconds");
        go(visual);
        speak(visual, 60..80);
        visual.update(|window, cx| {
            let panel = panel.read(cx);
            assert_eq!(panel.transcript_selected, Some(RowKey::Mark(1)));
            assert!(!panel.transcript.is_following_tail());
            assert!(panel.transcript.logical_scroll_top().item_ix < 5);
            assert!(panel.transcript_focus.is_focused(window));
        });

        // At the end too, it stays until the latest line is asked for.
        visual.simulate_keystrokes("end");
        let newest = json!({"number": 2, "at_s": 80., "kind": "bookmark", "text": "Newest"});
        h.event(visual, recording_with_marks("s1", json!([mark, newest])));
        click(visual, "live-bookmark-2");
        let top = |visual: &mut VisualTestContext| {
            panel.read_with(visual, |panel, _| {
                panel.transcript.logical_scroll_top().item_ix
            })
        };
        let stays = top(visual);
        speak(visual, 81..90);
        assert_eq!(top(visual), stays);
        // Back at the end in any way, it follows again.
        let list = panel.read_with(visual, |panel, _| panel.transcript.clone());
        for (way, seconds) in [90..95, 95..100, 100..105, 105..120]
            .into_iter()
            .enumerate()
        {
            match way {
                0 => visual.simulate_keystrokes("pagedown pagedown pagedown pagedown"),
                1 => crate::ui::kit::wheel_to_edge(visual, &list, true),
                2 => {
                    // Straight after the jump, without a new line.
                    click(visual, "live-bookmark-2");
                    visual.simulate_keystrokes(&["down"; 20].join(" "));
                }
                _ => {
                    let bar = list.viewport_bounds();
                    let end = gpui::point(bar.right() - px(7.), bar.bottom() - px(2.));
                    visual.simulate_mouse_move(end, None, gpui::Modifiers::none());
                    visual.simulate_click(end, gpui::Modifiers::none());
                }
            }
            crate::ui::kit::dialog_gate::draw(visual);
            assert!(list.is_following_tail(), "{way}");
            // From there, or from the start for the track, back to the mark.
            if way == 2 {
                go(visual);
            } else {
                click(visual, "live-bookmark-2");
            }
            speak(visual, seconds);
            assert!(!list.is_following_tail(), "{way}");
        }
        go(visual);

        // An open naming picker closes, so the keys reach the transcript.
        visual.simulate_keystrokes("up n");
        assert!(panel.read_with(visual, |panel, _| panel.live_naming.is_some()));
        go(visual);
        let selected = |visual: &mut VisualTestContext| {
            panel.read_with(visual, |panel, _| panel.transcript_selected.clone())
        };
        assert!(panel.read_with(visual, |panel, _| panel.live_naming.is_none()));
        assert_eq!(selected(visual), Some(RowKey::Mark(1)));
        visual.simulate_keystrokes("down");
        let next = RowKey::Turn("mic-48000".into());
        assert_eq!(selected(visual), Some(next));

        // The lines around it are dropped: nothing is left to show.
        visual.simulate_keystrokes("end");
        speak(visual, 120..120 + live_turns_max());
        click(visual, "live-bookmark-1");
        assert!(panel.read_with(visual, |panel, _| panel.transcript.is_following_tail()));
        assert_eq!(
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                tree.nodes[tree.find("live-bookmark-1")].description.clone()
            }),
            "This part is no longer in the live transcript."
        );
    }

    #[gpui::test]
    fn the_end_follows_again_straight_after_a_jump(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (panel, visual) = live(&h, cx, 1200.);
        let speak = |visual: &mut VisualTestContext, seconds: std::ops::Range<usize>| {
            for second in seconds {
                let id = format!("mic-{}", second * 16_000);
                h.event(visual, live_event(live_turn(&id, 1, "preview", json!({}))));
            }
        };
        let mark =
            |number, at_s| json!({"number": number, "at_s": at_s, "kind": "bookmark", "text": ""});
        let marks = json!([mark(1, 0.), mark(2, 45.)]);
        h.event(visual, recording_with_marks("s1", marks));
        let list = panel.read_with(visual, |panel, _| panel.transcript.clone());
        // Everything fits: Down to the last line asks for the latest.
        speak(visual, 1..2);
        click(visual, "live-bookmark-1");
        assert!(!list.is_following_tail());
        visual.simulate_keystrokes("down down down");
        assert!(list.is_following_tail());

        // Less than a page above the end, one Page Down is enough. By keyboard:
        // a key after a click draws everything again.
        speak(visual, 2..60);
        enter(visual, "Bookmark at 45 seconds");
        let below = list.max_offset_for_scrollbar().y + list.scroll_px_offset_for_scrollbar().y;
        let page = list.viewport_bounds().size.height;
        assert!(below > px(1.) && below < page, "{below:?} of {page:?}");
        assert!(!list.is_following_tail());
        visual.simulate_keystrokes("pagedown");
        crate::ui::kit::dialog_gate::draw(visual);
        assert!(list.is_following_tail());
    }

    #[gpui::test]
    fn a_long_live_bookmark_wraps_and_a_short_one_stays_at_the_left(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (panel, visual) = live(&h, cx, 1200.);
        let long = "A long synthetic label ".repeat(20);
        let mark =
            |number, text| json!({"number": number, "at_s": 2., "kind": "bookmark", "text": text});
        let marks = json!([mark(1, "Short"), mark(2, &long)]);
        h.event(visual, recording_with_marks("s1", marks));
        let [short, wide] = ["live-bookmark-1", "live-bookmark-2"].map(|id| bounds(visual, id));
        assert_eq!(short.left(), wide.left());
        assert!(short.size.width < wide.size.width, "{short:?} {wide:?}");
        let rail = bounds(visual, "live-rail");
        assert!(wide.right() <= rail.right(), "{wide:?} {rail:?}");
        let rows = panel.read_with(visual, |panel, _| {
            [0, 1].map(|ix| panel.transcript.bounds_for_item(ix).unwrap())
        });
        assert!(rows[1].size.height > rows[0].size.height, "{rows:?}");
    }

    #[gpui::test]
    fn a_live_bookmark_drawn_for_an_earlier_recording_does_nothing(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (panel, visual) = live(&h, cx, 1200.);
        let mark = json!({"number": 1, "at_s": 2., "kind": "bookmark", "text": ""});
        h.event(visual, recording_with_marks("s1", json!([mark])));
        let position = visual.debug_bounds("live-bookmark-1").unwrap().center();
        visual.simulate_mouse_down(position, gpui::MouseButton::Left, gpui::Modifiers::none());
        visual.update(|window, cx| {
            h.daemon
                .update(cx, |daemon, cx| daemon.received(recording("s2"), cx));
            let up = gpui::MouseUpEvent {
                position,
                click_count: 1,
                ..Default::default()
            };
            window.dispatch_event(gpui::PlatformInput::MouseUp(up), cx);
            assert_eq!(panel.read(cx).transcript_selected, None);
        });
    }

    #[gpui::test]
    fn live_compact_and_floating_controls_switch_the_panel_layout(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeRecordingOverlay;

        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (_, visual) = live(&h, cx, 1200.);
        let overlay: Rc<dyn RecordingOverlay> =
            Rc::new(FakeRecordingOverlay::new(OverlayCapability::Standard));
        let open: Rc<std::cell::RefCell<Option<PanelWindow>>> = Rc::default();
        visual.update(|_, cx| {
            for layout in [PanelLayout::Compact, PanelLayout::Full] {
                let (open, overlay) = (open.clone(), overlay.clone());
                let (daemon, notifications, state, starter) = (
                    h.daemon.clone(),
                    h.notifications.clone(),
                    h.state.clone(),
                    h.starter.clone(),
                );
                let show_in = move |cx: &mut App| {
                    show(
                        &mut open.borrow_mut(),
                        &overlay,
                        PanelReason::Command,
                        layout,
                        None,
                        &daemon,
                        &notifications,
                        &state,
                        &starter,
                        cx,
                    )
                };
                match layout {
                    PanelLayout::Compact => {
                        cx.on_action(move |_: &crate::menu::ShowCompactRecordingControls, cx| {
                            show_in(cx)
                        })
                    }
                    _ => cx.on_action(move |_: &crate::menu::ShowFullRecordingControls, cx| {
                        show_in(cx)
                    }),
                };
            }
        });
        let compact = |visual: &mut VisualTestContext| {
            let panel = open
                .borrow()
                .as_ref()
                .and_then(|open| open.panel.upgrade())
                .expect("the recording controls are open");
            panel.read_with(visual, |panel, _| panel.compact_layout())
        };
        // Compact opens the recording controls compact...
        click(visual, "live-compact");
        assert!(compact(visual));
        let first = open.borrow().as_ref().map(|open| open.handle.window_id());
        // ...and Floating controls expands that same panel again.
        click(visual, "live-floating-controls");
        assert!(!compact(visual));
        click(visual, "live-compact");
        assert!(compact(visual));
        assert_eq!(
            open.borrow().as_ref().map(|open| open.handle.window_id()),
            first
        );
        // Neither touches the recording.
        assert!(
            !h.agent
                .calls()
                .iter()
                .any(|call| matches!(call, Call::RecordStop { .. } | Call::RecordPause { .. }))
        );
    }

    /// Automatic goes with the start as `auto`; the start's answer clears
    /// the drafts it sent whether the agent's state announced the session
    /// before or after it.
    #[gpui::test]
    fn live_start_sends_auto_and_settles_in_either_order(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::CalendarUpcoming { .. } => Ok(no_events()),
            Call::RecordStart(_) => Ok(json!({ "session_id": "s1" })),
            _ => Ok(json!({})),
        });
        h.event(cx, idle());
        let (panel, visual) = live(&h, cx, 1200.);
        for event_first in [true, false] {
            visual.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    let live = panel.live.as_mut().unwrap();
                    live.choose_language("");
                    live.title_input().update(cx, |input, cx| {
                        input.set_value("Synthetic start", window, cx)
                    });
                    // Submitted without letting the request run yet.
                    panel.start_live(window, cx);
                });
            });
            if event_first {
                h.daemon
                    .update(visual, |d, cx| d.received(recording("s1"), cx));
                visual.run_until_parked();
            } else {
                visual.run_until_parked();
                h.event(visual, recording("s1"));
            }
            assert!(
                matches!(
                    h.agent.calls().iter().rev().find(|call| matches!(call, Call::RecordStart(_))),
                    Some(Call::RecordStart(params))
                        if params.language.as_deref() == Some("auto")
                            && !params.title_detected && params.title.as_deref() == Some("Synthetic start")
                ),
                "event first: {event_first}"
            );
            visual.update(|_, cx| {
                let panel = panel.read(cx);
                let live = panel.live.as_ref().unwrap();
                assert_eq!(live.language_draft(), None, "event first: {event_first}");
                assert_eq!(live.title_draft(cx), "", "event first: {event_first}");
                // Settled: an answer after the event is kept until the
                // recording ends; one before it ended with the idle state.
                assert!(!panel.pending(Control::Start, None));
                assert!(
                    !event_first
                        || matches!(
                            panel.controls.get(&ControlKey::new(Control::Start, None)),
                            Some(state) if matches!(state.status, ControlStatus::Done { .. })
                        ),
                    "event first: {event_first}"
                );
            });
            // No follow-up language change: `auto` went with the start.
            assert!(
                !h.agent
                    .calls()
                    .iter()
                    .any(|call| matches!(call, Call::RecordLanguage { .. }))
            );
            h.event(visual, idle());
        }
    }

    /// A calendar title is not the user's: only a typed title or an unsent
    /// note holds Quit (and Uninstall); the note is shown after capture
    /// ends with Clear.
    #[gpui::test]
    fn live_drafts_hold_quit_but_a_calendar_title_does_not(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::CalendarUpcoming { .. } => Ok(upcoming_calendar()),
            _ => Ok(json!({})),
        });
        h.event(cx, idle());
        let (panel, visual) = live(&h, cx, 1200.);
        // Quit runs outside any window, as the app's menu does.
        let quit_ready = |visual: &mut VisualTestContext| {
            visual
                .cx
                .update(|cx| super::super::super::prepare_to_quit(|_| {}, cx))
        };
        let drafts = |visual: &mut VisualTestContext| {
            visual.update(|_, cx| super::super::super::has_unsaved_edits(cx))
        };
        assert_eq!(
            visual.update(|_, cx| panel.read(cx).live.as_ref().unwrap().title_draft(cx)),
            "Orbit sync"
        );
        assert!(!drafts(visual));
        assert!(quit_ready(visual));

        // A typed title asks before Quit discards it.
        visual.update(|window, cx| {
            let input = panel.read(cx).live_title_input().unwrap();
            input.update(cx, |input, cx| {
                input.set_value("Synthetic title", window, cx)
            });
        });
        assert!(drafts(visual));
        assert!(!quit_ready(visual));
        visual.run_until_parked();
        assert!(visual.update(|window, cx| window.has_active_dialog(cx)));
        visual.update(|window, cx| window.close_dialog(cx));
        visual.run_until_parked();
        // A new suggestion leaves the draft alone. Returning to the old
        // suggestion still counts as a typed title.
        visual.update(|window, cx| {
            let mut next = upcoming_calendar()["events"][0].clone();
            next["title"] = json!("Next event");
            panel.update(cx, |panel, cx| {
                panel.set_next_event(Some(serde_json::from_value(next).unwrap()), window, cx)
            })
        });
        assert_eq!(
            visual.update(|_, cx| panel.read(cx).live.as_ref().unwrap().title_draft(cx)),
            "Synthetic title"
        );
        visual.update(|window, cx| {
            let input = panel.read(cx).live_title_input().unwrap();
            input.update(cx, |input, cx| input.set_value("Orbit sync", window, cx));
        });
        assert!(drafts(visual));
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.discard_unsaved_edits(window, cx))
        });
        assert_eq!(
            visual.update(|_, cx| panel.read(cx).live.as_ref().unwrap().title_draft(cx)),
            "Next event"
        );
        assert!(!drafts(visual));

        // An unsent note holds Quit, and stays in view once capture ends.
        h.event(visual, recording("s1"));
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.drafts.note.update(cx, |input, cx| {
                    input.set_value("Synthetic note", window, cx)
                })
            })
        });
        assert!(drafts(visual));
        h.event(visual, idle());
        assert!(shown(visual, "live-unsent"));
        assert_eq!(text(visual, "unsent-note"), "Note: Synthetic note");
        click(visual, "clear-unsent-drafts");
        assert!(!drafts(visual));
        assert!(!shown(visual, "live-unsent"));
    }

    /// A recording that starts before the last one's note was sent takes the
    /// note field, never the note: it stays in view, also through a second
    /// start, until the person clears it.
    #[gpui::test]
    fn an_unsent_note_outlives_the_start_of_the_next_recording(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (panel, visual) = live(&h, cx, 1200.);
        let field = |visual: &mut VisualTestContext| {
            visual.update(|_, cx| panel.read(cx).drafts.note.read(cx).value().to_string())
        };
        for (note, next) in [("First note", "s2"), ("Second note", "s3"), ("", "s4")] {
            visual.update(|window, cx| {
                let input = panel.read(cx).drafts.note.clone();
                input.update(cx, |input, cx| input.set_value(note, window, cx));
            });
            h.event(visual, recording(next));
            assert_eq!(field(visual), "");
        }
        assert_eq!(
            text(visual, "old-note"),
            "Unsent note from an earlier recording: First note\nSecond note"
        );
        let unsaved = |visual: &mut VisualTestContext| {
            visual.update(|_, cx| panel.read(cx).has_unsaved_edits(cx))
        };
        assert!(unsaved(visual));
        click(visual, "old-note-copy");
        assert_eq!(
            visual.read_from_clipboard().and_then(|item| item.text()),
            Some("First note\nSecond note".into())
        );
        assert_eq!(text(visual, "old-note-copy"), "Copied");
        click(visual, "old-note-clear");
        assert!(!unsaved(visual));
        assert!(!shown(visual, "old-note"));
        assert!(visual.update(|window, cx| {
            let note = panel.read(cx).drafts.note.read(cx).focus_handle(cx);
            note.is_focused(window)
        }));
        assert!(h.agent.calls().is_empty(), "{:?}", h.agent.calls());
    }

    /// Discarding a recording discards the note typed for it and no other,
    /// also when another recording has started since.
    #[gpui::test]
    fn a_discarded_recording_takes_its_unsent_note_with_it(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.agent
            .answer(|_| Ok(json!({ "status": "discarded", "cleanup": "complete" })));
        h.event(cx, recording("s1"));
        let (panel, visual) = live(&h, cx, 1200.);
        let note = |visual: &mut VisualTestContext, note: &'static str| {
            visual.update(|window, cx| {
                let input = panel.read(cx).drafts.note.clone();
                input.update(cx, |input, cx| input.set_value(note, window, cx));
            })
        };
        let discard = |visual: &mut VisualTestContext, session: &str| {
            visual.update(|window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.open_discard(session.into(), cx);
                    panel.confirm_discard(window, cx);
                })
            });
            visual.run_until_parked();
        };
        note(visual, "First note");
        h.event(visual, recording("s2"));
        note(visual, "Second note");
        visual.update(|window, cx| {
            let tag = panel.read(cx).drafts.tag.clone();
            tag.update(cx, |tag, cx| tag.set_value("synthetic", window, cx));
        });
        discard(visual, "s2");
        assert_eq!(
            visual.update(|_, cx| panel.read(cx).drafts.tag.read(cx).value().to_string()),
            ""
        );
        h.event(visual, recording("s3"));
        note(visual, "Third note");
        let left = json!([stopped_entry("s1", None)]);
        h.event(visual, daemon_state(Some("s4"), left, json!([])));
        assert_eq!(
            text(visual, "old-note"),
            "Unsent note from an earlier recording: First note\nThird note"
        );
        click(visual, "old-note-copy");
        discard(visual, "s1");
        assert_eq!(
            text(visual, "old-note"),
            "Unsent note from an earlier recording: Third note"
        );
        // What was copied is not what is shown now.
        assert_eq!(text(visual, "old-note-copy"), "Copy text");
    }

    /// Escape in an untitled recording's title field never focuses Discard.
    #[gpui::test]
    fn live_title_escape_keeps_focus_off_discard(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let untitled = {
            let Event::State(mut state) = recording("s1") else {
                unreachable!()
            };
            state.recording.as_mut().unwrap().title = None;
            Event::State(state)
        };
        h.event(cx, untitled);
        let (panel, visual) = live(&h, cx, 1200.);
        let input = panel.read_with(visual, |panel, _| panel.title_input("s1").unwrap());
        visual.update(|window, cx| {
            input.read(cx).focus_handle(cx).focus(window, cx);
            panel.update(cx, |panel, cx| panel.cancel_title("s1", window, cx));
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let panel = panel.read(cx);
            assert!(
                !panel
                    .live
                    .as_ref()
                    .unwrap()
                    .discard_focus()
                    .is_focused(window)
            );
            assert!(!panel.more_focus.is_focused(window));
            assert!(input.read(cx).focus_handle(cx).is_focused(window));
        });
    }

    /// What a track lost shows its explanation in Live's attention list;
    /// the speaking dock's blocked hint stays in the wide rail.
    #[gpui::test]
    fn live_shows_track_problems_while_capturing(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        let restarting = {
            let Event::State(mut state) = recording("s1") else {
                unreachable!()
            };
            state.recording.as_mut().unwrap().health = serde_json::from_value(json!({ "tracks": [
                { "track": "mic", "state": "restarting", "revision": 0, "dropped_frames": 0, "failures": 1 },
                { "track": "system", "state": "capturing", "revision": 0, "dropped_frames": 3, "failures": 0 }
            ] }))
            .unwrap();
            Event::State(state)
        };
        h.event(cx, restarting);
        let (_, visual) = live(&h, cx, 1200.);
        assert!(shown(visual, "live-attention"));
        assert!(shown(visual, "track-problem-0"));
        assert!(shown(visual, "track-problem-1"));
    }

    /// The stopped recording's row (with its own results) stays in view in
    /// Live after capture.
    #[gpui::test]
    fn live_idle_lists_stopped_recordings_with_their_results(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::CalendarUpcoming { .. } => Ok(no_events()),
            _ => Ok(json!({})),
        });
        let mut running = stopped_entry("s1", Some("Synthetic stopped"));
        running["state"] = json!({"phase": "running", "fraction": 0.42});
        h.event(cx, daemon_state(None, json!([running.clone()]), json!([])));
        let (_, visual) = live(&h, cx, 1200.);
        assert!(shown(visual, "live-recordings"));
        assert!(shown(visual, "stopped-s1"));
        assert!(shown(visual, "live-saving-progress"));
        let newer = json!([{
            "session_id": "s2", "meeting_id": "m-synthetic", "title": "Synthetic saved",
            "saved_at": "2026-11-14T11:01:00Z"
        }]);
        h.event(visual, daemon_state(None, json!([running]), newer));
        assert_eq!(text(visual, "visor-state"), "Saved");
        assert!(!shown(visual, "live-saving-progress"));
    }

    /// Idle, the next recording's title field follows the language too.
    #[gpui::test]
    fn live_idle_title_placeholder_follows_the_locale(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::CalendarUpcoming { .. } => Ok(no_events()),
            _ => Ok(json!({})),
        });
        h.event(cx, idle());
        let (panel, visual) = live(&h, cx, 1200.);
        let has_placeholder = |visual: &mut VisualTestContext, locale: Locale| {
            let hint = i18n::t_in(locale, Key::PanelTitleInput);
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| node.placeholder() == Some(hint))
            })
        };
        assert!(has_placeholder(visual, Locale::EnUs));
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        visual.run_until_parked();
        assert!(has_placeholder(visual, Locale::FrFr));
        assert!(!has_placeholder(visual, Locale::EnUs));
        let _ = &panel;
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
    }

    #[gpui::test]
    fn live_ticks_only_while_presented_and_follows_the_language(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::CalendarUpcoming { .. } => Ok(no_events()),
            _ => Ok(json!({})),
        });
        h.event(cx, recording("s1"));
        let (panel, visual) = live(&h, cx, 880.);
        assert!(panel.read_with(visual, |panel, _| panel.ticking()));
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.present_live(false, window, cx))
        });
        visual.run_until_parked();
        assert!(!panel.read_with(visual, |panel, _| panel.ticking()));
        visual.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.present_live(true, window, cx))
        });
        visual.run_until_parked();

        for (locale, recording, floating, add) in [
            (
                Locale::PtBr,
                "Gravando",
                "Controles flutuantes",
                "Adicionar nota",
            ),
            (
                Locale::FrFr,
                "Enregistrement",
                "Contrôles flottants",
                "Ajouter une note",
            ),
        ] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            assert!(
                text(visual, "visor-state").starts_with(recording),
                "{locale:?}"
            );
            assert_eq!(text(visual, "live-floating-controls"), floating);
            assert_eq!(text(visual, "live-add-note"), add);
            // At 880 px nothing in the header or visor leaves the window.
            let width = visual.update(|window, _| window.viewport_size().width);
            for id in [
                "live-floating-controls",
                "live-compact",
                "live-language",
                "panel-stop",
                "live-add-note",
            ] {
                let bounds = bounds(visual, id);
                assert!(
                    bounds.right() <= width,
                    "{id} overflows at 880 px ({locale:?})"
                );
            }
        }
        visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));

        // Back to idle: the visor offers Start again.
        h.event(visual, idle());
        assert!(shown(visual, "live-start"));
    }

    #[gpui::test]
    fn hidden_and_idle_panels_defer_review_and_dock_reads_until_visible_and_recording(
        cx: &mut TestAppContext,
    ) {
        let h = Harness::new(cx);
        h.agent.answer(|call| match call {
            Call::CalendarUpcoming { .. } => Ok(no_events()),
            _ => Ok(json!({})),
        });
        h.window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        let lib = h.state.read_with(cx, |s, _| s.library().clone());
        let saved_id = h._s.meeting.as_str().to_owned();
        let saved_state = |session: Option<&str>| {
            let Event::State(mut state) = daemon_state(
                session,
                json!([]),
                json!([{
                    "session_id": "s-saved",
                    "meeting_id": saved_id,
                    "title": "Saved synthetic",
                    "saved_at": "2026-11-14T11:00:00Z"
                }]),
            ) else {
                unreachable!()
            };
            state.library = lib.root().display().to_string();
            Event::State(state)
        };
        let (daemon, notifications, state, starter) = (
            h.daemon.clone(),
            h.notifications.clone(),
            h.state.clone(),
            h.starter.clone(),
        );
        let (panel, visual) = crate::ui::kit::root_window(cx, 880., 820., |window, cx| {
            cx.new(|cx| RecordingPanel::embedded(daemon, notifications, state, starter, window, cx))
        });
        visual.run_until_parked();

        // Embedded Live panel starts hidden: daemon state and unrelated edits do not read
        // meeting.json or dock people.
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        h.daemon
            .update(visual, |d, cx| d.received(saved_state(None), cx));
        h.state.update(visual, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    meetings: [std::path::PathBuf::from("2026/11/synthetic")]
                        .into_iter()
                        .collect(),
                    people: true,
                    ..Default::default()
                },
                cx,
            )
        });
        visual.run_until_parked();
        panel.read_with(visual, |p, _| {
            assert!(
                p.live_reviews.is_empty(),
                "hidden panel must not load live reviews"
            );
            assert!(
                p.dock_known_revision.is_none(),
                "hidden idle panel must not load dock people"
            );
        });
        #[cfg(debug_assertions)]
        assert_eq!(
            broscribe_core::library::meeting_reads(),
            0,
            "hidden panel must not read meeting.json on revision bumps"
        );

        // Presenting Live while idle loads saved-review notices but still skips dock people.
        visual.update(|window, cx| {
            panel.update(cx, |p, cx| p.present_live(true, window, cx));
        });
        visual.run_until_parked();
        panel.read_with(visual, |p, _| {
            assert!(
                p.live_reviews.contains_key(&saved_id),
                "visible idle panel must still load saved-review notices"
            );
            assert!(
                p.dock_known_revision.is_none(),
                "visible idle panel with no active recording must skip dock people"
            );
        });

        // Starting a recording while visible loads dock people for the current people_revision.
        h.daemon
            .update(visual, |d, cx| d.received(saved_state(Some("s-live")), cx));
        visual.run_until_parked();
        let rev_before = h.state.read_with(visual, |s, _| s.people_revision());
        panel.read_with(visual, |p, _| {
            assert_eq!(p.dock_known_revision, Some(rev_before));
        });

        // Leaving Live hides the panel again: revision bumps while hidden defer reads until reshow.
        visual.update(|window, cx| {
            panel.update(cx, |p, cx| p.present_live(false, window, cx));
        });
        visual.run_until_parked();
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        h.state.update(visual, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    meetings: [std::path::PathBuf::from("2026/11/synthetic")]
                        .into_iter()
                        .collect(),
                    people: true,
                    ..Default::default()
                },
                cx,
            )
        });
        visual.run_until_parked();
        let rev_after = h.state.read_with(visual, |s, _| s.people_revision());
        assert!(rev_after > rev_before);
        panel.read_with(visual, |p, _| {
            assert_eq!(
                p.dock_known_revision,
                Some(rev_before),
                "hidden panel must defer dock people reload"
            );
        });
        #[cfg(debug_assertions)]
        assert_eq!(
            broscribe_core::library::meeting_reads(),
            0,
            "hidden panel must defer meeting.json reads"
        );

        // Reshowing Live catches up both live_reviews and dock people.
        visual.update(|window, cx| {
            panel.update(cx, |p, cx| p.present_live(true, window, cx));
        });
        visual.run_until_parked();
        panel.read_with(visual, |p, _| {
            assert_eq!(p.dock_known_revision, Some(rev_after));
            assert!(p.live_reviews.contains_key(&saved_id));
        });
    }
}
