//! Exercise the mounted Search route through the real toolbar and history.

mod tests {
    use super::super::*;
    use crate::i18n::{self, Locale, apply_locale};

    #[gpui::test]
    fn screen_search_starts_without_a_toolbar_query(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(640.), px(900.)));
        state.update(visual, |s, cx| {
            let mut config = s.config().clone();
            config.visual_context.meetings = true;
            s.set_config(config, cx);
        });
        visual.run_until_parked();
        main.update_in(visual, |shell, window, cx| {
            shell.focus_toolbar_search(window, cx)
        });
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| window.focus_prev(cx));
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| assert!(main.read(cx).screen_search_focus.is_focused(window)));
        visual.simulate_keystrokes("enter");
        visual.simulate_event(gpui::KeyUpEvent {
            keystroke: gpui::Keystroke::parse("enter").unwrap(),
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        visual.simulate_input("BUG-42");
        visual.run_until_parked();
        // A refresh of unrelated meetings may discard hits, never this query.
        state.update(visual, |s, cx| {
            s.library_changed(
                &crate::watch::Changes {
                    index: true,
                    ..Default::default()
                },
                cx,
            )
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(matches!(state.read(cx).route(), Route::Search { query } if query.is_empty()));
            let shell = main.read(cx);
            assert!(shell.toolbar_search.read(cx).value().is_empty());
            assert!(
                shell
                    .search
                    .test_view()
                    .read(cx)
                    .test_screen_query(cx)
                    .is_some_and(|query| query == "BUG-42")
            );
            assert!(!shell.toolbar_search.focus_handle(cx).is_focused(window));
        });
    }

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
                    crate::test_support::test_paths(dir.path()),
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
    fn summaries_results_and_notes_are_found_in_their_words_and_open_their_place(
        cx: &mut TestAppContext,
    ) {
        use crate::views::meeting::MeetingTab;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let id = split_meeting(&state, "Synthetic planning", cx);
        state.read_with(cx, |state, _| {
            broscribe_core::ops::with_index(state.library(), |tx, index| {
                let mut meeting = tx.load_meeting(&id)?;
                let created = "2026-11-15T00:00:00Z";
                meeting.enrichment = Some(
                    serde_json::from_value(serde_json::json!({
                        "provider": "agent-a", "created_at": created, "stale": true,
                        "summary": "The launch moves: renewal risk"
                    }))
                    .unwrap(),
                );
                meeting.template_results = vec![
                    serde_json::from_value(serde_json::json!({
                        "template_id": "risks", "template_name": "Risk list",
                        "instructions_sha256": "00", "provider": "agent-a",
                        "created_at": created, "markdown": "## Risks\n**Renewal** of the lease"
                    }))
                    .unwrap(),
                ];
                meeting.notes_body = Some("Private: renewal needs a call".into());
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        });
        let (main, visual) = split_shell(&state, cx);
        for (item, keys, tab, words) in [
            (
                "summary:",
                "home down enter",
                MeetingTab::Overview,
                "The launch moves: renewal risk",
            ),
            (
                "template:risks",
                "end enter",
                MeetingTab::Templates,
                "Risks Renewal of the lease",
            ),
            (
                "saved_note:",
                "home enter",
                MeetingTab::Notes,
                "Private: renewal needs a call",
            ),
        ] {
            state.update(visual, |state, cx| {
                let query = "renewa".into();
                state.navigate(Route::Search { query }, cx);
            });
            visual.run_until_parked();
            let row = format!("search-generated-{id}-{item}");
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("search-generated")),
                    ("Heading", "In summaries, templates and notes (3)")
                );
                let (role, name) = tree.read(tree.find(&row));
                assert_eq!(role, "ListBoxOption");
                assert!(name.contains("Synthetic planning"), "{name}");
                assert!(name.ends_with(words), "{name}");
                assert_eq!(name.contains("Out of date"), item == "summary:", "{name}");
            });
            visual.simulate_keystrokes(keys);
            visual.run_until_parked();
            visual.update(|_, cx| {
                assert_eq!(state.read(cx).route(), &Route::meeting(id.clone()));
                let meeting = main.read(cx).meeting_view().unwrap().read(cx);
                assert_eq!(meeting.tab(), tab);
            });
            if tab == MeetingTab::Notes {
                continue;
            }
            // Its section is open and holds the focus: Enter closes it.
            let last = words.split_whitespace().last().unwrap();
            for shown in [true, false] {
                visual.update(|window, cx| {
                    let tree = a11y_tree::draw_and_read(window, cx);
                    let found = tree.nodes.iter().any(|node| node.name.ends_with(last));
                    assert_eq!(found, shown, "{item:?}");
                });
                visual.simulate_keystrokes("enter");
                let keystroke = gpui::Keystroke::parse("enter").unwrap();
                visual.simulate_event(gpui::KeyUpEvent { keystroke });
                visual.run_until_parked();
            }
        }
    }

    #[gpui::test]
    fn a_bookmark_opens_its_line_and_voices_follow_the_language(cx: &mut TestAppContext) {
        use crate::state::AppEvent;
        use broscribe_core::schema::{Bookmark, Segment, Speaker};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let id = split_meeting(&state, "Synthetic planning", cx);
        state.read_with(cx, |state, _| {
            broscribe_core::ops::with_index(state.library(), |tx, index| {
                let mut meeting = tx.load_meeting(&id)?;
                let voice = broscribe_core::SpeakerId::new(3).unwrap();
                meeting.speakers.push(Speaker::new(voice, "system"));
                for line in 0..3 {
                    meeting.segments.push(Segment {
                        original_text: None,
                        id: line,
                        start: f64::from(line) * 10.,
                        end: f64::from(line) * 10. + 5.,
                        text: "Synthetic words".into(),
                        track: "system".into(),
                        speaker: Some(voice),
                        words: vec![],
                        speech_overlap: vec![],
                    });
                }
                meeting.bookmarks.push(Bookmark {
                    at_s: 12.,
                    label: Some("Renewal price".into()),
                });
                meeting.enrichment = Some(
                    serde_json::from_value(serde_json::json!({
                        "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                        "summary": "{{S3}} spoke"
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        });
        let opened = std::rc::Rc::new(std::cell::RefCell::new(None));
        let _opened = cx.update(|cx| {
            let opened = opened.clone();
            cx.subscribe(&state, move |_, event: &AppEvent, _| {
                if let AppEvent::OpenMeetingLine { id, segment } = event {
                    *opened.borrow_mut() = Some((id.clone(), *segment));
                }
            })
        });
        let (_main, visual) = split_shell(&state, cx);
        // The words of any language find the voice; it is written in the reader's.
        let row = format!("search-generated-{id}-summary:");
        let query = "voz 3".to_owned();
        state.update(visual, |state, cx| {
            state.navigate(Route::Search { query }, cx)
        });
        visual.run_until_parked();
        for (locale, words) in [
            (Locale::EnUs, "Voice 3 spoke"),
            (Locale::PtBr, "Voz 3 spoke"),
        ] {
            state.update(visual, |state, cx| {
                let mut config = state.config().clone();
                config.app.language = broscribe_core::config::AppLanguage::Fixed(locale);
                state.set_config(config, cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                let (_, name) = tree.read(tree.find(&row));
                assert!(name.ends_with(words), "{name}");
            });
        }
        let query = "renewal".to_owned();
        state.update(visual, |state, cx| {
            state.navigate(Route::Search { query }, cx)
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let (_, name) = tree.read(tree.find(&format!("search-generated-{id}-bookmark:0 12")));
            assert!(name.starts_with("Marcador, Synthetic planning"), "{name}");
            assert!(name.contains("12 segundos"), "{name}");
        });
        visual.simulate_keystrokes("home enter");
        visual.run_until_parked();
        assert_eq!(*opened.borrow(), Some((id.clone(), 1)));

        // A meeting that waits to be indexed: matches stay, with a word of care.
        let library = state.read_with(visual, |state, _| state.library().clone());
        library.write(|tx| tx.mark_meetings([&id])).unwrap();
        let query = "spoke".to_owned();
        state.update(visual, |state, cx| {
            state.navigate(Route::Search { query }, cx)
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all(&row).len(), 1);
            let (_, notice) = tree.read(tree.find("search-incomplete"));
            assert_eq!(
                notice,
                i18n::t_in(Locale::PtBr, i18n::Key::SearchIncomplete)
            );
        });
    }

    #[gpui::test]
    fn a_forgotten_name_leaves_the_kept_results_with_the_edit(cx: &mut TestAppContext) {
        use broscribe_core::index::{Index, SearchQuery};
        use broscribe_core::schema::{Assignment, Person, Segment, Speaker};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        // Search is left before the edit, or it is on screen; the index can be
        // read or not. On screen with an index, it is left during the refresh.
        for (left, broken) in [(true, false), (true, true), (false, true), (false, false)] {
            let dir = tempfile::tempdir().unwrap();
            let searches = Arc::new(AtomicUsize::new(0));
            let (counted, root) = (searches.clone(), dir.path().join("lib"));
            let state = shell_state_with_fake_cli(cx, dir.path(), move |req, _| {
                if !req.words().iter().any(|word| word == "search") {
                    return Ok(serde_json::json!({}));
                }
                counted.fetch_add(1, Ordering::SeqCst);
                let query = SearchQuery {
                    text: Some("renewal".into()),
                    ..Default::default()
                };
                let hits = Index::open_readonly(&root).unwrap().search(&query).unwrap();
                Ok(serde_json::json!({"mode": "keyword", "results": hits}))
            });
            let library = state.read_with(cx, |state, _| state.library().clone());
            let mira = Person::new(library.new_person_id(), "Mira Vale");
            let id = split_meeting(&state, "Synthetic planning", cx);
            broscribe_core::ops::with_index(&library, |tx, index| {
                tx.save_person(&mira)?;
                index.upsert_person(tx, &mira)?;
                let mut meeting = tx.load_meeting(&id)?;
                let voice = broscribe_core::SpeakerId::new(1).unwrap();
                let mut speaker = Speaker::new(voice, "system");
                speaker.assignment = Assignment::Confirmed;
                speaker.person_id = Some(mira.id.clone());
                meeting.speakers.push(speaker);
                meeting.segments.push(Segment {
                    original_text: None,
                    id: 1,
                    start: 1.,
                    end: 2.,
                    text: "The renewal is due".into(),
                    track: "system".into(),
                    speaker: Some(voice),
                    words: vec![],
                    speech_overlap: vec![],
                });
                meeting.enrichment = Some(
                    serde_json::from_value(serde_json::json!({
                        "provider": "agent-a", "created_at": "2026-11-15T00:00:00Z",
                        "summary": "{{S1}} agreed to the renewal"
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
            let (main, visual) = split_shell(&state, cx);
            state.update(visual, |state, cx| {
                let query = "renewal".into();
                state.navigate(Route::Search { query }, cx);
            });
            visual.run_until_parked();
            let row = format!("search-generated-{id}-summary:");
            let named = |visual: &mut gpui::VisualTestContext| {
                visual.update(|window, cx| {
                    let tree = a11y_tree::draw_and_read(window, cx);
                    let mira = |text: &str| text.contains("Mira");
                    let nodes = &tree.nodes;
                    nodes.iter().any(|n| mira(&n.name) || mira(&n.description))
                })
            };
            let listed = |visual: &mut gpui::VisualTestContext, id: &str| {
                visual.update(|window, cx| {
                    let tree = a11y_tree::draw_and_read(window, cx);
                    let found = tree
                        .nodes
                        .iter()
                        .find(|n| n.element_id.as_deref() == Some(id));
                    found.map(|n| n.name.clone())
                })
            };
            assert!(named(visual));
            // The meeting comes first, then its summary.
            visual.simulate_keystrokes("home down");
            if left {
                visual.simulate_keystrokes("enter");
                visual.run_until_parked();
                assert_eq!(
                    state.read_with(visual, |state, _| state.route().clone()),
                    Route::meeting(id.clone())
                );
            }

            broscribe_core::ops::with_index(&library, |tx, index| {
                broscribe_core::ops::forget_person(tx, index, mira.id.as_str())
            })
            .unwrap();
            if broken {
                std::fs::remove_file(Index::path(library.root())).unwrap();
            }
            let changes = crate::watch::Changes {
                people: true,
                ..Default::default()
            };
            searches.store(0, Ordering::SeqCst);
            state.update(visual, |state, cx| state.library_changed(&changes, cx));
            let during = !left && !broken;
            if during {
                while searches.load(Ordering::SeqCst) == 0 {
                    assert!(visual.executor().tick());
                }
                state.update(visual, |state, cx| state.open_meeting(id.clone(), cx));
            }
            visual.run_until_parked();
            searches.store(0, Ordering::SeqCst);
            if left || during {
                visual.update(|window, cx| {
                    window.dispatch_action(Box::new(crate::menu::NavigateBack), cx);
                });
            }
            if broken {
                assert!(!named(visual));
                visual.run_until_parked();
                assert!(!named(visual));
                assert!(listed(visual, "search-failure").is_some());
                continue;
            }
            // Up to the moment the transcript search has its answer, which
            // the view does not have yet.
            while searches.load(Ordering::SeqCst) == 0 {
                assert!(!named(visual));
                assert!(visual.executor().tick());
            }
            assert!(!named(visual));
            let name = listed(visual, &row).expect("the summary is back");
            assert!(name.ends_with("agreed to the renewal"), "{name}");
            assert!(listed(visual, "search-moments").is_none());
            visual.run_until_parked();
            assert!(!named(visual));
            assert!(listed(visual, "search-moments").is_some());
            visual.simulate_keystrokes("enter");
            visual.run_until_parked();
            // The summary is still the selected row.
            visual.update(|_, cx| {
                let meeting = main.read(cx).meeting_view().unwrap().read(cx);
                assert_eq!(meeting.tab(), crate::views::meeting::MeetingTab::Overview);
            });
        }
    }

    /// A consented search server at `address`, named with stray spaces.
    fn search_server(address: &str) -> Config {
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        config.profile.text_embedding = " synthetic-server ".into();
        config.providers.insert(
            "synthetic-server".into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some("2026-11-14T00:00:00Z".parse().unwrap()),
                base_url: Some(address.into()),
                ..Default::default()
            },
        );
        config
    }

    const SERVER: &str = "https://search.example.test/v1";
    const TOGGLES: [&str; 2] = ["toolbar-keywords-only", "library-keywords-only"];

    /// What the keywords-only buttons said in the last frame: whether on. A
    /// frame is drawn only if the app asked for one.
    fn shown(visual: &mut gpui::VisualTestContext) -> Vec<bool> {
        visual.run_until_parked();
        visual.update(|window, _| {
            let on = i18n::t_in(Locale::EnUs, Key::SearchKeywordsOnlyOn);
            let mut buttons = gpui::base::test_support::snapshots(window);
            buttons.retain(|node| node.visible() && node.label() == Some("Keywords only"));
            // The toolbar's is above the one in Meetings.
            buttons.sort_by_key(|node| node.bounds().top());
            buttons
                .iter()
                .map(|node| node.description() == Some(on))
                .collect()
        })
    }

    #[gpui::test]
    fn both_keywords_only_buttons_follow_the_choice_before_typing(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        split_meeting(&state, "Synthetic orbit planning", cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(&data).unwrap();
        cx.update(|cx| crate::ui_state::install(&data, cx));
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        assert_eq!(shown(visual), [] as [bool; 0]);
        let configure = |visual: &mut gpui::VisualTestContext, config| {
            state.update(visual, |state, cx| state.set_config(config, cx));
            shown(visual)
        };
        // Nothing leaves for a server on this computer.
        let local = search_server("http://127.0.0.1:8080/v1");
        assert_eq!(configure(visual, local), [] as [bool; 0]);
        assert_eq!(configure(visual, search_server(SERVER)), [false, false]);

        // By keyboard, on and off again; the other field follows.
        visual.update(|window, cx| {
            main.read(cx).keywords_only_focus.clone().focus(window, cx);
        });
        for (key, on) in [("space", true), ("enter", false), ("space", true)] {
            let keystroke = gpui::Keystroke::parse(key).unwrap();
            visual.simulate_keystrokes(key);
            visual.simulate_event(gpui::KeyUpEvent { keystroke });
            assert_eq!(shown(visual), [on, on], "{key}");
        }
        // Still there to be turned off, whatever the settings say.
        assert_eq!(configure(visual, Config::default()), [true, true]);
        visual.update(|_, cx| crate::ui_state::install(&data, cx));
        assert!(state.read_with(visual, |state, cx| state.keywords_only(cx)));
        let button = visual.debug_bounds(TOGGLES[1]).unwrap();
        visual.simulate_click(button.center(), Default::default());
        assert_eq!(shown(visual), [] as [bool; 0]);

        // A narrow window shows the field only while it has focus, which its
        // button must not lose to its own click.
        configure(visual, search_server(SERVER));
        visual.simulate_resize(size(px(720.), px(720.)));
        visual.run_until_parked();
        let search = visual.debug_bounds("toolbar-show-search").unwrap();
        visual.simulate_click(search.center(), Default::default());
        for on in [true, false] {
            visual.run_until_parked();
            let button = visual.debug_bounds(TOGGLES[0]).unwrap();
            visual.simulate_click(button.center(), Default::default());
            assert_eq!(state.read_with(visual, |s, cx| s.keywords_only(cx)), on);
        }
    }

    #[gpui::test]
    fn nothing_typed_under_keywords_only_is_ever_sent(cx: &mut TestAppContext) {
        use std::sync::Mutex;

        let dir = tempfile::tempdir().unwrap();
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = calls.clone();
        let state = shell_state_with_fake_cli(cx, dir.path(), move |req, _| {
            let words = req.words();
            if words[0] != "search" {
                return Ok(serde_json::json!({}));
            }
            let mode = words.iter().position(|word| word == "--mode").unwrap() + 1;
            let more = words.iter().any(|word| word == "--cursor");
            let input: serde_json::Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
            seen.lock().unwrap().push(format!(
                "{} {}{}",
                words[mode],
                input["query"].as_str().unwrap(),
                if more { " +" } else { "" }
            ));
            // A list with rows would page by itself, forever.
            let next = (input["query"] != "orbit").then_some("c1");
            Ok(serde_json::json!({"mode": "keyword", "results": [], "next_cursor": next}))
        });
        let calls = || std::mem::take(&mut *calls.lock().unwrap());
        split_meeting(&state, "Synthetic orbit planning", cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(&data).unwrap();
        cx.update(|cx| crate::ui_state::install(&data, cx));
        let clock = cx.executor();
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        state.update(visual, |state, cx| {
            state.set_config(search_server(SERVER), cx);
            state.toggle_keywords_only(cx);
        });
        visual.run_until_parked();

        let focus = |visual: &mut gpui::VisualTestContext, toolbar: bool| {
            visual.update(|window, cx| {
                main.update(cx, |main, cx| {
                    if toolbar {
                        main.focus_toolbar_search(window, cx);
                    } else {
                        main.library
                            .update(cx, |view, cx| view.focus_search(window, cx));
                    }
                });
            });
        };
        let type_words = |visual: &mut gpui::VisualTestContext, toolbar, words: &str| {
            focus(visual, toolbar);
            visual.simulate_input(words);
        };
        let settle = |visual: &mut gpui::VisualTestContext| {
            for _ in 0..2 {
                clock.advance_clock(crate::views::search::DEBOUNCE);
                visual.run_until_parked();
            }
        };
        let press = |visual: &mut gpui::VisualTestContext, toggle| {
            kit::dialog_gate::draw(visual);
            let button = visual.debug_bounds(toggle).unwrap();
            visual.simulate_click(button.center(), Default::default());
            visual.run_until_parked();
        };
        let travel = |visual: &mut gpui::VisualTestContext, forward| {
            visual.update(|window, cx| {
                main.update(cx, |main, cx| main.navigate_history(forward, window, cx));
            });
            visual.run_until_parked();
        };
        // Every call made meanwhile, in one mode for one text.
        let only = |calls: Vec<String>, expected: &str| {
            assert!(!calls.is_empty(), "{expected} was not searched");
            let stray: Vec<_> = calls
                .iter()
                .filter(|call| call.trim_end_matches(" +") != expected)
                .collect();
            assert!(stray.is_empty(), "{stray:?} instead of {expected}");
        };
        // The words in both fields, the ones searched for, and the focus.
        let fields = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                let main = main.read(cx);
                let toolbar = main.toolbar_search.read(cx);
                (
                    toolbar.value().to_string(),
                    main.library.read(cx).filters(cx).text,
                    state.read(cx).search().query().text.clone(),
                    toolbar.focus_handle(cx).is_focused(window),
                    main.library.read(cx).search_has_focus(window, cx),
                )
            })
        };
        let empty = |toolbar: bool| (String::new(), String::new(), None, toolbar, !toolbar);
        let route = |visual: &gpui::VisualTestContext| {
            state.read_with(visual, |state, _| state.route().clone())
        };
        // Everything that reads a search again without new words.
        let replay = |visual: &mut gpui::VisualTestContext| {
            for step in [None, Some(false), Some(true), Some(true), Some(false)] {
                if let Some(forward) = step {
                    travel(visual, forward);
                }
                state.update(visual, |state, cx| state.refresh_all(cx));
                settle(visual);
                state.update(visual, |state, cx| state.load_more_meetings(cx));
                settle(visual);
            }
        };

        let global_has_more = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                let label = i18n::t_in(Locale::EnUs, Key::LibraryWaitingLoadMore);
                tree.nodes.iter().any(|node| node.name == label)
            })
        };

        // Searched in both fields, each with more to load, then replaced in
        // the toolbar and turned off there before the new words are searched.
        type_words(visual, false, "violet");
        settle(visual);
        calls();
        assert!(state.update(visual, |state, cx| state.load_more_meetings(cx)));
        settle(visual);
        let more = calls();
        assert!(more[0].ends_with(" +"), "{more:?}");
        only(more, "keyword violet");
        type_words(visual, true, "schedule");
        settle(visual);
        only(calls(), "keyword schedule");
        assert!(global_has_more(visual));
        type_words(visual, true, "budget");
        press(visual, TOGGLES[0]);
        let query = String::new();
        assert_eq!(route(visual), Route::Search { query });
        assert_eq!(fields(visual), empty(true));
        assert!(!global_has_more(visual));
        assert!(!state.read_with(visual, |state, _| state.search().has_more()));
        replay(visual);
        assert_eq!(calls(), [] as [String; 0]);

        // New words may go. Turned on, they are searched here at once.
        type_words(visual, true, "agenda");
        settle(visual);
        only(calls(), "auto agenda");
        press(visual, TOGGLES[0]);
        only(calls(), "keyword agenda");

        // The same from the Meetings field, with a Search in the history.
        state.update(visual, |state, cx| state.navigate(Route::Meetings, cx));
        visual.run_until_parked();
        type_words(visual, false, "violet");
        settle(visual);
        only(calls(), "keyword violet");
        type_words(visual, false, "budget");
        main.update(visual, |main, cx| {
            // What a deletion can leave behind when Settings stays open.
            main.history_target = Some(HistoryEntry {
                route: Route::Meetings,
                review_tab: None,
                list: Some(main.library.read(cx).place(cx)),
                meeting_dir: None,
            });
        });
        press(visual, TOGGLES[1]);
        assert!(main.read_with(visual, |main, _| main.history_target.is_none()));
        assert_eq!(route(visual), Route::Meetings);
        assert_eq!(fields(visual), empty(false));
        assert_eq!(shown(visual), [false, false]);
        replay(visual);
        assert_eq!(calls(), [] as [String; 0]);

        // The matches go at once, not when the whole list has been read.
        state.update(visual, |state, cx| {
            state.toggle_keywords_only(cx);
            state.navigate(Route::Meetings, cx);
        });
        type_words(visual, false, "orbit");
        settle(visual);
        only(calls(), "keyword orbit");
        let listed = |visual: &gpui::VisualTestContext| {
            main.read_with(visual, |main, cx| {
                let search = state.read(cx).search();
                (search.results().len(), main.library.read(cx).has_meetings())
            })
        };
        assert_eq!(listed(visual), (1, true));
        state.update(visual, |state, cx| state.toggle_keywords_only(cx));
        assert_eq!(listed(visual), (0, false));
        settle(visual);
        assert_eq!(listed(visual), (1, true));

        // The lock stays closed while an input method composes a word in
        // either field, so the word cannot arrive after it opened.
        press(visual, TOGGLES[0]);
        let word = "\u{4e88}\u{5b9a}";
        let compose = |visual: &mut gpui::VisualTestContext, toolbar, commit| {
            visual.update(|window, cx| {
                use gpui::EntityInputHandler as _;
                let main = main.read(cx);
                let input = if toolbar {
                    main.toolbar_search.clone()
                } else {
                    main.library.read(cx).test_search_input().clone()
                };
                input.update(cx, |input, cx| {
                    if commit {
                        input.replace_text_in_range(None, word, window, cx);
                    } else {
                        input.replace_and_mark_text_in_range(None, word, None, window, cx);
                    }
                });
            });
        };
        for toolbar in [false, true] {
            focus(visual, toolbar);
            compose(visual, toolbar, false);
            press(visual, TOGGLES[0]);
            settle(visual);
            assert!(state.read_with(visual, |state, cx| state.keywords_only(cx)));
            compose(visual, toolbar, true);
            settle(visual);
            only(calls(), &format!("keyword {word}"));
        }
        press(visual, TOGGLES[0]);
        assert!(!state.read_with(visual, |state, cx| state.keywords_only(cx)));
        replay(visual);
        assert_eq!(calls(), [] as [String; 0]);
    }
}
