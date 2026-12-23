//! Exercise the mounted Search route through the real toolbar and history.

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::i18n::{Locale, apply_locale};

    #[gpui::test]
    fn search_results_clear_the_scrollbar_at_both_text_sizes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        for number in 0..24 {
            split_meeting(&state, &format!("Synthetic telescope plan {number}"), cx);
        }
        let (_, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        state.update(visual, |state, cx| {
            state.navigate(
                Route::Search {
                    query: "telescope".into(),
                },
                cx,
            );
        });
        visual.run_until_parked();

        for rem in [px(16.), px(32.)] {
            visual.update(|window, cx| {
                window.set_rem_size(rem);
                window.draw(cx).clear(cx);
            });
            let row = visual
                .debug_bounds("search-meeting-row")
                .expect("painted Search result");
            let viewport = visual.debug_bounds("search-results-list").unwrap();
            let track = gpui::component::scroll::Scrollbar::width();
            assert!(
                row.right() <= viewport.right() - track,
                "Search result {row:?} encroaches on the scrollbar in {viewport:?} at {rem}"
            );
        }
    }

    #[gpui::test]
    fn a_few_search_results_leave_the_rest_of_the_desk_visible(cx: &mut TestAppContext) {
        use gpui::px as pixels;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        split_meeting(&state, "Synthetic telescope plan", cx);
        let (_, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(pixels(1440.), pixels(900.)));
        state.update(visual, |state, cx| {
            state.navigate(
                Route::Search {
                    query: "telescope".into(),
                },
                cx,
            );
        });
        visual.run_until_parked();
        for rem in [pixels(16.), pixels(32.)] {
            visual.update(|window, cx| {
                window.set_rem_size(rem);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.name == "Synthetic telescope plan")
                );
            });
            let card = visual.debug_bounds("search-result-card").unwrap();
            assert!(card.size.height < rem * 12., "{card:?} at {rem}");
            assert!(card.bottom() < pixels(900.), "{card:?}");
        }
    }

    #[gpui::test]
    fn missing_index_shows_search_failure_with_meeting_files_present(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let id = split_meeting(&state, "Synthetic orbit planning", cx);
        state.read_with(cx, |state, _| {
            let library = state.library();
            std::fs::remove_file(broscribe_core::index::Index::path(library.root())).unwrap();
            assert!(library.load_meeting(&id).is_ok());
        });
        let (_, visual) = split_shell(&state, cx);
        state.update(visual, |state, cx| {
            state.navigate(
                Route::Search {
                    query: "orbit".into(),
                },
                cx,
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("search-failure")),
                (
                    "Alert",
                    "Couldn't search the library. The search index is missing."
                )
            );
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| node.name.contains("No results"))
            );
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| node.name.contains("Check the spelling"))
            );
            apply_locale(Locale::PtBr, cx);
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("search-failure")),
                (
                    "Alert",
                    "Não foi possível buscar na biblioteca. O índice de busca não foi encontrado."
                )
            );
            tree.assert_button_label("search-failure-retry", "Tentar novamente");
        });
    }

    #[gpui::test]
    fn search_owns_shell_focus_titles_landmark_and_history(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        split_meeting(&state, "Synthetic orbit planning", cx);
        split_meeting(&state, "Synthetic orbit review", cx);
        chrome::testing::report_client_decorations(cx);
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1120.), px(940.)));
        visual.update(|_, cx| {
            main.update(cx, |main, _| main.host = HostPlatform::Linux);
        });
        let route = Route::Search {
            query: "orbit".into(),
        };
        state.update(visual, |state, cx| state.navigate(route.clone(), cx));
        visual.run_until_parked();
        assert_eq!(visual.window_title().as_deref(), Some("Search - BroScribe"));
        let (generation, second) = visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("toolbar-title")).1, "Search");
            assert_eq!(tree.read(tree.find("window-title")).1, "Search - BroScribe");
            assert_eq!(
                tree.read(tree.find("search-view")),
                ("Main", "Search results")
            );
            let shell = main.read(cx);
            assert!(shell.history_entry(&route, cx).list.is_none());
            let results = shell.search.test_view().read(cx).test_meeting_ids();
            assert_eq!(results.len(), 2);
            let second = results[1].clone();
            let generation = state.read(cx).search().generation();
            main.update(cx, |shell, cx| shell.focus_toolbar_search(window, cx));
            (generation, second)
        });
        visual.simulate_keystrokes("enter");
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert_eq!(state.read(cx).search().generation(), generation);
            assert_eq!(state.read(cx).route(), &route);
            assert!(shell.search.focus_handle(cx).is_focused(window));
            shell.sidebar_rows[shell.sidebar_cursor]
                .clone()
                .focus(window, cx);
        });
        visual.update(|window, cx| {
            main.update(cx, |shell, cx| shell.focus_on_open(window, cx));
            let shell = main.read(cx);
            assert!(shell.search.focus_handle(cx).is_focused(window));
            shell.sidebar_rows[shell.sidebar_cursor]
                .clone()
                .focus(window, cx);
            window.draw(cx).clear(cx);
        });
        visual.simulate_keystrokes("f6");
        visual.update(|window, cx| {
            assert!(main.read(cx).search.focus_handle(cx).is_focused(window));
        });
        visual.simulate_keystrokes("shift-f6");
        visual.update(|window, cx| {
            assert!(main.read(cx).sidebar_focus.contains_focused(window, cx));
        });
        visual.simulate_keystrokes("f6 down enter");
        visual.run_until_parked();
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::meeting(second)
        );
        visual.update(|_, cx| {
            let entry = main.read(cx).back.back().unwrap();
            assert_eq!(entry.route, route);
            assert!(entry.list.is_none());
        });
    }

    #[gpui::test]
    fn toolbar_debounce_groups_results_and_opens_the_focused_moment(cx: &mut TestAppContext) {
        use crate::state::AppEvent;
        use broscribe_core::index::{Index, SearchQuery};
        use broscribe_core::schema::{Meeting, Person, ProcessingStatus, Segment, Source, Speaker};
        use broscribe_core::{PersonId, SpeakerId};
        use std::cell::RefCell;

        let dir = tempfile::tempdir().unwrap();
        let mut meeting = Meeting::new(
            MeetingId::random(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.title = Some("Orbit planning".into());
        meeting.tags.push("Orbit".into());
        meeting.duration_s = 97.;
        meeting.processing.status = ProcessingStatus::Done;
        let voice = SpeakerId::new(1).unwrap();
        meeting.speakers.push(Speaker::new(voice, "system"));
        meeting.segments = [(4, 10., "First orbit note"), (42, 95., "Second orbit note")]
            .into_iter()
            .map(|(id, start, text)| Segment {
                original_text: None,
                id,
                start,
                end: start + 1.,
                text: text.into(),
                track: "system".into(),
                speaker: Some(voice),
                words: vec![],
                speech_overlap: vec![],
            })
            .collect();
        let mut person = Person::new(PersonId::random(), "Mira Vale");
        person.aliases.push("Orbit".into());
        let mut me = Person::new(PersonId::random(), "");
        me.is_self = true;
        me.aliases.push("Orbit".into());
        let self_hit = format!("search-person-{}", me.id);
        let named_hit = format!("search-person-{}", person.id);
        let library = Library::open(dir.path().join("lib")).unwrap();
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.save_person(&me)?;
            index.upsert_person(tx, &me)?;
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)?;
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();

        let hits = Index::open_readonly(library.root())
            .unwrap()
            .search(&SearchQuery {
                text: Some("orbit".into()),
                ..Default::default()
            })
            .unwrap();
        let reply = serde_json::json!({"results": hits, "mode": "hybrid"});
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    config,
                    library,
                    move |req, _| {
                        if req.words().iter().any(|w| w == "search") {
                            Ok(reply.clone())
                        } else {
                            Ok(serde_json::json!({}))
                        }
                    },
                ),
                cx,
            )
        });
        crate::test_support::open_meetings(&state, cx);
        let line = Rc::new(RefCell::new(None));
        let _opened = cx.update(|cx| {
            let line = line.clone();
            cx.subscribe(&state, move |_, event: &AppEvent, _| {
                if let AppEvent::OpenMatchedMeetingLine {
                    id,
                    segment,
                    snippet,
                } = event
                {
                    line.replace(Some((id.clone(), *segment, snippet.clone())));
                }
            })
        });
        let clock = cx.executor();
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1120.), px(940.)));
        visual.update(|window, cx| {
            let focus = main.read(cx).toolbar_search.read(cx).focus_handle(cx);
            focus.focus(window, cx);
            window.draw(cx).clear(cx);
        });
        visual.simulate_input("orbit");
        visual.run_until_parked();
        clock.advance_clock(crate::views::search::DEBOUNCE - std::time::Duration::from_millis(1));
        visual.run_until_parked();
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::Meetings
        );
        clock.advance_clock(std::time::Duration::from_millis(1));
        visual.run_until_parked();

        let moment_two = format!("search-moment-{}-42", meeting.id);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            for (id, name) in [
                ("search-meetings", "Meetings (1)"),
                ("search-people", "People (2)"),
                ("search-tags", "Tags (1)"),
                ("search-moments", "Moments (2)"),
            ] {
                assert_eq!(tree.read(tree.find(id)), ("Heading", name));
            }
            assert!(tree.read(tree.find(&self_hit)) == ("ListBoxOption", "Me"));
            assert!(tree.read(tree.find(&named_hit)).1 == "Mira Vale");
            assert_eq!(
                tree.read(tree.find("search-mode")),
                ("Status", "Matched by words and by meaning")
            );
            assert_eq!(
                tree.read(tree.find(&moment_two)),
                (
                    "ListBoxOption",
                    "Voice 1 at 1 minute 35 seconds, Second orbit note"
                )
            );
            assert!(
                main.read(cx)
                    .toolbar_search
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });
        // The same loaded rows, query and keyboard target survive both switches.
        for (locale, title, mode, moment, tag, myself) in [
            (
                Locale::PtBr,
                "Resultados da busca",
                "Resultados por palavras e significado",
                "Voz 1 em 1 minuto 35 segundos, Second orbit note",
                "Mostrar reuniões com a tag Orbit, 1 reunião",
                "Eu",
            ),
            (
                Locale::FrFr,
                "Résultats de recherche",
                "Résultats par mots et par sens",
                "Voix 1 à 1 minute 35 secondes, Second orbit note",
                "Afficher les réunions avec le tag Orbit, 1 réunion",
                "Moi",
            ),
        ] {
            visual.update(|window, cx| {
                apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find("search-view")), ("Main", title));
                assert_eq!(tree.read(tree.find("search-mode")), ("Status", mode));
                assert!(tree.read(tree.find(&self_hit)).1 == myself);
                assert!(tree.read(tree.find(&named_hit)).1 == "Mira Vale");
                assert_eq!(tree.read(tree.find(&moment_two)), ("ListBoxOption", moment));
                assert_eq!(
                    tree.read(tree.find("search-tag-Orbit")),
                    ("ListBoxOption", tag)
                );
                let shell = main.read(cx);
                assert_eq!(shell.search.test_view().read(cx).test_query(), "orbit");
                assert!(
                    shell
                        .toolbar_search
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                );
            });
        }
        visual.simulate_keystrokes("down down down down down down enter");
        visual.run_until_parked();
        assert_eq!(
            *line.borrow(),
            Some((meeting.id.clone(), 42, "Second **orbit** note".into()))
        );
        visual.update(|_, cx| {
            assert_eq!(state.read(cx).route(), &Route::meeting(meeting.id.clone()));
            assert_eq!(
                main.read(cx).meeting_view().unwrap().read(cx).tab(),
                crate::views::meeting::MeetingTab::Transcript
            );
        });
        visual.dispatch_action(crate::menu::NavigateBack);
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(
                main.read(cx)
                    .search
                    .test_view()
                    .read(cx)
                    .focus_handle()
                    .is_focused(window)
            );
        });
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            assert_eq!(
                main.read(cx).toolbar_search.read(cx).value().as_ref(),
                "orbit"
            );
            assert!(
                main.read(cx)
                    .toolbar_search
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });
    }

    #[gpui::test]
    fn keywords_only_is_offered_before_typing_and_keeps_every_search_local(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::config::ProviderConfig;
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let modes = Arc::new(Mutex::new(Vec::new()));
        let seen = modes.clone();
        let state = shell_state_with_fake_cli(cx, dir.path(), move |req, _| {
            let words = req.words();
            if words[0] != "search" {
                return Ok(serde_json::json!({}));
            }
            let mode = words.iter().position(|word| word == "--mode").unwrap() + 1;
            seen.lock().unwrap().push(words[mode].to_string());
            Ok(serde_json::json!({"mode": "keyword", "results": []}))
        });
        let modes = || std::mem::take(&mut *modes.lock().unwrap());
        split_meeting(&state, "Synthetic orbit planning", cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(&data).unwrap();
        cx.update(|cx| crate::ui_state::install(&data, cx));
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        kit::dialog_gate::draw(visual);
        let toggles = ["toolbar-keywords-only", "library-keywords-only"];
        for toggle in toggles {
            assert!(visual.debug_bounds(toggle).is_none(), "nothing leaves yet");
        }

        state.update(visual, |state, cx| {
            let mut config = state.config().clone();
            config.profile.text_embedding = "synthetic-server".into();
            config.providers.insert(
                "synthetic-server".into(),
                ProviderConfig {
                    enabled: true,
                    consented_at: Some("2026-11-14T00:00:00Z".parse().unwrap()),
                    ..Default::default()
                },
            );
            state.set_config(config, cx);
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        for (toggle, on) in toggles.into_iter().zip([true, false]) {
            let button = visual.debug_bounds(toggle).unwrap();
            visual.simulate_click(button.center(), Default::default());
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            assert_eq!(state.read_with(visual, |s, cx| s.keywords_only(cx)), on);
        }
        // A narrow window shows the field only while it has focus, which its
        // button must not lose to its own click.
        visual.simulate_resize(size(px(720.), px(720.)));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        let search = visual.debug_bounds("toolbar-show-search").unwrap();
        visual.simulate_click(search.center(), Default::default());
        for on in [true, false] {
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            let button = visual.debug_bounds(toggles[0]).unwrap();
            visual.simulate_click(button.center(), Default::default());
            assert_eq!(state.read_with(visual, |s, cx| s.keywords_only(cx)), on);
        }
        assert!(modes().is_empty(), "nothing was typed yet");

        // The Meetings filter keeps its words while Search shows others.
        let words = |text: &str| broscribe_core::index::SearchQuery {
            text: Some(text.into()),
            ..Default::default()
        };
        state.update(visual, |state, cx| {
            state.set_keywords_only(true, cx);
            state.search_meetings(words("orbit"), cx);
        });
        visual.run_until_parked();
        assert_eq!(modes(), ["keyword"]);
        let query = "planning".to_owned();
        state.update(visual, |state, cx| {
            state.navigate(Route::Search { query }, cx);
        });
        visual.run_until_parked();
        assert_eq!(modes(), ["keyword"]);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let mode = ("Status", "Matched by words");
            assert_eq!(tree.read(tree.find("search-mode")), mode);
            let field = main.read(cx).toolbar_search.read(cx).focus_handle(cx);
            field.focus(window, cx);
        });

        // Turning it off searches again, for what is on screen.
        state.update(visual, |state, cx| state.set_keywords_only(false, cx));
        visual.run_until_parked();
        assert_eq!(modes(), ["auto"]);
        // The choice outlives the app, but not the server it is about.
        state.update(visual, |state, cx| state.set_keywords_only(true, cx));
        visual.run_until_parked();
        visual.update(|_, cx| {
            crate::ui_state::install(&data, cx);
            assert!(state.read(cx).keywords_only(cx));
        });
        state.update(visual, |state, cx| {
            state.set_config(Config::default(), cx);
            assert!(!state.keywords_only(cx));
        });
    }
}
