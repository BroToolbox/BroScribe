//! The Live view (P10-U1): the recording panel drawn in the main window.

#[cfg(test)]
mod cases {
    use super::super::*;
    use crate::ui::a11y_tree;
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
        assert!(
            h.agent
                .calls()
                .iter()
                .any(|call| matches!(call, Call::CalendarUpcoming { limit: 1, .. }))
        );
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
            Some(Call::RecordStart(params)) if params.title.as_deref() == Some("Orbit sync")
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
    fn live_floating_and_compact_open_the_same_panel(cx: &mut TestAppContext) {
        let h = Harness::new(cx);
        h.event(cx, recording("s1"));
        let (_, visual) = live(&h, cx, 1200.);
        let shown = std::rc::Rc::new(std::cell::Cell::new(0));
        visual.update(|_, cx| {
            let shown = shown.clone();
            cx.on_action(move |_: &crate::menu::ShowRecordingControls, _| {
                shown.set(shown.get() + 1)
            });
        });
        click(visual, "live-floating-controls");
        assert_eq!(shown.get(), 1);
        assert!(!visual.update(|_, cx| {
            cx.try_global::<CompactRequested>()
                .is_some_and(|requested| requested.0)
        }));
        click(visual, "live-compact");
        assert_eq!(shown.get(), 2);
        assert!(visual.update(|_, cx| {
            cx.try_global::<CompactRequested>()
                .is_some_and(|requested| requested.0)
        }));
        // Neither touches the recording.
        assert!(
            !h.agent
                .calls()
                .iter()
                .any(|call| matches!(call, Call::RecordStop { .. } | Call::RecordPause { .. }))
        );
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
}
