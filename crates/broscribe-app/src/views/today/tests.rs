#[cfg(test)]
mod cases {
    use std::cell::Cell;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::{Arc, Mutex};

    use broscribe_core::calendar::EventRecordingPolicy;
    use broscribe_core::config::{Config, ReadingSize};
    use broscribe_core::schema::{Meeting, Participant, Person, ProcessingStatus, Source};
    use broscribe_core::{Library, MeetingId, PersonId};
    use broscribe_integrations::calendar::upcoming::{
        PolicySource, SavedChoice, UpcomingCalendar, UpcomingEvent,
    };
    use broscribe_ipc::{
        Call, CaptureAccess, CapturePermission, DaemonState, Event, IpcError, SavedRecording,
        StoppedRecording, StoppedRecordingState,
    };
    use broscribe_platform::{
        fakes::{FakeBrowserLauncher, FakePaths},
        resolve_paths,
    };
    use chrono::{DateTime, TimeDelta, Utc};
    use gpui::{
        AppContext as _, Entity, KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext,
        VisualTestContext,
    };
    use serde_json::{Value, json};

    use super::super::{
        Calendar, Capture, Feedback, LibraryRows, Live, RecordingCommand, Saving, SavingPhase,
        TodayView,
    };
    use crate::daemon::{DaemonClient, EventStream, Transport};
    use crate::i18n::{self, Key, Locale};
    use crate::state::{AppState, Route};
    use crate::ui::a11y_tree;

    fn state(cx: &mut TestAppContext, dir: &Path) -> Entity<AppState> {
        cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    resolve_paths(&FakePaths::new(dir)).unwrap(),
                    Config::default(),
                    Library::open(dir.join("library")).unwrap(),
                    dir.join("no-cli"),
                ),
                cx,
            )
        })
    }

    fn press(visual: &mut VisualTestContext, key: &'static str) {
        let keystroke = Keystroke::parse(key).unwrap();
        visual.simulate_event(KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(KeyUpEvent { keystroke });
    }

    fn permission_granted() -> CaptureAccess {
        CaptureAccess {
            microphone: CapturePermission::Granted,
            system_audio: CapturePermission::Granted,
        }
    }

    #[test]
    fn short_recurring_voices_stay_out_of_needs_you_until_actionable() {
        use broscribe_core::SpeakerId;
        use broscribe_core::schema::{
            Centroid, Meeting, ProcessingStatus, Segment, Source, Speaker,
        };

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let mut config = Config::default();
        for index in 0..2 {
            let start = (Utc::now() - TimeDelta::days(index)).fixed_offset();
            let mut meeting = Meeting::new(MeetingId::random(), Source::Import, start);
            meeting.title = Some(format!("Fictional review session {index}"));
            meeting.processing.status = ProcessingStatus::Done;
            meeting.duration_s = 1.0;
            let speaker = SpeakerId::new(1).unwrap();
            let mut voice = Speaker::new(speaker, "system");
            voice.talk_s = 1.0;
            voice.centroid = Some(Centroid::new(
                &config.profile.speaker_embedding,
                &[0.6, 0.8],
                1,
            ));
            meeting.speakers.push(voice);
            meeting.segments.push(Segment {
                original_text: None,
                id: 1,
                track: "system".to_owned(),
                speaker: Some(speaker),
                start: 0.0,
                end: 1.0,
                text: "Fictional words.".into(),
                words: Vec::new(),
                speech_overlap: Vec::new(),
            });
            broscribe_core::ops::with_index(&lib, |tx, index| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        }

        let review = broscribe_core::ops::review_work(&lib, &config).unwrap();
        assert_eq!(review.queue.groups.unwrap().len(), 1);
        assert!(review.queue.entries.iter().all(|entry| entry.too_short));
        let rows = LibraryRows::read(&lib, &config, true, Locale::EnUs).unwrap();
        assert!(rows.review.is_empty());
        // Only today's meeting is displayed. The review count below spans both days.
        assert!(rows.recorded_today);
        assert_eq!(rows.recent.len(), 1);
        assert_eq!(
            rows.recent[0].hit.title.as_deref(),
            Some("Fictional review session 0")
        );
        for recent in &rows.recent {
            assert_eq!(recent.hit.row.unnamed_voice_count, Some(0));
            assert_eq!(recent.hit.row.short_voice_count, Some(1));
        }

        config.set_review_min_speech_s(2.0).unwrap();
        let rows = LibraryRows::read(&lib, &config, true, Locale::EnUs).unwrap();
        assert_eq!(rows.review.len(), 1);
        assert_eq!(rows.speakers_to_check, 2);
        assert_eq!(
            rows.review[0].display_in(Locale::EnUs).0,
            "1 speaker to check"
        );
        for recent in &rows.recent {
            assert_eq!(recent.hit.row.unnamed_voice_count, Some(1));
            assert_eq!(recent.hit.row.short_voice_count, Some(0));
        }
    }

    #[test]
    fn my_items_follow_the_profile_files_before_the_index() {
        use broscribe_core::schema::{Meeting, Person, Source};
        use broscribe_core::{PersonId, index::Index, paths::PERSON_MD};

        let (dir, edited) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let lib = Library::open(dir.path()).unwrap();
        let edited = Library::open(edited.path()).unwrap();
        let mut people =
            ["Arden Example", "Robin Example"].map(|name| Person::new(PersonId::random(), name));
        people[0].is_self = true;
        let now = Utc::now().fixed_offset();
        let mut meeting = Meeting::new(MeetingId::random(), Source::Import, now);
        meeting.enrichment = serde_json::from_value(json!({
            "provider": "synthetic",
            "created_at": now,
            "actions": [
                {"id": "a", "text": "Water the garden", "owner_name": "Arden Example"},
                {"id": "b", "text": "Order seeds", "owner_name": "Robin Example"},
                {"id": "c", "text": "Paint the gate", "owner_name": "Robin Example"},
            ],
        }))
        .unwrap();
        lib.write(|tx| {
            for person in &people {
                tx.save_person(person)?;
            }
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            Index::rebuild(tx)
        })
        .unwrap();
        let mine = || {
            let rows = LibraryRows::read(&lib, &Config::default(), false, Locale::EnUs).unwrap();
            rows.actions.total
        };
        assert_eq!(mine(), 1);

        // The profiles change outside BroScribe, so nothing asks for a repair.
        for person in &mut people {
            person.is_self = !person.is_self;
            edited.write(|tx| tx.save_person(person)).unwrap();
            let file = |lib: &Library| lib.person_dir(&person.id).join(PERSON_MD);
            std::fs::copy(file(&edited), file(&lib)).unwrap();
        }
        assert_eq!(mine(), 2);
    }

    #[gpui::test]
    fn fresh_profile_mounts_today_in_the_main_window(cx: &mut TestAppContext) {
        use crate::ui::MainWindow;
        use crate::views::setup::SetupDeps;
        use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let (_, visual) = cx.add_window_view(|window, cx| {
            MainWindow::new(
                state.clone(),
                SetupDeps {
                    mic: Arc::new(FakeMicCapture::new(16_000)),
                    system: Arc::new(FakeSystemInfo::default()),
                },
                window,
                cx,
            )
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(state.read(cx).route(), &Route::Today);
            assert_eq!(tree.read(tree.find("content-area")), ("Main", "Today"));
            tree.assert_heading("today-next", 2);
            tree.assert_heading("today-recent", 2);
        });
    }

    #[gpui::test]
    fn today_defaults_to_home_with_named_empty_state_and_saving_visors(cx: &mut TestAppContext) {
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        state.read_with(cx, |state, _| assert_eq!(state.route(), &Route::Today));
        let (view, visual) = cx.add_window_view(|_, cx| TodayView::new(state.clone(), cx));
        view.update(visual, |view, cx| {
            view.rows = Some(LibraryRows::default());
            view.review_count = Some(0);
            view.capture = Capture {
                connected: true,
                access: permission_granted(),
                saving: vec![
                    Saving {
                        id: "workshop".into(),
                        title: "Workshop planning".into(),
                        phase: SavingPhase::Queued,
                        status: "Queued".into(),
                        detail: None,
                        conflict_paths: None,
                        meeting: None,
                    },
                    Saving {
                        id: "garden".into(),
                        title: "Garden planning".into(),
                        phase: SavingPhase::Transcribing,
                        status: "Transcribing · 42%".into(),
                        detail: None,
                        conflict_paths: None,
                        meeting: None,
                    },
                ],
                ..Capture::default()
            };
            view.calendar = Calendar::Current(UpcomingCalendar {
                read_at: Utc::now(),
                sources: vec![],
                events: vec![],
            });
            cx.notify();
        });
        visual.update(|window, cx| {
            window.set_rem_size(gpui::px(32.));
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.assert_heading("today-next", 2);
            tree.assert_heading("today-recent", 2);
            for (id, role, name) in [
                ("today-now", "Group", "Now"),
                (
                    "today-saving-visor-workshop",
                    "Status",
                    "Queued. Workshop planning",
                ),
                (
                    "today-saving-visor-garden",
                    "Status",
                    "Transcribing · 42%. Garden planning",
                ),
                ("today-connect-calendar", "Button", "Connect a calendar"),
                ("today-empty-import", "Button", "Import a recording…"),
            ] {
                assert_eq!(tree.read(tree.find(id)), (role, name));
            }
            assert!(tree.all("today-needs").is_empty());
            assert!(tree.all("today-actions").is_empty());
            assert!(tree.all("today-start").is_empty());
            for (locale, ready, connect) in [
                (
                    Locale::FrFr,
                    "Prêt à enregistrer",
                    "Connecter un calendrier",
                ),
                (Locale::PtBr, "Pronto para gravar", "Conectar um calendário"),
            ] {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.read(tree.find("today-capture-visor"))
                        .1
                        .starts_with(ready)
                );
                assert!(tree.read(tree.find("today-connect-calendar")).1 == connect);
            }
        });

        // A new automatic-stop generation can arrive while Keep is in flight.
        view.update(visual, |view, cx| {
            view.capture.live = Some(Live {
                id: "orbit".into(),
                title: None,
                status: broscribe_ipc::RecordingStatus::Recording,
                auto_stop: Default::default(),
            });
            view.recording_feedback.insert(
                "orbit".into(),
                Feedback::AgentFailed(
                    Key::FeedbackTodayKeep,
                    IpcError::new(
                        "stale_binding",
                        "automatic stop changed meanwhile; read it again",
                    ),
                ),
            );
            cx.notify();
        });
        visual.update(|window, cx| {
            for locale in Locale::ALL {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                let (_, refusal) = tree.read(tree.find("today-recording-feedback-orbit"));
                assert!(refusal.ends_with(i18n::t_in(locale, Key::FeedbackAgentStaleBinding)));
            }
        });
    }

    #[gpui::test]
    fn idle_start_recording_paints_the_red_dot(cx: &mut TestAppContext) {
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let (_, visual) = cx.add_window_view(|_, cx| {
            let mut view = TodayView::new(state, cx);
            view.capture.connected = true;
            view.capture.access = permission_granted();
            view
        });
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("today-start")),
                ("Button", "Start recording")
            );
        });
        let dot = visual.debug_bounds("record-dot").unwrap();
        visual.update(|window, cx| {
            let red = crate::ui::brand::brand(cx).recording;
            assert!(window.painted_quads().iter().any(|quad| {
                quad.bounds == dot.scale(window.scale_factor()) && quad.background == red.into()
            }));
        });
    }

    #[gpui::test]
    fn recent_distinguishes_missing_and_unhealthy_indexes_from_an_empty_library(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::index::Index;
        use broscribe_core::schema::{Meeting, Source};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let library = state.read_with(cx, |state, _| state.library().clone());
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state.clone(), cx);
            view.set_active(true, window, cx);
            view
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.find("today-empty-title");
        });

        let meeting = Meeting::new(
            MeetingId::random(),
            Source::Import,
            Utc::now().fixed_offset(),
        );
        library
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let refresh = |visual: &mut VisualTestContext| {
            state.update(visual, |state, cx| state.refresh_all(cx));
            visual.run_until_parked();
        };
        let assert_index_problem = |visual: &mut VisualTestContext, words: Key, action: Key| {
            for locale in Locale::ALL {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = a11y_tree::draw_and_read(window, cx);
                    assert!(tree.all("today-empty-title").is_empty());
                    assert!(
                        tree.read(tree.find("today-index-attention"))
                            == ("Status", i18n::t(words, cx)),
                        "index warning ({locale:?})"
                    );
                    assert!(
                        tree.read(tree.find("today-index-repair"))
                            == ("Button", i18n::t(action, cx)),
                        "index action ({locale:?})"
                    );
                });
            }
        };
        refresh(visual);
        assert_index_problem(visual, Key::LibraryIndexDamaged, Key::LibraryIndexRepair);
        let index = Index::path(library.root());
        std::fs::remove_file(&index).unwrap();
        refresh(visual);
        assert_index_problem(visual, Key::LibraryIndexMissing, Key::LibraryIndexRebuild);
        visual.update(|_, cx| {
            i18n::apply_locale(Locale::EnUs, cx);
        });
        view.update(visual, |view, cx| view.repair_index(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("today-index-repair-status"))
                    .1
                    .starts_with("Couldn’t repair the library index.")
            );
        });

        std::fs::write(&index, b"synthetic corrupt index").unwrap();
        refresh(visual);
        assert_index_problem(visual, Key::TodayRecentUnreadable, Key::LibraryIndexRebuild);
        assert!(library.load_meeting(&meeting.id).is_ok());
        std::fs::remove_file(&index).unwrap();
        library.write(|tx| Index::rebuild(tx)).unwrap();
        refresh(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("today-index-attention").is_empty());
            let card = &tree.nodes[tree.find(&format!("today-recent-card-{}", meeting.id))];
            assert!(card.name.contains(i18n::t(Key::MeetingImported, cx)));
        });
    }

    #[gpui::test]
    fn actions_shows_five_earliest_due_items_and_counts_all_open_items_owned_by_me(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::PersonId;
        use broscribe_core::index::Index;
        use broscribe_core::schema::{Meeting, Person, Source};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let now = Utc::now().fixed_offset();
        let mut me = Person::new(PersonId::random(), "Arden Example");
        me.is_self = true;
        let mut newest = Meeting::new(MeetingId::random(), Source::Import, now);
        let mut older = Meeting::new(
            MeetingId::random(),
            Source::Import,
            now - TimeDelta::days(1),
        );
        let enrichment = |actions| {
            serde_json::from_value(json!({
                "provider": "synthetic",
                "created_at": now,
                "actions": actions,
            }))
            .unwrap()
        };
        newest.enrichment = Some(enrichment(
            (0..65)
                .map(|i| {
                    json!({
                        "id": format!("later-{i}"),
                        "text": format!("Unscheduled item {i}"),
                        "owner_name": me.name,
                    })
                })
                .collect::<Vec<Value>>(),
        ));
        let mut actions: Vec<_> = (1..=6)
            .rev()
            .map(|i| {
                json!({
                    "id": format!("due-{i}"),
                    "text": format!("Due item {i}"),
                    "owner_name": me.name,
                    "due": format!("2050-01-0{i}"),
                })
            })
            .collect();
        actions.extend([
            json!({
                "id": "closed",
                "text": "Completed item",
                "owner_name": me.name,
                "status": "done",
                "due": "2049-01-01",
            }),
            json!({
                "id": "foreign",
                "text": "Someone else’s item",
                "owner_name": "Robin Example",
                "due": "2049-01-01",
            }),
        ]);
        older.enrichment = Some(enrichment(actions));
        lib.write(|tx| {
            tx.save_person(&me)?;
            for meeting in [&newest, &older] {
                tx.create_meeting_dir(meeting)?;
                tx.save_meeting(meeting)?;
            }
            Index::rebuild(tx)
        })
        .unwrap();
        let (_, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state.clone(), cx);
            view.set_active(true, window, cx);
            view
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("today-all-actions")),
                ("Button", "All action items"),
            );
            assert!(tree.nodes.iter().any(|node| node.name == "71 open items"));
            for i in 0..5 {
                let (_, name) = tree.read(tree.find(&format!("today-action-text-{i}")));
                assert_eq!(name, format!("Due item {}", i + 1));
            }
            assert!(tree.all("today-action-row-5").is_empty());
        });
    }

    #[gpui::test]
    fn stale_day_refuses_toggles_and_a_saved_warning_lasts_until_repair(cx: &mut TestAppContext) {
        use crate::views::actions::data::Edit;
        use broscribe_core::schema::{ActionStatus, Meeting, Source};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let now = chrono::Local::now();
        let mut meeting = Meeting::new(MeetingId::random(), Source::Import, now.fixed_offset());
        meeting.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "synthetic", "created_at": now,
                "actions": [{"id":"a1","text":"Check the calendar","due":now.date_naive()}],
            }))
            .unwrap(),
        );
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state, cx);
            view.set_active(true, window, cx);
            view
        });
        visual.run_until_parked();
        let item = view.read_with(visual, |v, _| {
            v.rows.as_ref().unwrap().actions.today[0].clone()
        });
        let yesterday = view.update(visual, |view, cx| {
            // The same date in another time zone is another day too.
            view.library_version.as_mut().unwrap().day.1 = None;
            let shown = view.library_version.clone();
            view.save_action(shown.as_ref(), Edit::toggle(&item), false, cx);
            assert!(view.action_write.is_none());
            view.library_version.as_mut().unwrap().day.0 = now.date_naive().pred_opt().unwrap();
            let shown = view.library_version.clone();
            view.save_action(shown.as_ref(), Edit::toggle(&item), false, cx);
            assert!(view.action_write.is_none());
            assert_eq!(
                view.action_feedback.unwrap().1,
                crate::i18n::Key::ActionsListRefreshed
            );
            // The refresh started, but the new day's rows haven't arrived yet.
            view.save_action(shown.as_ref(), Edit::toggle(&item), false, cx);
            assert!(view.action_write.is_none());
            shown
        });
        visual.run_until_parked();
        crate::test_support::reject_meeting_index_updates(&lib);
        view.update(visual, |view, cx| {
            // A queued click from yesterday can arrive after the new read.
            view.save_action(yesterday.as_ref(), Edit::toggle(&item), false, cx);
            assert!(view.action_write.is_none());
            let shown = view.library_version.clone();
            view.save_action(shown.as_ref(), Edit::toggle(&item), false, cx);
        });
        visual.run_until_parked();
        let saved = lib.load_meeting(&meeting.id).unwrap();
        assert_eq!(
            saved.enrichment.unwrap().actions[0].status,
            ActionStatus::Done
        );
        view.update(visual, |view, cx| {
            view.library_version.as_mut().unwrap().day.0 = now.date_naive().pred_opt().unwrap();
            view.sync_library(false, cx);
        });
        visual.run_until_parked();
        view.read_with(visual, |view, _| {
            assert!(view.rows.is_none() && view.action_undo.is_none());
            assert_eq!(
                view.action_feedback.unwrap().1,
                crate::i18n::Key::ActionsSavedPending
            );
        });
        let tree = visual.update(a11y_tree::draw_and_read);
        tree.find("today-index-attention");
        tree.find("today-action-status");

        use broscribe_core::index::Index;
        rusqlite::Connection::open(Index::path(lib.root()))
            .unwrap()
            .execute_batch("DROP TRIGGER reject_update")
            .unwrap();
        lib.write(Index::repair_pending).unwrap();
        view.update(visual, |view, cx| {
            view.state.update(cx, |state, cx| state.refresh_all(cx));
        });
        visual.run_until_parked();
        let tree = visual.update(a11y_tree::draw_and_read);
        assert!(tree.all("today-index-attention").is_empty());
        assert!(tree.all("today-action-status").is_empty());
    }

    #[gpui::test]
    fn returning_to_today_repairs_manual_actions_and_clears_the_warning(cx: &mut TestAppContext) {
        use crate::views::actions::data::Edit;
        use broscribe_core::{index::Index, manual_actions, ops};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let lib = state.read_with(cx, |state, _| state.library().clone());
        ops::with_index(&lib, |tx, index| {
            manual_actions::create(
                tx,
                index,
                manual_actions::Create {
                    text: "Check the schedule".into(),
                    due: Some(chrono::Local::now().date_naive()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state, cx);
            view.set_active(true, window, cx);
            view
        });
        visual.run_until_parked();
        let db = rusqlite::Connection::open(Index::path(lib.root())).unwrap();
        db.execute_batch(
            "CREATE TRIGGER reject_update BEFORE INSERT ON manual_actions
            BEGIN SELECT RAISE(FAIL, 'temporary index failure'); END;",
        )
        .unwrap();
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                let edit = Edit::toggle(&view.rows.as_ref().unwrap().actions.today[0]);
                let shown = view.library_version.clone();
                view.save_action(shown.as_ref(), edit, false, cx);
                view.set_active(false, window, cx);
            })
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                assert_eq!(
                    view.action_feedback.unwrap().1,
                    crate::i18n::Key::ActionsSavedPending
                );
                view.set_active(true, window, cx);
            })
        });
        visual.run_until_parked();
        // The first return still hits the fault. The next visit must retry
        // even though no meeting or person changed in between.
        visual
            .update(a11y_tree::draw_and_read)
            .find("today-action-read-error-retry");
        visual.update(|window, cx| {
            view.update(cx, |view, cx| view.set_active(false, window, cx));
        });
        db.execute_batch("DROP TRIGGER reject_update").unwrap();
        visual.update(|window, cx| {
            view.update(cx, |view, cx| view.set_active(true, window, cx));
        });
        visual.run_until_parked();
        view.read_with(visual, |view, _| {
            let rows = view.rows.as_ref().unwrap();
            assert!(!rows.action_error && rows.actions.today.is_empty());
            assert!(view.action_feedback.is_none());
        });
    }

    struct TestAgent {
        agenda: UpcomingCalendar,
        calls: Mutex<Vec<Call>>,
    }

    #[gpui::test]
    fn largest_today_keeps_needs_and_actions_before_scrollable_recent(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        use broscribe_core::index::Index;
        use broscribe_core::schema::{
            Assignment, Meeting, Person, ProcessingStatus, Segment, Source, Speaker, Suggestion,
        };
        use broscribe_core::{PersonId, SpeakerId};
        use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};
        use gpui::component::Root;
        use gpui::px as pixels;

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let (data, library) = state.read_with(cx, |state, _| {
            (state.paths().data_dir.clone(), state.library().clone())
        });
        let (saved, ()) = Config::update(&data, |config| {
            config.appearance.reading_size = ReadingSize::Largest;
            config
                .setup
                .completed_steps
                .push(crate::views::setup::ASSISTANT_DONE.into());
            Ok(())
        })
        .unwrap();
        let mut me = Person::new(PersonId::random(), "");
        me.is_self = true;
        let guest = Person::new(PersonId::random(), "Me");
        let now = Utc::now();
        let id = MeetingId::parse("m-7635ab").unwrap();
        let mut meeting = Meeting::new(id, Source::Import, now.fixed_offset());
        meeting.title = Some("Synthetic observatory planning".into());
        meeting.processing.status = ProcessingStatus::Done;
        meeting.duration_s = 70.;
        for (number, start) in [(1, 0.), (2, 35.)] {
            let speaker = SpeakerId::new(number).unwrap();
            let mut voice = Speaker::new(speaker, "system");
            voice.talk_s = 35.;
            if number == 2 {
                voice.assignment = Assignment::Suggested;
                voice.suggestion = Some(Suggestion {
                    person_id: guest.id.clone(),
                    score: 0.75,
                });
            }
            meeting.speakers.push(voice);
            meeting.segments.push(Segment {
                original_text: None,
                id: number,
                track: "system".into(),
                speaker: Some(speaker),
                start,
                end: start + 35.,
                text: "Synthetic voice that needs a name.".into(),
                words: vec![],
                speech_overlap: vec![],
            });
        }
        meeting.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "synthetic",
                "created_at": now,
                "line_people": {"P1": me.id},
                "actions": (0..3).map(|i| json!({
                    "id": format!("fixture-{i}"),
                    "text": format!("Prepare the observing plan for station {i}"),
                    "owner_name": "P1",
                    "due": format!("2050-01-0{}", i + 1),
                })).collect::<Vec<_>>(),
            }))
            .unwrap(),
        );
        library
            .write(|tx| {
                tx.save_person(&me)?;
                tx.save_person(&guest)?;
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Index::rebuild(tx)
            })
            .unwrap();
        let daemon = cx.update(|cx| {
            DaemonClient::detached(
                Arc::new(TestAgent {
                    agenda: UpcomingCalendar {
                        read_at: now,
                        sources: vec![],
                        events: vec![],
                    },
                    calls: Mutex::default(),
                }),
                cx,
            )
        });
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
            daemon.panel.access = permission_granted();
        });
        state.update(cx, |state, cx| {
            state.set_config(saved.clone(), cx);
            state.attach_daemon(daemon, cx);
            state.refresh_review_count(cx);
        });
        let rows = LibraryRows::read(&library, &saved, true, Locale::EnUs).unwrap();
        assert_eq!(
            rows.review
                .iter()
                .map(|r| r.display_in(Locale::EnUs).0)
                .collect::<Vec<_>>(),
            vec!["Is this Me?", "2 speakers to check"]
        );
        assert_eq!(rows.recent[0].hit.row.unnamed_voice_count, Some(2));
        assert_eq!(
            broscribe_core::ops::meeting_voice_review(&library, &saved, &meeting)
                .unwrap()
                .needs_names
                .len(),
            2
        );
        let (width, height) = (pixels(1440.), pixels(900.));
        let handle = cx.open_window(gpui::size(width, height), |window, cx| {
            let main = cx.new(|cx| {
                crate::ui::MainWindow::new(
                    state.clone(),
                    crate::views::setup::SetupDeps {
                        mic: Arc::new(FakeMicCapture::new(16_000)),
                        system: Arc::new(FakeSystemInfo::default()),
                    },
                    window,
                    cx,
                )
            });
            Root::new(main, window, cx)
        });
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(window.rem_size(), pixels(32.));
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("today-review-row-1")),
                ("Label", "2 speakers to check")
            );
            tree.find("today-review-action-0");
            tree.find("today-review-action-1");
            tree.find("today-action-text-2");
            tree.find(&format!("today-recent-card-{}", meeting.id));
        });
        let page = visual.debug_bounds("today-page").unwrap();
        let actions = visual.debug_bounds("today-actions-section").unwrap();
        let recent = visual.debug_bounds("today-recent-section").unwrap();
        let next = visual.debug_bounds("today-next-section").unwrap();
        let needs = visual.debug_bounds("today-needs-section").unwrap();
        assert!(next.bottom() <= needs.top(), "{next:?}, {needs:?}");
        assert!(needs.right() <= actions.left(), "{needs:?}, {actions:?}");
        assert!(needs.bottom() <= recent.top(), "{needs:?}, {recent:?}");
        assert!(actions.bottom() <= recent.top(), "{actions:?}, {recent:?}");
        assert!(needs.top() >= page.top() && needs.top() < page.bottom());
        assert!(actions.top() >= page.top() && actions.top() < page.bottom());

        let title_id = "today-recent-card-m-7635ab-title";
        let title = visual.debug_bounds(title_id).unwrap();
        assert!(recent.contains(&title.origin) && title.bottom() <= recent.bottom());
        assert!(
            title.bottom() > page.bottom(),
            "The populated fixture must exercise scrolling to Recent: {title:?} in {page:?}"
        );
        visual.simulate_event(gpui::ScrollEvent {
            position: page.center(),
            delta: gpui::ScrollDelta::Pixels(gpui::point(pixels(0.), page.top() - title.top())),
            ..Default::default()
        });
        visual.refresh().unwrap();
        let title = visual.debug_bounds(title_id).unwrap();
        assert!(
            page.contains(&title.origin) && title.bottom() <= page.bottom(),
            "Recent title {title:?} must scroll into the Today viewport {page:?}"
        );
        // A saved name of “Me” and the implicit profile label are independent.
        for (locale, question, owner) in [
            (Locale::PtBr, "É Me?", "Eu"),
            (Locale::FrFr, "Est-ce Me ?", "Moi"),
        ] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.read(tree.find("today-review-row-0")).1 == question,
                    "literal name ({locale:?})"
                );
                assert!(
                    tree.read(tree.find("today-action-owner-0")).1 == owner,
                    "self owner ({locale:?})"
                );
            });
        }
    }

    #[gpui::test]
    fn integ15_today_tab_reveals_recent_meetings(cx: &mut TestAppContext) {
        use broscribe_core::schema::{Meeting, Source};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let library = state.read_with(cx, |state, _| state.library().clone());
        for i in 0..3 {
            let mut meeting = Meeting::new(
                MeetingId::random(),
                Source::Import,
                Utc::now().fixed_offset(),
            );
            meeting.title = Some(format!("Fictional Tab meeting {i}"));
            broscribe_core::ops::with_index(&library, |tx, index| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
        }
        let (view, visual) = crate::ui::kit::root_window(cx, 800., 650., |_, cx| {
            cx.new(|cx| TodayView::new(state, cx))
        });
        view.update(visual, |view, cx| {
            view.rows =
                Some(LibraryRows::read(&library, &Config::default(), true, Locale::EnUs).unwrap());
            cx.notify();
        });
        let required = [0, 1, 2].map(|i| format!("Open Fictional Tab meeting {i}"));
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            crate::ui::kit::use_text_size(visual, size);
            crate::ui::kit::assert_tab_region(
                visual,
                &format!("Today at {size:?}"),
                "today-page",
                &required.each_ref().map(String::as_str),
            );
        }
    }

    #[gpui::test]
    fn recent_preview_paints_at_most_two_lines_and_describes_the_full_excerpt(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::config::ReadingSize;
        use broscribe_core::index::Index;
        use broscribe_core::schema::{Meeting, Source};

        const EXCERPT: &str = "The observing schedule includes independent calibration passes for every telescope in the northern hemisphere. Volunteers will compare measurements at sunrise and send the resulting charts.";
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let library = state.read_with(cx, |state, _| state.library().clone());
        let now = Utc::now().fixed_offset();
        let mut meeting = Meeting::new(
            MeetingId::parse("m-7855ab").unwrap(),
            Source::Recording,
            now,
        );
        meeting.title = Some("Synthetic observatory report".into());
        meeting.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "synthetic",
                "created_at": now,
                "summary": format!("Voice 1 · {{{{P1}}}} · {EXCERPT}"),
            }))
            .unwrap(),
        );
        library
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                Index::rebuild(tx)
            })
            .unwrap();
        let (_, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state, cx);
            view.set_active(true, window, cx);
            view
        });
        visual.simulate_resize(gpui::size(1440., 900.).map(gpui::px));
        visual.run_until_parked();
        for reading in [ReadingSize::Standard, ReadingSize::Largest] {
            for (locale, open, summary, unknown) in [
                (Locale::EnUs, "Open", "Summary", "Unknown"),
                (Locale::PtBr, "Abrir", "Resumo", "Desconhecido"),
                (Locale::FrFr, "Ouvrir", "Résumé", "Inconnu"),
            ] {
                let max_height = visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    crate::ui::apply_reading_size(reading, cx);
                    let rem = gpui::Pixels::from(16.) * reading.scale();
                    window.set_rem_size(rem);
                    let tree = a11y_tree::draw_and_read(window, cx);
                    let card = &tree.nodes[tree.find("today-recent-card-m-7855ab")];
                    assert!(
                        card.name
                            .starts_with(&format!("{open} Synthetic observatory report")),
                        "open ({locale:?})"
                    );
                    assert!(
                        card.name.contains(i18n::t(Key::MeetingRecorded, cx)),
                        "source ({locale:?})"
                    );
                    assert!(
                        card.description == format!("{summary} · Voice 1 · {unknown} · {EXCERPT}"),
                        "summary ({locale:?})"
                    );
                    assert_eq!(window.rem_size(), rem);
                    rem * 2.5
                });
                let preview = visual
                    .debug_bounds("today-recent-card-m-7855ab-preview")
                    .unwrap();
                assert!(
                    preview.size.height <= max_height,
                    "more than two lines ({locale:?}, {reading:?})"
                );
            }
        }
    }

    impl Transport for TestAgent {
        fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
            unreachable!("test client has no subscription pump")
        }

        fn call(&self, call: Call) -> Result<Value, IpcError> {
            let value = match &call {
                Call::CalendarUpcoming { .. } => serde_json::to_value(&self.agenda).unwrap(),
                // A call can be detected between opening the chooser and saving.
                Call::CalendarPolicyOverride {
                    policy: EventRecordingPolicy::Auto,
                    ..
                } => {
                    self.calls.lock().unwrap().push(call);
                    return Err(IpcError::new("already_detected", "/synthetic/private"));
                }
                // This hold is silent at save time. The next agenda can already differ.
                Call::CalendarPolicyOverride { .. } => {
                    json!({"policy_label": "Won’t record automatically"})
                }
                Call::RecordRetry { .. }
                | Call::CalendarPolicyClear { .. }
                | Call::CalendarPolicySeries { .. } => json!({}),
                other => panic!("unexpected call {other:?}"),
            };
            self.calls.lock().unwrap().push(call);
            Ok(value)
        }
    }

    #[gpui::test]
    fn r74_saved_session_actions_require_a_current_match_at_render_and_activation(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::activity::{
            ActivityAction, ActivityItem, ActivityKind, ActivityMeeting, ActivityProgress,
            ActivityState, ActivityVerb, FINAL_SAVE_FAILED,
        };

        use broscribe_core::schema::{Meeting, Source};

        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui::theme::apply_theme_choice(broscribe_core::config::ThemeChoice::Light, cx);
        });
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let meeting = MeetingId::parse("m-22bc04").unwrap();
        let now = Utc::now();
        // The published recording has no title. Activity supplies an English
        // fallback, while the journal still has its original title.
        let published = Meeting::new(meeting.clone(), Source::Recording, now.fixed_offset());
        let library = state.read_with(cx, |state, _| state.library().clone());
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&published)?;
            tx.save_meeting(&published)?;
            index.upsert_meeting(tx, &published)
        })
        .unwrap();
        let mut report: DaemonState = serde_json::from_value(json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": state.read_with(cx, |state, _| state.library().root().canonicalize().unwrap()),
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        report.stopped.push(StoppedRecording {
            session_id: "failed".into(),
            title: None,
            tags: vec![],
            stopped_at: now,
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Failed {
                error: Some(format!(
                    "{} The recording audio was kept.\n/synthetic/library/2026/12/conflict-m-22bc04",
                    broscribe_ipc::recording_words::RECORDING_FOLDER_CONFLICT
                )),
            },
        });
        report.stopped.push(StoppedRecording {
            session_id: "final-save".into(),
            title: Some("Journal workshop title".into()),
            state: StoppedRecordingState::Failed {
                error: Some(broscribe_core::activity::FINAL_SAVE_KEPT_CAPTURE.into()),
            },
            ..report.stopped[0].clone()
        });
        report.saved.push(SavedRecording {
            session_id: "saved".into(),
            meeting_id: meeting.to_string(),
            title: None,
            saved_at: now,
        });
        let agent = Arc::new(TestAgent {
            agenda: UpcomingCalendar {
                read_at: now,
                sources: vec![],
                events: vec![],
            },
            calls: Mutex::default(),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
            daemon.panel.stopped = report.stopped.clone();
            daemon.panel.saved = report.saved.clone();
        });
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state.clone(), cx);
            view.set_active(true, window, cx);
            view
        });
        state
            .read_with(visual, |state, _| state.activity().clone())
            .update(visual, |feed, cx| {
                feed.set_local_items(
                    "test",
                    vec![ActivityItem {
                        id: "final-save-test".into(),
                        kind: ActivityKind::Transcription,
                        label: FINAL_SAVE_FAILED.into(),
                        meeting: Some(ActivityMeeting {
                            id: meeting.clone(),
                            title: "Untitled meeting".into(),
                        }),
                        target: None,
                        state: ActivityState::Failed,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: String::new(),
                        },
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        started_at: now.fixed_offset(),
                        actions: vec![ActivityAction::cli(
                            ActivityVerb::Retry,
                            ["record", "retry", "--session", "final-save"],
                        )],
                        expires_at: None,
                        related_meetings: vec![],
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: None,
                    }],
                    cx,
                );
            });
        let assert_actions = |visual: &mut VisualTestContext, present: bool| {
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                let (_, failed) = tree.read(tree.find("today-saving-visor-failed"));
                assert!(failed.contains("Couldn't save recording"), "{failed:?}");
                let (_, saved) = tree.read(tree.find("today-saving-visor-final-save"));
                let open = tree
                    .assert_button_label(&format!("today-failed-open-{meeting}"), "Open meeting");
                assert!(open.description == "Untitled meeting");
                let title = if present {
                    &open.description
                } else {
                    "Journal workshop title"
                };
                assert!(saved.contains(title), "{saved:?}");
                assert_ne!(saved.contains("Journal workshop title"), present);
                assert!(
                    failed.contains("/synthetic/library/2026/12/conflict-m-22bc04"),
                    "{failed:?}"
                );
                assert_eq!(
                    tree.read(tree.find("today-copy-conflict-failed")),
                    ("Button", "Copy details")
                );
                let bounds = gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|id| id.to_string() == "today-copy-conflict-failed")
                    })
                    .unwrap()
                    .bounds()
                    .scale(window.scale_factor());
                let brand = crate::ui::brand::brand(cx);
                assert!(
                    window.painted_quads().iter().any(|quad| {
                        quad.bounds == bounds && quad.border_color == brand.visor_accent
                    }),
                    "Copy details must use the visor button style"
                );
                tree.find("today-saving-visor-saved");
                for id in ["today-retry-failed", "today-open-saved-saved"] {
                    assert_eq!(tree.all(id).len(), usize::from(present), "{id}");
                }
            });
        };
        let send = |visual: &mut VisualTestContext, event| {
            daemon.update(visual, |daemon, cx| daemon.received(event, cx));
        };
        assert_actions(visual, false);
        send(visual, Event::State(Box::new(report.clone())));
        assert_actions(visual, true);
        // No new daemon state arrives when the language changes.
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            visual.update(|_, cx| {
                i18n::apply_locale(locale, cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                let title = i18n::t_in(locale, Key::CommonUntitledMeeting);
                let saved = tree.read(tree.find("today-saving-visor-saved")).1;
                assert!(saved.starts_with(i18n::t_in(locale, Key::PanelLiveSaved)));
                assert!(saved.ends_with(title));
                assert!(
                    tree.read(tree.find("today-open-saved-saved")).1
                        == i18n::fmt_in(locale, Key::ActionsOpenNamed, &[("meeting", title)])
                );
                let open = &tree.nodes[tree.find(&format!("today-failed-open-{meeting}"))];
                assert!(
                    open.description == title,
                    "published title in Needs you ({locale:?})"
                );
                assert!(
                    tree.read(tree.find("today-saving-visor-final-save"))
                        .1
                        .contains(title),
                    "published title on Retry ({locale:?})"
                );
                assert!(
                    tree.read(tree.find("today-copy-conflict-failed")).1
                        == i18n::t_in(locale, Key::CommonCopyDetails)
                );
            });
        }
        visual.update(|_, cx| {
            crate::ui::theme::apply_display_preferences(
                broscribe_platform::DisplayPreferences {
                    increase_contrast: true,
                    ..Default::default()
                },
                cx,
            );
        });
        send(visual, Event::Lagged { dropped: 1 });
        assert_actions(visual, false);
        send(visual, Event::State(Box::new(report.clone())));
        assert_actions(visual, true);

        let mut foreign = report.clone();
        foreign.library = other.path().to_string_lossy().into_owned();
        // Invoke the old button callbacks in the same turn as the library
        // change, before the view can consume the update and redraw.
        view.update(visual, |view, cx| {
            assert!(view.capture.saved_session_actions);
            daemon.update(cx, |daemon, cx| {
                daemon.received(Event::State(Box::new(foreign)), cx);
            });
            view.recording_command("failed".into(), RecordingCommand::Retry, cx);
            view.open_saved_meeting("saved", &meeting, cx);
        });
        assert_actions(visual, false);
        state.read_with(visual, |state, _| {
            assert_eq!(state.route(), &Route::Today);
        });
        let retries = || {
            agent
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter_map(|call| match call {
                    Call::RecordRetry { session_id, .. } => Some(session_id.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert!(retries().is_empty());

        send(visual, Event::State(Box::new(report)));
        assert_actions(visual, true);
        view.update(visual, |view, cx| {
            view.recording_command("failed".into(), RecordingCommand::Retry, cx);
            view.open_saved_meeting("saved", &meeting, cx);
        });
        visual.run_until_parked();
        assert_eq!(retries(), ["failed"]);
        state.read_with(visual, |state, _| {
            assert_eq!(state.route(), &Route::Meeting { id: meeting });
        });
    }

    fn person(name: &str, emails: &[&str]) -> Person {
        let mut person = Person::new(PersonId::random(), name);
        person.emails = emails.iter().map(|email| email.to_string()).collect();
        person
    }

    fn guest(email: &str) -> Value {
        json!({"name": "Example Guest", "email": email, "is_self": false, "person_id": null})
    }

    /// Today over a library, at noon wherever the test runs.
    struct Noon<'a> {
        view: Entity<TodayView>,
        state: Entity<AppState>,
        browser: Arc<FakeBrowserLauncher>,
        minute: Rc<Cell<i64>>,
        noon: DateTime<Utc>,
        visual: &'a mut VisualTestContext,
        _dir: tempfile::TempDir,
    }

    impl<'a> Noon<'a> {
        fn new(cx: &'a mut TestAppContext, people: &[&Person], meetings: &[&Meeting]) -> Self {
            cx.update(crate::ui::theme::init);
            let dir = tempfile::tempdir().unwrap();
            let state = state(cx, dir.path());
            let library = state.read_with(cx, |state, _| state.library().clone());
            broscribe_core::ops::with_index(&library, |tx, index| {
                for person in people {
                    tx.save_person(person)?;
                    index.upsert_person(tx, person)?;
                }
                for meeting in meetings {
                    tx.create_meeting_dir(meeting)?;
                    tx.save_meeting(meeting)?;
                    index.upsert_meeting(tx, meeting)?;
                }
                Ok(())
            })
            .unwrap();
            let noon = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
            let noon = noon.and_hms_opt(12, 0, 0).unwrap();
            let noon = noon.and_local_timezone(chrono::Local).unwrap().to_utc();
            let minute = Rc::new(Cell::new(0));
            let browser = Arc::new(FakeBrowserLauncher::default());
            state.update(cx, |state, _| {
                let minute = minute.clone();
                state.set_clock(move || (noon + TimeDelta::minutes(minute.get())).fixed_offset());
                state.set_browser(browser.clone());
            });
            let (view, visual) = crate::ui::kit::root_window(cx, 1280., 960., |window, cx| {
                cx.new(|cx| {
                    let mut view = TodayView::new(state.clone(), cx);
                    view.set_active(true, window, cx);
                    view
                })
            });
            visual.run_until_parked();
            Self {
                view,
                state,
                browser,
                minute,
                noon,
                visual,
                _dir: dir,
            }
        }

        /// Half an hour of Zoom from `minute`, under the title as its event ID.
        fn event(&self, title: &str, minute: i64, link: &str, guests: Value) -> UpcomingEvent {
            let start = self.noon + TimeDelta::minutes(minute);
            serde_json::from_value(json!({
                "event_id": title, "title": title, "app": "zoom", "join_links": [link],
                "start": start, "end": start + TimeDelta::minutes(30), "attendees": guests,
                "meeting_app_detected": false, "policy_overridden": false,
                "policy_applies": false, "policy_label": "",
            }))
            .unwrap()
        }

        /// The agenda at `minute`, drawn without waiting for what it reads.
        fn draw(&mut self, minute: i64, events: &[&UpcomingEvent]) -> a11y_tree::Tree {
            self.minute.set(minute);
            let events = events.iter().copied().cloned().collect();
            self.view.update(self.visual, |view, cx| {
                view.calendar = Calendar::Current(UpcomingCalendar {
                    read_at: Utc::now(),
                    sources: vec![],
                    events,
                });
                cx.notify();
            });
            self.visual.update(a11y_tree::draw_and_read)
        }

        fn show(&mut self, minute: i64, events: &[&UpcomingEvent]) -> a11y_tree::Tree {
            self.draw(minute, events);
            self.visual.run_until_parked();
            self.visual.update(a11y_tree::draw_and_read)
        }

        fn click(&mut self, id: &str) {
            crate::ui::kit::dialog_gate::click(self.visual, id, gpui::Role::Button);
            self.visual.run_until_parked();
        }

        /// The Join button of the only copy of this event.
        fn join_id(&self, event: &UpcomingEvent) -> String {
            let id = event.event_id.as_deref().unwrap();
            format!("today-join-{id}-{}-0", event.start)
        }

        fn opened(&self) -> Vec<String> {
            self.browser.opened.lock().unwrap().clone()
        }

        fn route(&self) -> Route {
            self.state
                .read_with(self.visual, |state, _| state.route().clone())
        }
    }

    /// The checked choices of the last drawing, by their IDs as the tree dump writes them.
    fn checked(window: &gpui::Window) -> Vec<String> {
        let raw = window.debug_a11y_tree_json().unwrap();
        let raw: Value = serde_json::from_str(&raw).unwrap();
        let nodes = raw["nodes"].as_object().unwrap().values();
        let on = nodes.filter(|node| node["aria"]["toggled"] == "True");
        on.map(|node| node["element_id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[gpui::test]
    fn a_repeating_event_takes_and_drops_one_choice_for_its_series(cx: &mut TestAppContext) {
        use crate::ui::kit::{self, dialog_gate::click};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let id = "a".repeat(64);
        let agenda = |own, series, decided_by| UpcomingCalendar {
            read_at: Utc::now(),
            sources: vec![],
            events: vec![UpcomingEvent {
                event_id: Some(id.clone()),
                title: Some("Weekly review".into()),
                start: Utc::now() + TimeDelta::hours(1),
                end: Utc::now() + TimeDelta::hours(2),
                own,
                series,
                decided_by,
                // What will happen is no choice of this meeting's.
                effective_policy: Some(EventRecordingPolicy::Never),
                ..Default::default()
            }],
        };
        let agent = Arc::new(TestAgent {
            agenda: agenda(None, None, None),
            calls: Mutex::default(),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        daemon.update(cx, |daemon, _| daemon.connected = true);
        state.update(cx, |state, cx| state.attach_daemon(daemon, cx));
        let (view, visual) = kit::root_window(cx, 1280., 960., |window, cx| {
            cx.new(|cx| {
                let mut view = TodayView::new(state.clone(), cx);
                view.set_active(true, window, cx);
                view
            })
        });
        // Opens the choices over the agenda as the agent now reports it.
        let open = |visual: &mut VisualTestContext, own, series, by| {
            view.update(visual, |view, cx| {
                view.calendar = Calendar::Current(agenda(own, series, by));
                cx.notify();
            });
            click(visual, "today-policy-change", gpui::Role::Button);
            visual.run_until_parked();
            visual.update(a11y_tree::draw_and_read)
        };
        let tree = open(
            visual,
            None,
            Some(SavedChoice::Default),
            Some(PolicySource::App),
        );
        assert_eq!(
            tree.read(tree.find("today-policy-series")),
            ("RadioGroup", "Every meeting in the “Weekly review” series")
        );
        let rule = |tree: &a11y_tree::Tree| tree.read(tree.find("today-next-rule")).1.to_owned();
        assert_eq!(rule(&tree), "From the app’s rule");
        let first = visual.update(|window, _| checked(window));
        assert_eq!(first, [r#"NamedInteger("today-policy-series", 0)"#]);
        assert!(tree.all("today-policy-follow").is_empty());
        click(visual, "today-policy-series-2", gpui::Role::RadioButton);
        visual.run_until_parked();
        let tree = open(
            visual,
            None,
            Some(SavedChoice::Policy(EventRecordingPolicy::Never)),
            Some(PolicySource::Series),
        );
        assert_eq!(rule(&tree), "Set for the whole series");
        // Removing it takes the same two presses.
        click(visual, "today-policy-series-0", gpui::Role::RadioButton);
        visual.run_until_parked();
        let calls = agent.calls.lock().unwrap().clone();
        let saved = calls.into_iter().filter_map(|call| match call {
            Call::CalendarPolicySeries { event_id, policy } => Some((event_id, policy)),
            _ => None,
        });
        let never = Some(EventRecordingPolicy::Never);
        assert_eq!(
            saved.collect::<Vec<_>>(),
            [(id.clone(), never), (id.clone(), None)]
        );
        // A file that can't be read says so beside its own choices, and names no rule.
        let unreadable = Some(SavedChoice::Unreadable);
        let auto = Some(SavedChoice::Policy(EventRecordingPolicy::Auto));
        for (own, series, beside) in [
            // It promises nothing: this meeting's own choice still counts.
            (auto, unreadable, "today-policy-series-4"),
            (
                unreadable,
                Some(SavedChoice::Default),
                "today-policy-options-4",
            ),
        ] {
            let tree = open(visual, own, series, None);
            let said = tree.read(tree.find(beside)).1;
            assert_eq!(said, "This choice can’t be read.");
            assert!(tree.all("today-next-rule").is_empty());
            press(visual, "escape");
            visual.run_until_parked();
        }
        // Without a series there is only the app's rule to go back to.
        let tree = open(visual, auto, None, None);
        assert!(tree.all("today-policy-series").is_empty());
        let follow = tree.read(tree.find("today-policy-follow"));
        assert_eq!(follow, ("Button", "Use the app’s rule"));
        press(visual, "escape");
        visual.run_until_parked();

        // Its own choice is the one checked, whatever is saved for the series. Removing it is
        // a button after the choices: the keyboard gets there without saving any of them.
        let ask = Some(SavedChoice::Policy(EventRecordingPolicy::Ask));
        let by = Some(PolicySource::Event);
        let tree = open(
            visual,
            ask,
            Some(SavedChoice::Policy(EventRecordingPolicy::Never)),
            by,
        );
        assert_eq!(rule(&tree), "Set for this meeting");
        let checked = visual.update(|window, _| checked(window));
        assert_eq!(
            checked,
            [
                r#"NamedInteger("today-policy-options", 1)"#,
                r#"NamedInteger("today-policy-series", 2)"#
            ]
        );
        let follow = tree.read(tree.find("today-policy-follow"));
        assert_eq!(follow, ("Button", "Follow the series or the app’s rule"));
        agent.calls.lock().unwrap().clear();
        let mut stops = Vec::new();
        while stops.len() < 2 {
            press(visual, "tab");
            stops.push(visual.update(|window, cx| {
                a11y_tree::draw_and_read(window, cx);
                kit::focus_harness::focused_node(window)
            }));
        }
        let stops: Vec<_> = stops
            .iter()
            .map(|(role, name)| (&**role, &**name))
            .collect();
        assert_eq!(stops, [("RadioButton", "Ask before recording"), follow]);
        press(visual, "enter");
        visual.run_until_parked();
        let calls = agent.calls.lock().unwrap().clone();
        let saved = calls
            .into_iter()
            .filter(|call| !matches!(call, Call::CalendarUpcoming { .. }));
        let event_id = id.clone();
        assert_eq!(
            saved.collect::<Vec<_>>(),
            [Call::CalendarPolicyClear { event_id }]
        );
    }

    #[gpui::test]
    fn join_opens_only_a_link_the_agenda_still_has(cx: &mut TestAppContext) {
        let mut today = Noon::new(cx, &[], &[]);
        let link = "https://zoom.us/j/1?pwd=synthetic";
        let next = today.event("Planning", 60, link, json!([]));
        let button = today.join_id(&next);
        let tree = today.show(0, &[&next]);
        tree.assert_button_label(&button, "Join Planning");
        today.click(&button);
        assert_eq!(today.opened(), [link]);

        // A press that outlives its event, and an unsafe link, open nothing.
        let unsafe_link = today.event("Planning", 60, "http://zoom.us/j/1", json!([]));
        assert!(today.show(0, &[&unsafe_link]).all(&button).is_empty());
        today.view.update(today.visual, |view, cx| {
            view.join(button.clone(), link.into(), cx)
        });
        today.visual.run_until_parked();
        assert_eq!(today.opened().len(), 1);

        // A failure is said without the link, which can hold a password.
        struct Broken;
        impl broscribe_platform::BrowserLauncher for Broken {
            fn open(&self, url: &str) -> broscribe_platform::Result<()> {
                Err(broscribe_platform::Error::Internal(format!(
                    "could not open {url}"
                )))
            }
        }
        today
            .state
            .update(today.visual, |state, _| state.set_browser(Arc::new(Broken)));
        today.show(0, &[&next]);
        today.click(&button);
        let tree = today.show(0, &[&next]);
        let said = tree.read(tree.find("today-join-failed")).1;
        assert!(said.contains("Couldn't open this link"), "{said}");
        assert!(!said.contains("zoom.us"), "{said}");
    }

    #[gpui::test]
    fn focus_never_passes_to_the_next_meeting_when_one_starts(cx: &mut TestAppContext) {
        let casey = person("Casey Example", &["casey@example.invalid"]);
        let mut today = Noon::new(cx, &[&casey], &[]);
        let guests = json!([guest("casey@example.invalid")]);
        let first = today.event("Standup", 10, "https://zoom.us/j/1", guests.clone());
        let second = today.event("Review", 60, "https://zoom.us/j/2", guests);
        let events = [&first, &second];

        today.show(0, &events);
        assert!(crate::ui::kit::tab_to(today.visual, "Join Standup"));
        // It starts and moves to the earlier list. Its button is still the focused one.
        today.show(11, &events);
        press(today.visual, "enter");
        today.visual.run_until_parked();
        assert_eq!(today.opened(), ["https://zoom.us/j/1"]);
        // It ends. Focus waits at the agenda, where Enter opens nothing.
        let tree = today.show(41, &events);
        assert!(tree.all(&today.join_id(&first)).is_empty());
        press(today.visual, "enter");
        today.visual.run_until_parked();
        assert_eq!(today.opened().len(), 1);
        let at_agenda = today
            .view
            .read_with(today.visual, |view, _| view.next_focus.clone());
        assert!(
            today
                .visual
                .update(|window, _| at_agenda.is_focused(window))
        );

        // Copies with one ID and other starts are two buttons, and one that ended has none.
        let mut moved = today.event("Standup", 60, "https://zoom.us/j/1", json!([]));
        moved.conflicting_start = true;
        let tree = today.show(41, &[&first, &moved]);
        assert!(tree.all(&today.join_id(&first)).is_empty());
        assert_eq!(tree.all(&today.join_id(&moved)).len(), 1);

        // Alike but for their links, or for a fraction of a second.
        let links = ["j/3", "j/4", "j/5"].map(|room| format!("https://zoom.us/{room}"));
        let [a, b, mut c] = links.map(|link| today.event("Call", 30, &link, json!([])));
        c.start += TimeDelta::milliseconds(100);
        let [a, b, c] = [a, b, c].map(|event| UpcomingEvent {
            event_id: None,
            ..event
        });
        today.show(41, &[&a, &b, &c]);
        for (event, copy) in [(&b, 1), (&a, 0), (&c, 0)] {
            today.click(&format!("today-join-Call-{}-{copy}", event.start));
            assert_eq!(today.opened().last(), event.join_links.last());
        }

        // The same for a guest, once the next event has other ones.
        let other = today.event("Review", 60, "https://zoom.us/j/2", json!([]));
        today.show(0, &events);
        assert!(crate::ui::kit::tab_to(
            today.visual,
            "Open Example Guest in People"
        ));
        today.show(11, &[&first, &other]);
        press(today.visual, "enter");
        today.visual.run_until_parked();
        assert_eq!(today.route(), Route::Today);
        assert!(
            today
                .visual
                .update(|window, _| at_agenda.is_focused(window))
        );
    }

    #[gpui::test]
    fn only_an_address_of_one_profile_makes_a_guest_known(cx: &mut TestAppContext) {
        let casey = person(
            "Casey Example",
            &["casey@example.invalid", "cc@example.invalid"],
        );
        let namesake = person("Drew Example", &[]);
        let shared = ["Sam", "Robin"].map(|name| person(name, &["team@example.invalid"]));
        let mut me = person("Alex Example", &["alex@example.invalid"]);
        me.is_self = true;
        // One address for the library, whatever the case of its letters. An empty one is none.
        let zoe = ["zoé@example.invalid", "ZOÉ@example.invalid"];
        let zoe = [&[zoe[0], ""][..], &[zoe[1]]].map(|emails| person("Zoé", emails));
        let people = [
            &casey, &namesake, &shared[0], &shared[1], &me, &zoe[0], &zoe[1],
        ];
        let mut today = Noon::new(cx, &people, &[]);
        let mut drew = guest("drew@example.invalid");
        // The agent matched this one by name.
        drew["name"] = json!("Drew Example");
        drew["person_id"] = json!(namesake.id);
        let guests = json!([
            guest(" Casey@Example.invalid "),
            drew,
            guest("team@example.invalid"),
            guest("alex@example.invalid"),
            guest("cc@example.invalid"),
            guest("ZOÉ@example.invalid"),
            guest(" "),
        ]);
        let event = today.event("Planning", 60, "https://zoom.us/j/1", guests);
        let tree = today.show(0, &[&event]);
        let button = format!("today-guest-{}", casey.id);
        tree.assert_button_label(&button, "Open Example Guest in People");
        for (ix, name) in [
            (1, "Drew Example"),
            (2, "Example Guest"),
            (3, "Me"),
            (4, "Example Guest"),
            (5, "Example Guest"),
            (6, "Example Guest"),
        ] {
            let label = tree.read(tree.find(&format!("today-invitee-{ix}")));
            assert_eq!(label, ("Label", name), "{ix}");
        }
        today.click(&button);
        let person = Some(casey.id.clone());
        assert_eq!(today.route(), Route::People { person });
    }

    fn finished_meeting(people: &[&Person]) -> Meeting {
        let started = "2026-11-24T12:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let mut meeting = Meeting::new(MeetingId::random(), Source::Recording, started.into());
        meeting.title = Some("Synthetic review".into());
        meeting.processing.status = ProcessingStatus::Done;
        let person = |person: &&Person| Participant {
            person_id: Some(person.id.clone()),
            ..Default::default()
        };
        meeting.participants = people.iter().map(person).collect();
        meeting.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "synthetic", "created_at": started,
                "actions": [
                    {"id": "a1", "text": "Send the plan", "owner_name": "Casey Example"},
                    {"id": "a2", "text": "Book the room", "status": "done"},
                ],
            }))
            .unwrap(),
        );
        meeting
    }

    #[gpui::test]
    fn last_time_belongs_to_the_guests_it_was_asked_for(cx: &mut TestAppContext) {
        let casey = person("Casey Example", &["casey@example.invalid"]);
        let drew = person("Drew Example", &["drew@example.invalid"]);
        let last = finished_meeting(&[&casey, &drew]);
        let mut today = Noon::new(cx, &[&casey, &drew], &[&last]);
        let stranger = || guest("new@example.invalid");
        let [casey, drew] = ["casey", "drew"].map(|name| guest(&format!("{name}@example.invalid")));
        let both = json!([casey, drew, stranger()]);
        let both = today.event("Planning", 60, "https://zoom.us/j/1", both);
        let alone = today.event("One-to-one", 60, "https://zoom.us/j/1", json!([casey]));
        let pitch = json!([casey, drew, stranger(), stranger()]);
        let pitch = today.event("Pitch", 60, "https://zoom.us/j/1", pitch);

        let button = format!("today-last-time-{}", last.id);
        let tree = today.show(0, &[&both]);
        let date = crate::ui::format::local_date_in(Locale::EnUs, &last.started_at);
        tree.assert_button_label(&button, &format!("Last time: Synthetic review, {date}"));
        let actions = tree.read(tree.find("today-last-actions"));
        assert_eq!(actions, ("List", "Still open"));
        let action = tree.read(tree.find("today-last-action-0"));
        assert_eq!(action, ("ListItem", "Send the plan · Casey Example"));
        assert!(tree.all("today-last-action-1").is_empty());

        // Other guests hide it at once, and an answer that comes late is dropped.
        assert!(today.draw(0, &[&alone]).all(&button).is_empty());
        today.draw(0, &[&both]);
        assert!(today.show(0, &[&pitch]).all(&button).is_empty());
        assert!(today.show(0, &[&alone]).all(&button).is_empty());

        today.show(0, &[&both]);
        today.click(&button);
        assert_eq!(today.route(), Route::Meeting { id: last.id });
    }

    #[gpui::test]
    fn actions_name_a_voice_in_the_language_of_the_app(cx: &mut TestAppContext) {
        let casey = person("Casey Example", &["casey@example.invalid"]);
        let mut me = person("Alex Example", &["alex@example.invalid"]);
        me.is_self = true;
        let mut last = finished_meeting(&[&casey]);
        let voice = broscribe_core::SpeakerId::new(2).unwrap();
        last.speakers
            .push(broscribe_core::schema::Speaker::new(voice, "system"));
        let action = &mut last.enrichment.as_mut().unwrap().actions[0];
        action.text = "{{S2}} sends the plan".into();
        action.owner_name = Some("Alex Example".into());
        let mut today = Noon::new(cx, &[&casey, &me], &[&last]);
        let guests = json!([guest("casey@example.invalid")]);
        let event = today.event("Planning", 60, "https://zoom.us/j/1", guests);
        for (locale, voice) in [
            (Locale::EnUs, "Voice 2"),
            (Locale::PtBr, "Voz 2"),
            (Locale::FrFr, "Voix 2"),
        ] {
            today.visual.update(|_, cx| i18n::apply_locale(locale, cx));
            today.visual.run_until_parked();
            let tree = today.show(0, &[&event]);
            let (_, last) = tree.read(tree.find("today-last-action-0"));
            assert!(last.starts_with(&format!("{voice} sends")), "{last}");
            let mine = today.view.read_with(today.visual, |view, _| {
                view.rows.as_ref().unwrap().actions.items[0].text.clone()
            });
            assert_eq!(mine, format!("{voice} sends the plan"));
        }
    }

    #[gpui::test]
    fn last_time_stays_put_while_the_library_is_read_again(cx: &mut TestAppContext) {
        use crate::views::actions::data::Edit;
        let casey = person("Casey Example", &["casey@example.invalid"]);
        let mut me = person("Alex Example", &["alex@example.invalid"]);
        me.is_self = true;
        let last = finished_meeting(&[&casey]);
        // One more action, of the user and from another meeting, to tick on Today.
        let mut older = finished_meeting(&[]);
        older.started_at -= TimeDelta::days(7);
        older.enrichment.as_mut().unwrap().actions[0].owner_name = Some("Alex Example".into());
        let mut today = Noon::new(cx, &[&casey, &me], &[&last, &older]);
        let guests = json!([guest("casey@example.invalid")]);
        let event = today.event("Planning", 60, "https://zoom.us/j/1", guests);
        today.show(0, &[&event]);
        assert!(crate::ui::kit::tab_to(
            today.visual,
            "Last time: Synthetic review"
        ));
        let height = |today: &mut Noon<'_>| {
            let section = today.visual.debug_bounds("today-next-section").unwrap();
            section.size.height
        };
        let before = height(&mut today);
        let button = format!("today-last-time-{}", last.id);
        today.view.update(today.visual, |view, cx| {
            let item = view.rows.as_ref().unwrap().actions.items[0].clone();
            assert_eq!(item.meeting_id.as_ref(), Some(&older.id));
            let shown = view.library_version.clone();
            view.save_action(shown.as_ref(), Edit::toggle(&item), false, cx);
        });
        // Every step of the write, the read and the new answer.
        let mut steps = 0;
        while today.visual.executor().tick() {
            steps += 1;
            let tree = today.visual.update(a11y_tree::draw_and_read);
            assert_eq!(tree.all(&button).len(), 1, "step {steps}");
            assert_eq!(height(&mut today), before, "step {steps}");
        }
        let left = today.view.read_with(today.visual, |view, _| {
            view.rows.as_ref().unwrap().actions.total
        });
        assert_eq!(left, 0, "after {steps} steps");
        press(today.visual, "enter");
        today.visual.run_until_parked();
        let id = last.id.clone();
        assert_eq!(today.route(), Route::Meeting { id });

        // Every finished read of the library asks again, also about the same version.
        let reads = today.view.update(today.visual, |view, cx| {
            view.library_version = None;
            view.sync_library(false, cx);
            view.library_reads
        });
        today.visual.run_until_parked();
        today.show(0, &[&event]);
        let asked = today.view.read_with(today.visual, |view, _| {
            view.last_time_for.as_ref().map(|asked| asked.0)
        });
        assert_eq!(asked, Some(reads + 1));

        // A deleted meeting goes at once.
        today.state.update(today.visual, |_, cx| {
            cx.emit(crate::state::AppEvent::MeetingDeleted(last.id.clone()))
        });
        let shown = |today: &mut Noon<'_>| {
            today.visual.run_until_parked();
            let view = today.view.clone();
            view.read_with(today.visual, |view, _| view.last_time.is_some())
        };
        assert!(!shown(&mut today));
        // Also when the answer about it is still on its way.
        today.show(0, &[]);
        today.draw(0, &[&event]);
        today.state.update(today.visual, |_, cx| {
            cx.emit(crate::state::AppEvent::MeetingDeleted(last.id.clone()))
        });
        assert!(!shown(&mut today));
    }

    #[gpui::test]
    fn the_next_event_works_by_keyboard_at_the_largest_text_size(cx: &mut TestAppContext) {
        use crate::ui::kit::{tab_to, use_text_size};
        let casey = person("Casey Example", &["casey@example.invalid"]);
        let last = finished_meeting(&[&casey]);
        let mut today = Noon::new(cx, &[&casey], &[&last]);
        let title = "Quarterly planning with every regional team and its guests";
        let guests = json!([guest("casey@example.invalid")]);
        let event = today.event(title, 60, "https://zoom.us/j/1", guests);
        use_text_size(today.visual, ReadingSize::Largest);
        for locale in Locale::ALL {
            today.visual.update(|_, cx| i18n::apply_locale(locale, cx));
            today.show(0, &[&event]);
            let guest = [("name", "Example Guest")];
            let date = crate::ui::format::local_date_in(locale, &last.started_at);
            let review = [("title", "Synthetic review"), ("date", &*date)];
            for name in [
                i18n::fmt_in(locale, Key::MeetingHeaderOpenPerson, &guest),
                i18n::fmt_in(locale, Key::TodayLastTime, &review),
                i18n::fmt_in(locale, Key::TodayJoinEvent, &[("event", title)]),
            ] {
                assert!(tab_to(today.visual, &name), "{locale:?}: {name}");
            }
            press(today.visual, "enter");
            today.visual.run_until_parked();
        }
        assert_eq!(today.opened().len(), Locale::ALL.len());
    }

    #[gpui::test]
    fn earlier_agenda_opens_only_the_saved_occurrence_even_when_titles_match(
        cx: &mut TestAppContext,
    ) {
        use crate::ui::kit;
        use broscribe_core::schema::{Meeting, Source};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let library = state.read_with(cx, |state, _| state.library().clone());
        // Anchor at today's local noon so `now - 1 min` stays on the same
        // local date even when the test runs between 00:00 and 00:01.
        let local_noon = chrono::Local::now()
            .date_naive()
            .and_hms_opt(12, 0, 0)
            .unwrap()
            .and_local_timezone(chrono::Local)
            .earliest()
            .unwrap();
        let now = local_noon.to_utc();
        state.update(cx, |state, _| {
            state.set_clock(move || local_noon.fixed_offset());
        });
        let occurrence = "a".repeat(64);
        let mut linked = Meeting::new(
            library.new_meeting_id().unwrap(),
            Source::Recording,
            local_noon.fixed_offset(),
        );
        linked.title = Some("Synthetic briefing".into());
        linked.calendar_occurrence = Some(occurrence.clone());
        let mut other = Meeting::new(
            library.new_meeting_id().unwrap(),
            Source::Recording,
            local_noon.fixed_offset(),
        );
        other.title = linked.title.clone();
        broscribe_core::ops::with_index(&library, |tx, index| {
            for meeting in [&linked, &other] {
                tx.create_meeting_dir(meeting)?;
                tx.save_meeting(meeting)?;
                index.upsert_meeting(tx, meeting)?;
            }
            Ok(())
        })
        .unwrap();
        let (view, visual) = kit::root_window(cx, 1280., 960., |_, cx| {
            cx.new(|cx| TodayView::new(state.clone(), cx))
        });
        view.update(visual, |view, cx| {
            view.rows =
                Some(LibraryRows::read(&library, &Config::default(), true, Locale::EnUs).unwrap());
            view.calendar = Calendar::Current(UpcomingCalendar {
                read_at: now,
                sources: vec![],
                events: vec![UpcomingEvent {
                    conflicting_start: false,
                    details_omitted: false,
                    // The recording kept the ID the meeting has in another source.
                    event_id: Some("b".repeat(64)),
                    other_event_ids: vec![occurrence],
                    title: linked.title.clone(),
                    start: now - TimeDelta::minutes(1),
                    end: now + TimeDelta::minutes(10),
                    join_links: vec![],
                    app: None,
                    attendees: vec![],
                    meeting_app_detected: false,
                    policy: None,
                    app_policy: None,
                    effective_policy: None,
                    policy_overridden: false,
                    explicit_override: false,
                    policy_applies: false,
                    policy_label: String::new(),
                    ..Default::default()
                }],
            });
            cx.notify();
        });
        let tree = visual.update(a11y_tree::draw_and_read);
        let id = format!("today-open-0-{}", linked.id);
        tree.assert_button_label(&id, "Open Synthetic briefing");
        assert!(tree.all(&format!("today-open-0-{}", other.id)).is_empty());
        let conflict = |view: &mut TodayView, conflicting, cx: &mut gpui::Context<TodayView>| {
            let Calendar::Current(calendar) = &mut view.calendar else {
                panic!()
            };
            calendar.events[0].conflicting_start = conflicting;
            cx.notify();
        };
        view.update(visual, |view, cx| conflict(view, true, cx));
        assert!(visual.update(a11y_tree::draw_and_read).all(&id).is_empty());
        view.update(visual, |view, cx| conflict(view, false, cx));
        visual.update(a11y_tree::draw_and_read);
        kit::dialog_gate::click(visual, &id, gpui::Role::Button);
        state.read_with(visual, |state, _| {
            assert_eq!(state.route(), &Route::Meeting { id: linked.id });
        });
    }

    #[gpui::test]
    fn calendar_policy_keyboard_only_writes_the_occurrence_and_reads_back_the_label(
        cx: &mut TestAppContext,
    ) {
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let now = Utc::now();
        let event_id = "a".repeat(64);
        let agent = Arc::new(TestAgent {
            agenda: UpcomingCalendar {
                read_at: now,
                sources: vec![],
                events: vec![UpcomingEvent {
                    conflicting_start: false,
                    details_omitted: false,
                    event_id: Some(event_id.clone()),
                    other_event_ids: vec![],
                    title: Some("Workshop planning".into()),
                    start: now + TimeDelta::hours(1),
                    end: now + TimeDelta::hours(27),
                    join_links: vec![],
                    app: None,
                    meeting_app_detected: false,
                    attendees: vec![],
                    policy: Some(EventRecordingPolicy::Auto),
                    app_policy: None,
                    policy_overridden: false,
                    explicit_override: false,
                    policy_applies: false,
                    effective_policy: None,
                    policy_label: "Recording policy unconfirmed".into(),
                    ..Default::default()
                }],
            },
            calls: Mutex::default(),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
            daemon.panel.access = permission_granted();
        });
        state.update(cx, |state, cx| state.attach_daemon(daemon, cx));
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state.clone(), cx);
            view.set_active(true, window, cx);
            view
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("today-next-policy")),
                ("Label", "Recording policy unconfirmed")
            );
            let change = tree.assert_button_label(
                "today-policy-change",
                "Change recording policy for Workshop planning",
            );
            assert_eq!(
                change.description,
                "Change recording policy for Workshop planning"
            );
            view.read(cx).policy_opener.clone().focus(window, cx);
            window.draw(cx).clear(cx);
        });
        press(visual, "enter");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("today-policy-options")),
                ("RadioGroup", "When Workshop planning starts")
            );
            assert!(view.read(cx).policy_popover.is_open(cx));
        });
        for (locale, title, policy) in [
            (
                Locale::PtBr,
                "Quando Workshop planning começar",
                "Regra de gravação não confirmada",
            ),
            (
                Locale::FrFr,
                "Au début de Workshop planning",
                "Règle d’enregistrement non confirmée",
            ),
        ] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(view.read(cx).policy_popover.is_open(cx));
                assert!(tree.read(tree.find("today-policy-options")).1 == title);
                // Across midnight the spoken range must include both dates.
                let event = &agent.agenda.events[0];
                let end = crate::ui::format::spoken_date_time_in(locale, &event.end.fixed_offset());
                assert!(tree.read(tree.find("today-next-time")).1.ends_with(&end));
                assert!(tree.read(tree.find("today-next-policy")).1 == policy);
                assert!(
                    tree.read(tree.find("today-policy-options-0")).1
                        == i18n::t_in(locale, Key::SettingsRecordingPolicyAuto)
                );
            });
        }
        press(visual, "escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(!view.read(cx).policy_popover.is_open(cx));
            assert!(view.read(cx).policy_opener.is_focused(window));
        });
        press(visual, "enter");
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
        });
        visual.update(|window, cx| {
            window.focus_next(cx);
            window.draw(cx).clear(cx);
        });
        press(visual, "down");
        visual.run_until_parked();
        visual.update(|window, cx| {
            i18n::apply_locale(Locale::FrFr, cx);
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("today-next-policy")).1
                    == "Règle d’enregistrement non confirmée"
            );
            for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.read(tree.find("today-policy-feedback")).1
                        == i18n::t_in(locale, Key::TodayPolicySaved)
                );
            }
        });
        let calls = agent.calls.lock().unwrap();
        assert!(
            matches!(
                calls.as_slice(),
                [Call::CalendarUpcoming { include_active: false, include_today: true, library: Some(_), limit: super::super::CALENDAR_LIMIT },
                 Call::CalendarPolicyOverride { event_id: id, policy: EventRecordingPolicy::Ask },
                 Call::CalendarUpcoming { .. }]
                 if id == &event_id
            ),
            "{calls:?}"
        );
        drop(calls);

        // Round 13: the policy popover scrolls in the kit. In a short window
        // at both sizes, Tab reveals each choice.
        let (today, visual) = crate::ui::kit::root_window(cx, 900., 420., |window, cx| {
            cx.new(|cx| {
                let mut view = TodayView::new(state.clone(), cx);
                view.set_active(true, window, cx);
                view
            })
        });
        assert!(crate::ui::kit::tab_to(visual, "Change recording policy"));
        press(visual, "enter");
        visual.run_until_parked();
        assert!(today.read_with(visual, |view, cx| view.policy_popover.is_open(cx)));
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Recording policy",
            "today-policy",
            // The choices are one Tab stop; arrows move between them.
            &["Record automatically", "Recording settings"],
        );
    }

    #[gpui::test]
    fn r21_neon_today_shows_the_app_rule_and_lets_an_event_override_it(cx: &mut TestAppContext) {
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let now = Utc::now();
        let event_id = "a".repeat(64);
        let agent = Arc::new(TestAgent {
            agenda: UpcomingCalendar {
                read_at: now,
                sources: vec![],
                events: vec![UpcomingEvent {
                    conflicting_start: false,
                    details_omitted: false,
                    event_id: Some(event_id.clone()),
                    other_event_ids: vec![],
                    title: Some("Workshop planning".into()),
                    start: now + TimeDelta::hours(1),
                    end: now + TimeDelta::hours(2),
                    join_links: vec![],
                    app: Some("teams".into()),
                    meeting_app_detected: false,
                    attendees: vec![],
                    policy: Some(EventRecordingPolicy::Auto),
                    app_policy: Some(EventRecordingPolicy::Ask),
                    policy_overridden: true,
                    // Saved while another calendar did not list it, so the app's rule decides.
                    own: Some(SavedChoice::Policy(EventRecordingPolicy::Auto)),
                    decided_by: Some(PolicySource::App),
                    explicit_override: false,
                    policy_applies: true,
                    effective_policy: Some(EventRecordingPolicy::Ask),
                    policy_label: "Will ask before recording".into(),
                    ..Default::default()
                }],
            },
            calls: Mutex::default(),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
            daemon.panel.access = permission_granted();
        });
        state.update(cx, |state, cx| state.attach_daemon(daemon, cx));
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state.clone(), cx);
            view.set_active(true, window, cx);
            view
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            view.read(cx).policy_opener.clone().focus(window, cx);
            a11y_tree::draw_and_read(window, cx);
        });
        press(visual, "enter");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let auto = &tree.nodes[tree.find("today-policy-options-0")];
            assert!(auto.actions.iter().any(|action| action == "Click"));
            for (locale, policy) in [
                (Locale::FrFr, "Confirmation avant l’enregistrement"),
                (Locale::PtBr, "Vai perguntar antes de gravar"),
                (Locale::EnUs, "Will ask before recording"),
            ] {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(tree.read(tree.find("today-next-policy")).1 == policy);
                assert!(
                    tree.read(tree.find("today-policy-cap"))
                        .1
                        .contains(i18n::t_in(locale, Key::SettingsRecordingPolicyAsk))
                );
            }
            assert_eq!(
                checked(window),
                [r#"NamedInteger("today-policy-options", 0)"#]
            );
        });
        let settings = Arc::new(Mutex::new(None));
        let _subscription = visual.update(|_, cx| {
            let settings = settings.clone();
            cx.subscribe(&state, move |_, event, _| {
                if let crate::state::AppEvent::OpenSettings(page) = event {
                    *settings.lock().unwrap() = *page;
                }
            })
        });
        crate::ui::kit::dialog_gate::click(visual, "today-recording-settings", gpui::Role::Button);
        assert_eq!(
            *settings.lock().unwrap(),
            Some(crate::state::SettingsPage::Recording)
        );
        assert!(
            agent
                .calls
                .lock()
                .unwrap()
                .iter()
                .all(|call| !matches!(call, Call::CalendarPolicyOverride { .. }))
        );
        // Choosing above the app rule is an explicit override of it.
        visual.update(|window, cx| {
            view.read(cx).policy_opener.clone().focus(window, cx);
            a11y_tree::draw_and_read(window, cx);
        });
        press(visual, "enter");
        visual.update(|window, cx| {
            a11y_tree::draw_and_read(window, cx);
        });
        crate::ui::kit::dialog_gate::click(
            visual,
            "today-policy-options-0",
            gpui::Role::RadioButton,
        );
        visual.run_until_parked();
        assert!(agent.calls.lock().unwrap().iter().any(|call| matches!(
            call,
            Call::CalendarPolicyOverride {
                policy: EventRecordingPolicy::Auto,
                ..
            }
        )));
        for reason in [Key::TodayPolicyDetected, Key::TodayPolicyMissing] {
            if reason == Key::TodayPolicyMissing {
                visual.update(|window, cx| {
                    view.read(cx).policy_opener.clone().focus(window, cx);
                });
                // The event can start before its save returns. When the
                // refusal arrives, its card can no longer carry the alert.
                view.update(visual, |view, cx| {
                    let Calendar::Current(calendar) = &mut view.calendar else {
                        panic!("agenda missing")
                    };
                    calendar.events[0].start = Utc::now() - TimeDelta::seconds(1);
                    view.policy_feedback =
                        Some((event_id.clone(), Feedback::Pending(Key::TodayPolicySaving)));
                    cx.notify();
                });
                visual.update(|window, cx| window.draw(cx).clear(cx));
                view.update(visual, |view, cx| {
                    view.policy_feedback = Some((
                        event_id.clone(),
                        Feedback::AgentFailed(
                            Key::FeedbackTodayPolicy,
                            IpcError::new("not_found", "/synthetic/private"),
                        ),
                    ));
                    cx.notify();
                });
            }
            for locale in Locale::ALL {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    let tree = a11y_tree::draw_and_read(window, cx);
                    assert_eq!(tree.all("today-policy-feedback").len(), 1);
                    if reason == Key::TodayPolicyMissing {
                        assert!(view.read(cx).next_focus.is_focused(window));
                    }
                    let (_, refusal) = tree.read(tree.find("today-policy-feedback"));
                    assert!(refusal.starts_with(i18n::t_in(locale, Key::FeedbackTodayPolicy)));
                    assert!(refusal.ends_with(i18n::t_in(locale, reason)));
                    assert!(!refusal.contains("/synthetic"));
                });
            }
        }

        visual.run_until_parked();
        let alert = visual.debug_bounds("today-policy-feedback").unwrap();
        let page = visual.debug_bounds("today-page").unwrap();
        assert!(alert.top() >= page.top() && alert.bottom() <= page.bottom());

        // A failed refresh must not replace the refusal with a calendar error.
        view.update(visual, |view, cx| {
            view.calendar = Calendar::Unavailable(Key::TodayCalendarFailed);
            cx.notify();
        });
        visual.update(|window, cx| {
            for locale in Locale::ALL {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.all("today-policy-feedback").len(), 1);
                let (_, status) = tree.read(tree.find("today-calendar-status"));
                assert!(status == i18n::t_in(locale, Key::TodayCalendarFailed));
                assert!(view.read(cx).next_focus.is_focused(window));
            }
        });

        // The next event reuses the button. The old alert must not steal its focus.
        view.update(visual, |view, cx| {
            let mut next = agent.agenda.clone();
            next.events[0].event_id = Some("b".repeat(64));
            view.calendar = Calendar::Current(next);
            cx.notify();
        });
        visual.update(|window, cx| {
            view.read(cx).policy_opener.clone().focus(window, cx);
            window.draw(cx).clear(cx);
            assert!(view.read(cx).policy_opener.is_focused(window));
        });
        // Cancelling the replacement's menu does not make the older
        // refusal relevant again when the replacement starts.
        press(visual, "enter");
        visual.run_until_parked();
        assert!(view.read_with(visual, |view, cx| view.policy_popover.is_open(cx)));
        press(visual, "escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(view.read(cx).policy_opener.is_focused(window));
            view.update(cx, |view, cx| {
                let Calendar::Current(calendar) = &mut view.calendar else {
                    panic!("agenda missing")
                };
                calendar.events[0].event_id = Some("c".repeat(64));
                cx.notify();
            });
            window.draw(cx).clear(cx);
            assert!(
                view.read(cx).policy_opener.is_focused(window),
                "focus left the replacement event"
            );
        });
    }

    #[gpui::test]
    fn needs_you_caps_rows_and_routes_a_failed_transcription_to_its_meeting(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::activity::{
            ActivityItem, ActivityKind, ActivityMeeting, ActivityProgress, ActivityState,
        };

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let id = MeetingId::parse("m-22bc04").unwrap();
        let activity = state.read_with(cx, |state, _| state.activity().clone());
        activity.update(cx, |feed, cx| {
            feed.set_local_items(
                "test",
                vec![ActivityItem {
                    id: "transcription-test".into(),
                    kind: ActivityKind::Transcription,
                    label: "Transcribing".into(),
                    meeting: Some(ActivityMeeting {
                        id: id.clone(),
                        // Without a matching index row this may be a literal title.
                        title: "Untitled meeting".into(),
                    }),
                    target: None,
                    state: ActivityState::Failed,
                    confirmation: None,
                    progress: ActivityProgress {
                        fraction: None,
                        words: String::new(),
                    },
                    failure_attempt: None,
                    needs_model: false,
                    holds_only_copy: false,
                    started_at: Utc::now().fixed_offset(),
                    actions: vec![],
                    expires_at: None,
                    related_meetings: vec![],
                    import_path: None,
                    session_id: None,
                    missing_model_id: None,
                    copy_meta: None,
                }],
                cx,
            );
        });
        let (view, visual) = cx.add_window_view(|_, cx| TodayView::new(state.clone(), cx));
        view.update(visual, |view, cx| {
            view.review_count = Some(5);
            view.rows = Some(LibraryRows {
                review: (0..5)
                    .map(|i| super::super::data::ReviewNeed::Conflicts(i + 1))
                    .collect(),
                ..LibraryRows::default()
            });
            cx.notify();
        });
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("today-needs-list")),
                ("List", "Decisions that need you")
            );
            for i in 0..4 {
                tree.find(&format!("today-need-row-{i}"));
            }
            assert!(tree.all("today-need-row-4").is_empty());
            let open = tree.assert_button_label(&format!("today-failed-open-{id}"), "Open meeting");
            assert!(open.description == "Untitled meeting");
            let caption = tree
                .nodes
                .iter()
                .find(|node| node.name == "5 decisions waiting in Review")
                .unwrap();
            assert_eq!(caption.role, "Label");
            window.focus_next(cx); // Open Review
            window.focus_next(cx); // Open the failed meeting
            window.draw(cx).clear(cx);
        });
        for locale in [Locale::PtBr, Locale::FrFr] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                tree.assert_button_label(
                    &format!("today-failed-open-{id}"),
                    i18n::t(Key::ActionsOpenMeeting, cx),
                );
                tree.assert_button_label(
                    "today-open-review",
                    i18n::t(Key::PeopleSectionReview, cx),
                );
                let (_, failure) = tree.read(tree.find(&format!("today-failed-{id}")));
                assert!(
                    failure.contains("Untitled meeting") && !failure.contains("transcribe"),
                    "failure ({locale:?})"
                );
            });
        }
        press(visual, "enter");
        state.read_with(visual, |state, _| {
            assert_eq!(state.route(), &Route::Meeting { id });
        });
    }

    #[gpui::test]
    fn p3c_today_library_blocked_combined_and_standalone_across_authority_states(
        cx: &mut TestAppContext,
    ) {
        use broscribe_ipc::recording_words::{JOURNAL_LIBRARY_MISMATCH, JOURNAL_LIBRARY_UNKNOWN};
        use broscribe_ipc::{DaemonState, JournalIssue, StoppedRecording, StoppedRecordingState};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let now = Utc::now();
        let agent = Arc::new(TestAgent {
            agenda: UpcomingCalendar {
                read_at: now,
                sources: vec![],
                events: vec![],
            },
            calls: Mutex::default(),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
        });
        let (_view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state.clone(), cx);
            view.set_active(true, window, cx);
            view
        });

        let make_report = |library_root: &std::path::Path| -> DaemonState {
            serde_json::from_value(json!({
                "pid": 123,
                "version": "synthetic",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": library_root.canonicalize().unwrap(),
                "recording": null,
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" }
            }))
            .unwrap()
        };
        let open_root = state.read_with(visual, |state, _| state.library().root().to_path_buf());

        for (code, expected_detail) in [
            (
                JOURNAL_LIBRARY_UNKNOWN,
                "before BroScribe tracked its library",
            ),
            (JOURNAL_LIBRARY_MISMATCH, "another library"),
        ] {
            for standalone in [false, true] {
                let mut report = make_report(&open_root);
                report.journal_issues.push(JournalIssue {
                    session_id: "s-tier-b".into(),
                    code: code.into(),
                    corrupt: false,
                });
                if !standalone {
                    report.stopped.push(StoppedRecording {
                        session_id: "s-tier-b".into(),
                        title: Some("Combined blocked meeting".into()),
                        tags: vec![],
                        stopped_at: now,
                        stop_reason: None,
                        frozen_journal_folder: None,
                        state: StoppedRecordingState::Retrying {
                            attempts: 0,
                            retry_in_s: 30,
                            error: Some(code.into()),
                        },
                    });
                }

                // 1. Authorized open library: shows Needs attention, detail (no auto-retry),
                //    and Recording controls button.
                daemon.update(visual, |daemon, cx| {
                    daemon.received(Event::State(Box::new(report.clone())), cx);
                });
                visual.run_until_parked();
                visual.update(|window, cx| {
                    let tree = a11y_tree::draw_and_read(window, cx);
                    let (_, text) = tree.read(tree.find("today-saving-visor-s-tier-b"));
                    assert!(text.contains("Needs attention"), "{text}");
                    assert!(!text.contains("Retrying"), "{text}");
                    assert!(text.contains(expected_detail), "{text}");
                    assert!(!text.contains("tries again automatically"), "{text}");
                    if standalone {
                        assert!(text.contains("Untitled meeting"), "{text}");
                    } else {
                        assert!(text.contains("Combined blocked meeting"), "{text}");
                    }
                    assert_eq!(
                        tree.read(tree.find("today-controls-s-tier-b")),
                        ("Button", "Recording controls")
                    );
                });

                // 2. Lagged state: visor remains readable, Recording controls button disappears.
                daemon.update(visual, |daemon, cx| {
                    daemon.received(Event::Lagged { dropped: 1 }, cx);
                });
                visual.run_until_parked();
                visual.update(|window, cx| {
                    let tree = a11y_tree::draw_and_read(window, cx);
                    let (_, text) = tree.read(tree.find("today-saving-visor-s-tier-b"));
                    assert!(text.contains("Needs attention"), "{text}");
                    assert!(tree.all("today-controls-s-tier-b").is_empty());
                });

                // 3. Foreign library: visor remains readable, Recording controls button absent.
                let mut foreign = make_report(other.path());
                foreign.journal_issues = report.journal_issues;
                foreign.stopped = report.stopped;
                daemon.update(visual, |daemon, cx| {
                    daemon.received(Event::State(Box::new(foreign)), cx);
                });
                visual.run_until_parked();
                visual.update(|window, cx| {
                    let tree = a11y_tree::draw_and_read(window, cx);
                    let (_, text) = tree.read(tree.find("today-saving-visor-s-tier-b"));
                    assert!(text.contains("Needs attention"), "{text}");
                    assert!(tree.all("today-controls-s-tier-b").is_empty());
                });
            }
        }
    }

    #[gpui::test]
    fn p3c_today_cold_start_and_authoritative_overrides_suppress_stale_failed_cards(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::activity::{
            ActivityCopyMeta, ActivityItem, ActivityKind, ActivityMeeting, ActivityProgress,
            ActivityState, FINAL_SAVE_FAILED,
        };
        use broscribe_core::queue::{JobId, RECORD_FINAL_KIND, REPROCESS_KIND};
        use broscribe_core::schema::{Meeting, ProcessingStatus, Source};
        use broscribe_ipc::recording_words::JOURNAL_LIBRARY_UNKNOWN;
        use broscribe_ipc::{DaemonState, JournalIssue, StoppedRecording, StoppedRecordingState};
        use std::sync::atomic::{AtomicUsize, Ordering};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let now = Utc::now();
        let session = "sess-override-1";
        let mut meeting = Meeting::new(MeetingId::random(), Source::Recording, now.fixed_offset());
        meeting.title = Some("Recorded workshop".into());
        meeting.source_id = Some(format!("recording:{session}"));
        meeting.processing.status = ProcessingStatus::Failed;
        let meeting_id = meeting.id.clone();
        broscribe_core::ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();

        let state = state(cx, dir.path());
        let agent = Arc::new(TestAgent {
            agenda: UpcomingCalendar {
                read_at: now,
                sources: vec![],
                events: vec![],
            },
            calls: Mutex::default(),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
        });

        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state.clone(), cx);
            view.set_active(true, window, cx);
            view
        });
        visual.run_until_parked();

        // Sanity: without any override, indexed recent_failed renders today-failed-open-{id}.
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.find(&format!("today-failed-open-{meeting_id}"));
        });

        let activity = state.read_with(visual, |state, _| state.activity().clone());
        let final_job_id = JobId::for_key(RECORD_FINAL_KIND, session).to_string();

        // 1. ALL THREE authoritative overrides (LibraryBlocked, Tier C auto-recovering,
        //    Discarding) suppress stale failed cards BOTH on cold start (Unloaded queue,
        //    only indexed recent_failed with recording_session) AND with an undismissed
        //    or durably-dismissed RECORD_FINAL_KIND queue failure.
        let open_root = state.read_with(visual, |state, _| {
            state.library().root().canonicalize().unwrap()
        });
        let base_report = || -> DaemonState {
            serde_json::from_value(json!({
                "pid": 123,
                "version": "synthetic",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": open_root,
                "recording": null,
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" }
            }))
            .unwrap()
        };
        let make_override_state = |kind: &str| {
            let mut report = base_report();
            match kind {
                "library_blocked" => {
                    report.journal_issues.push(JournalIssue {
                        session_id: session.into(),
                        code: JOURNAL_LIBRARY_UNKNOWN.into(),
                        corrupt: false,
                    });
                }
                "tier_c" => {
                    report.stopped.push(StoppedRecording {
                        session_id: session.into(),
                        title: Some("Recorded workshop".into()),
                        tags: vec![],
                        stopped_at: now,
                        stop_reason: None,
                        frozen_journal_folder: None,
                        state: StoppedRecordingState::Retrying {
                            attempts: 1,
                            retry_in_s: 30,
                            error: Some("io".into()),
                        },
                    });
                }
                "discarding" => {
                    report.stopped.push(StoppedRecording {
                        session_id: session.into(),
                        title: Some("Recorded workshop".into()),
                        tags: vec![],
                        stopped_at: now,
                        stop_reason: None,
                        frozen_journal_folder: None,
                        state: StoppedRecordingState::Discarding {
                            inspection_error: None,
                        },
                    });
                }
                _ => unreachable!(),
            }
            report
        };

        let make_failed_final_item = || ActivityItem {
            id: final_job_id.clone(),
            kind: ActivityKind::Transcription,
            label: FINAL_SAVE_FAILED.into(),
            meeting: Some(ActivityMeeting {
                id: meeting_id.clone(),
                title: "Recorded workshop".into(),
            }),
            target: None,
            state: ActivityState::Failed,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: String::new(),
            },
            failure_attempt: Some("queue:3".into()),
            needs_model: false,
            holds_only_copy: false,
            started_at: now.fixed_offset(),
            actions: vec![],
            expires_at: None,
            related_meetings: vec![],
            import_path: None,
            session_id: Some(session.into()),
            missing_model_id: None,
            copy_meta: Some(ActivityCopyMeta {
                job_kind: Some(RECORD_FINAL_KIND.into()),
                ..Default::default()
            }),
        };

        for override_kind in ["library_blocked", "tier_c", "discarding"] {
            // Cold-start (queue Unloaded): recent_failed suppressed by recording_session.
            activity.update(visual, |feed, cx| {
                feed.set_local_items("test-final", vec![], cx);
                feed.set_queue_snapshot_state_for_tests(
                    crate::jobs::activity::QueueSnapshotState::Unloaded,
                    cx,
                );
            });
            daemon.update(visual, |daemon, cx| {
                daemon.received(
                    Event::State(Box::new(make_override_state(override_kind))),
                    cx,
                );
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.all(&format!("today-failed-open-{meeting_id}"))
                        .is_empty(),
                    "cold-start {override_kind} must suppress indexed recent_failed"
                );
            });

            // With undismissed queue RECORD_FINAL_KIND failure: still suppressed.
            activity.update(visual, |feed, cx| {
                feed.set_local_items("test-final", vec![make_failed_final_item()], cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.all(&format!("today-failed-open-{meeting_id}"))
                        .is_empty(),
                    "undismissed {override_kind} must suppress failed final card"
                );
            });

            // With previously durably-dismissed failure (omitted from queue items):
            // still suppressed both before and after queue refresh.
            state.update(visual, |state, cx| {
                state.dismiss_job_failure(final_job_id.clone(), "queue:3".into(), cx);
            });
            activity.update(visual, |feed, cx| {
                feed.set_local_items("test-final", vec![], cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.all(&format!("today-failed-open-{meeting_id}"))
                        .is_empty(),
                    "durably-dismissed {override_kind} must suppress failed final card"
                );
            });

            // 2. Same-meeting independent non-recording REPROCESS_KIND failure MUST
            //    remain visible during the override!
            let reprocess_failed = ActivityItem {
                id: format!("reprocess:{meeting_id}"),
                kind: ActivityKind::Transcription,
                label: "Transcribing".into(),
                meeting: Some(ActivityMeeting {
                    id: meeting_id.clone(),
                    title: "Recorded workshop".into(),
                }),
                target: None,
                state: ActivityState::Failed,
                confirmation: None,
                progress: ActivityProgress {
                    fraction: None,
                    words: String::new(),
                },
                failure_attempt: Some("reprocess:1".into()),
                needs_model: false,
                holds_only_copy: false,
                started_at: now.fixed_offset(),
                actions: vec![],
                expires_at: None,
                related_meetings: vec![],
                import_path: None,
                session_id: None,
                missing_model_id: None,
                copy_meta: Some(ActivityCopyMeta {
                    job_kind: Some(REPROCESS_KIND.into()),
                    ..Default::default()
                }),
            };
            activity.update(visual, |feed, cx| {
                feed.set_local_items("test-reprocess", vec![reprocess_failed], cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                tree.find(&format!("today-failed-open-{meeting_id}"));
            });
            activity.update(visual, |feed, cx| {
                feed.set_local_items("test-reprocess", vec![], cx);
                feed.set_local_items("test-final", vec![], cx);
            });
        }

        // 3. Done final save does NOT hide an indexed recent_failed card.
        let mut done_report = base_report();
        done_report.saved.push(broscribe_ipc::SavedRecording {
            session_id: session.into(),
            meeting_id: meeting_id.to_string(),
            title: Some("Recorded workshop".into()),
            saved_at: now,
        });
        daemon.update(visual, |daemon, cx| {
            daemon.received(Event::State(Box::new(done_report)), cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.find(&format!("today-failed-open-{meeting_id}"));
        });

        // 4. Indexed recent_failed entering & leaving queued/running REPROCESS_KIND
        //    without a library revision updates Today, with ZERO progress-only repaints.
        let notify_count = Arc::new(AtomicUsize::new(0));
        let counter = notify_count.clone();
        let _sub = visual.update(|_, cx| {
            cx.observe(&view, move |_, _| {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        });
        let make_reprocess = |state: ActivityState, fraction: Option<f64>| ActivityItem {
            id: format!("reprocess:{meeting_id}"),
            kind: ActivityKind::Transcription,
            label: "Transcribing".into(),
            meeting: Some(ActivityMeeting {
                id: meeting_id.clone(),
                title: "Recorded workshop".into(),
            }),
            target: None,
            state,
            confirmation: None,
            progress: ActivityProgress {
                fraction,
                words: String::new(),
            },
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            started_at: now.fixed_offset(),
            actions: vec![],
            expires_at: None,
            related_meetings: vec![],
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: Some(ActivityCopyMeta {
                job_kind: Some(REPROCESS_KIND.into()),
                ..Default::default()
            }),
        };
        activity.update(visual, |feed, cx| {
            feed.set_local_items(
                "test-reprocess",
                vec![make_reprocess(ActivityState::Running, Some(0.1))],
                cx,
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all(&format!("today-failed-open-{meeting_id}"))
                    .is_empty(),
                "active REPROCESS_KIND must hide indexed recent_failed"
            );
        });
        let after_enter = notify_count.load(Ordering::SeqCst);
        for pct in [0.25, 0.5, 0.75, 0.95] {
            activity.update(visual, |feed, cx| {
                feed.set_local_items(
                    "test-reprocess",
                    vec![make_reprocess(ActivityState::Running, Some(pct))],
                    cx,
                );
            });
            visual.run_until_parked();
        }
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            after_enter,
            "progress-only fraction updates must cause ZERO Today repaints"
        );
        activity.update(visual, |feed, cx| {
            feed.set_local_items("test-reprocess", vec![], cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.find(&format!("today-failed-open-{meeting_id}"));
        });
    }

    #[gpui::test]
    fn p3c_today_authorized_uses_reconciled_pending_recordings_and_ignores_stopped_fraction_ticks(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::activity::{
            ActivityCopyMeta, ActivityItem, ActivityKind, ActivityProgress, ActivityState,
        };
        use broscribe_core::queue::RECORD_FINAL_KIND;
        use broscribe_ipc::{DaemonState, StoppedRecording, StoppedRecordingState};
        use std::sync::atomic::{AtomicUsize, Ordering};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let now = Utc::now();
        let agent = Arc::new(TestAgent {
            agenda: UpcomingCalendar {
                read_at: now,
                sources: vec![],
                events: vec![],
            },
            calls: Mutex::default(),
        });
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        daemon.update(cx, |daemon, _| {
            daemon.connected = true;
        });
        let (view, visual) = cx.add_window_view(|window, cx| {
            let mut view = TodayView::new(state.clone(), cx);
            view.set_active(true, window, cx);
            view
        });
        let open_root = state.read_with(visual, |state, _| {
            state.library().root().canonicalize().unwrap()
        });
        let activity = state.read_with(visual, |s, _| s.activity().clone());

        // 1. Authorized Today shows a queue-only pending recording (absent from
        //    daemon.panel.stopped) AND hides a daemon stopped row superseded by
        //    an authoritative cleanup-session:<sid> row!
        let mut report: DaemonState = serde_json::from_value(json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": open_root,
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        report.stopped.push(StoppedRecording {
            session_id: "s-superseded".into(),
            title: Some("Superseded call".into()),
            tags: vec![],
            stopped_at: now,
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Queued { ahead: 0 },
        });
        report.stopped.push(StoppedRecording {
            session_id: "s-running".into(),
            title: Some("Transcribing call".into()),
            tags: vec![],
            stopped_at: now,
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Running {
                fraction: Some(0.15),
            },
        });
        activity.update(visual, |feed, cx| {
            feed.set_local_items(
                "p3c-today-reconciled",
                vec![
                    ActivityItem {
                        id: "record-final:s-queue-only".into(),
                        kind: ActivityKind::Transcription,
                        label: "Saving · Queue-only call".into(),
                        meeting: None,
                        target: Some("Queue-only call".into()),
                        state: ActivityState::Queued,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: String::new(),
                        },
                        started_at: now.fixed_offset(),
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        actions: vec![],
                        expires_at: None,
                        related_meetings: vec![],
                        import_path: None,
                        session_id: Some("s-queue-only".into()),
                        missing_model_id: None,
                        copy_meta: Some(ActivityCopyMeta {
                            job_kind: Some(RECORD_FINAL_KIND.into()),
                            ..Default::default()
                        }),
                    },
                    ActivityItem {
                        id: "cleanup-session:s-superseded".into(),
                        kind: ActivityKind::Other,
                        label: "Discarding".into(),
                        meeting: None,
                        target: Some("Superseded call".into()),
                        state: ActivityState::Running,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: String::new(),
                        },
                        started_at: now.fixed_offset(),
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        actions: vec![],
                        expires_at: None,
                        related_meetings: vec![],
                        import_path: None,
                        session_id: Some("s-superseded".into()),
                        missing_model_id: None,
                        copy_meta: None,
                    },
                ],
                cx,
            );
        });
        daemon.update(visual, |daemon, cx| {
            daemon.received(Event::State(Box::new(report.clone())), cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let (_, queue_only_text) = tree.read(tree.find("today-saving-visor-s-queue-only"));
            assert!(
                queue_only_text.contains("Queue-only call"),
                "{queue_only_text}"
            );
            assert!(
                tree.all("today-saving-visor-s-superseded").is_empty(),
                "cleanup-superseded session must not stay visible on Today"
            );
            let (_, running_text) = tree.read(tree.find("today-saving-visor-s-running"));
            assert!(
                running_text.contains("Transcribing…") && !running_text.contains('%'),
                "Today transcribing visor must stay coarse/progress-free: {running_text}"
            );
        });

        // 2. Daemon stopped-recording fraction ticks emit ZERO Today repaints!
        let notify_count = Arc::new(AtomicUsize::new(0));
        let counter = notify_count.clone();
        let _sub = visual.update(|_, cx| {
            cx.observe(&view, move |_, _| {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        });
        let baseline = notify_count.load(Ordering::SeqCst);
        for pct in [0.35, 0.65, 0.90] {
            let mut tick = report.clone();
            tick.stopped[1].state = StoppedRecordingState::Running {
                fraction: Some(pct),
            };
            daemon.update(visual, |daemon, cx| {
                daemon.received(Event::State(Box::new(tick)), cx);
            });
            visual.run_until_parked();
        }
        assert_eq!(
            notify_count.load(Ordering::SeqCst),
            baseline,
            "daemon stopped-recording fraction ticks must cause ZERO Today repaints"
        );

        // 3. Clicking Retry on a queue-only Failed recording (absent from
        //    daemon.panel.stopped) dispatches Call::RecordRetry cleanly!
        activity.update(visual, |feed, cx| {
            feed.set_local_items(
                "p3c-today-reconciled",
                vec![ActivityItem {
                    id: "record-final:s-queue-failed".into(),
                    kind: ActivityKind::Transcription,
                    label: "Transcribing".into(),
                    meeting: None,
                    target: Some("Queue-only failed call".into()),
                    state: ActivityState::Failed,
                    confirmation: None,
                    progress: ActivityProgress {
                        fraction: None,
                        words: "Couldn't transcribe.".into(),
                    },
                    started_at: now.fixed_offset(),
                    failure_attempt: Some("queue:1".into()),
                    needs_model: false,
                    holds_only_copy: false,
                    actions: vec![broscribe_core::activity::ActivityAction::cli(
                        broscribe_core::activity::ActivityVerb::Retry,
                        ["record", "retry", "--session", "s-queue-failed"],
                    )],
                    expires_at: None,
                    related_meetings: vec![],
                    import_path: None,
                    session_id: Some("s-queue-failed".into()),
                    missing_model_id: None,
                    copy_meta: Some(ActivityCopyMeta {
                        job_kind: Some(RECORD_FINAL_KIND.into()),
                        ..Default::default()
                    }),
                }],
                cx,
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.find("today-saving-visor-s-queue-failed");
            assert_eq!(
                tree.read(tree.find("today-retry-s-queue-failed")),
                ("Button", "Retry")
            );
        });
        view.update(visual, |view, cx| {
            view.recording_command("s-queue-failed".into(), RecordingCommand::Retry, cx);
        });
        visual.run_until_parked();
        let retried: Vec<String> = agent
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter_map(|call| match call {
                Call::RecordRetry { session_id, .. } => Some(session_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            retried,
            vec!["s-queue-failed"],
            "queue-only failed Retry must dispatch Call::RecordRetry"
        );
    }

    #[gpui::test]
    fn p3c_today_true_cold_start_never_flashes_stale_failed_card_before_initial_queue_read(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::{Meeting, ProcessingStatus, Source};
        use broscribe_ipc::recording_words::JOURNAL_LIBRARY_UNKNOWN;
        use broscribe_ipc::{DaemonState, JournalIssue, StoppedRecording, StoppedRecordingState};

        cx.update(crate::ui::theme::init);
        for override_kind in ["library_blocked", "tier_c", "discarding"] {
            let dir = tempfile::tempdir().unwrap();
            let lib = Library::open(dir.path().join("library")).unwrap();
            let now = Utc::now();
            let session = format!("sess-cold-{override_kind}");
            let mut meeting =
                Meeting::new(MeetingId::random(), Source::Recording, now.fixed_offset());
            meeting.title = Some("Cold start meeting".into());
            meeting.source_id = Some(format!("recording:{session}"));
            meeting.processing.status = ProcessingStatus::Failed;
            let meeting_id = meeting.id.clone();
            broscribe_core::ops::with_index(&lib, |tx, index| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();

            let state = state(cx, dir.path());
            let open_root = state.read_with(cx, |s, _| s.library().root().canonicalize().unwrap());
            let mut report: DaemonState = serde_json::from_value(json!({
                "pid": 123,
                "version": "synthetic",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": open_root,
                "recording": null,
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" }
            }))
            .unwrap();
            match override_kind {
                "library_blocked" => {
                    report.journal_issues.push(JournalIssue {
                        session_id: session.clone(),
                        code: JOURNAL_LIBRARY_UNKNOWN.into(),
                        corrupt: false,
                    });
                }
                "tier_c" => {
                    report.stopped.push(StoppedRecording {
                        session_id: session.clone(),
                        title: Some("Cold start meeting".into()),
                        tags: vec![],
                        stopped_at: now,
                        stop_reason: None,
                        frozen_journal_folder: None,
                        state: StoppedRecordingState::Retrying {
                            attempts: 1,
                            retry_in_s: 30,
                            error: Some("io".into()),
                        },
                    });
                }
                "discarding" => {
                    report.stopped.push(StoppedRecording {
                        session_id: session.clone(),
                        title: Some("Cold start meeting".into()),
                        tags: vec![],
                        stopped_at: now,
                        stop_reason: None,
                        frozen_journal_folder: None,
                        state: StoppedRecordingState::Discarding {
                            inspection_error: None,
                        },
                    });
                }
                _ => unreachable!(),
            }
            // Authorize the daemon snapshot BEFORE mounting TodayView while keeping
            // the Activity queue snapshot explicitly Unloaded (true cold start!).
            let activity = state.read_with(cx, |s, _| s.activity().clone());
            activity.update(cx, |feed, cx| {
                feed.authorize_daemon_for_tests(
                    crate::jobs::activity::DaemonActivitySnapshot::from_state(&report),
                    cx,
                );
                feed.set_queue_snapshot_state_for_tests(
                    crate::jobs::activity::QueueSnapshotState::Unloaded,
                    cx,
                );
            });

            // Mount a brand-new TodayView and let ONLY Today's index read run
            // while queue_snapshot_state remains Unloaded.
            let (view, visual) = cx.add_window_view(|window, cx| {
                let mut view = TodayView::new(state.clone(), cx);
                view.set_active(true, window, cx);
                view
            });
            visual.run_until_parked();
            assert_eq!(
                activity.read_with(visual, |f, _| f.queue_snapshot_state().clone()),
                crate::jobs::activity::QueueSnapshotState::Unloaded,
                "queue must still be Unloaded during first-frame cold-start check"
            );
            assert!(
                view.read_with(visual, |v, _| {
                    v.rows.as_ref().is_some_and(|rows| {
                        rows.recent.iter().any(|r| r.hit.meeting_id == meeting_id)
                    })
                }),
                "Today's index read must have loaded the Recent meeting before asserting"
            );
            // Inspect the VERY FIRST rendered frame after Today's index read finishes:
            // Recent positively shows "Cold start meeting", and Needs you MUST NOT
            // flash a stale red card!
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.nodes
                        .iter()
                        .any(|n| n.name.contains("Cold start meeting")),
                    "positive check: Recent meeting must be rendered on the first cold-start frame"
                );
                assert!(
                    tree.all(&format!("today-failed-open-{meeting_id}"))
                        .is_empty(),
                    "first cold-start frame flashed stale failed card for {override_kind}"
                );
            });
        }
    }

    #[test]
    fn today_review_needs_count_unnamed_speakers_with_identity_conflicts() {
        use broscribe_core::schema::{
            Meeting, Person, ProcessingStatus, Segment, Source, Speaker, UtterancePerson, now,
        };
        use broscribe_core::{PersonId, SpeakerId, ops};

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let config = Config::default();
        let p1 = Person::new(PersonId::random(), "Arden Example");
        let p2 = Person::new(PersonId::random(), "Robin Example");
        let id = MeetingId::parse("m-8142ab").unwrap();
        let mut meeting = Meeting::new(id, Source::Import, now());
        meeting.title = Some("Synthetic conflicted voices".into());
        meeting.processing.status = ProcessingStatus::Done;
        meeting.duration_s = 70.0;

        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        for sid in [s1, s2] {
            let mut sp = Speaker::new(sid, "system");
            sp.talk_s = 35.0;
            meeting.speakers.push(sp);
        }
        let seg1 = Segment {
            original_text: None,
            id: 1,
            track: "system".into(),
            speaker: Some(s1),
            start: 0.0,
            end: 35.0,
            text: "First unnamed speaker line.".into(),
            words: vec![],
            speech_overlap: vec![],
        };
        let seg2 = Segment {
            original_text: None,
            id: 2,
            track: "system".into(),
            speaker: Some(s2),
            start: 35.0,
            end: 52.0,
            text: "Conflicting line one.".into(),
            words: vec![],
            speech_overlap: vec![],
        };
        let seg3 = Segment {
            original_text: None,
            id: 3,
            track: "system".into(),
            speaker: Some(s2),
            start: 52.0,
            end: 70.0,
            text: "Conflicting line two.".into(),
            words: vec![],
            speech_overlap: vec![],
        };
        let fp2 = ops::segment_fingerprint(&seg2);
        let fp3 = ops::segment_fingerprint(&seg3);
        let ts = now();
        meeting.utterance_people = vec![
            UtterancePerson {
                track: fp2.track,
                start: fp2.start,
                end: fp2.end,
                text_sha256: fp2.text_sha256,
                person_id: p1.id.clone(),
                at: ts,
                live_decision: None,
            },
            UtterancePerson {
                track: fp3.track,
                start: fp3.start,
                end: fp3.end,
                text_sha256: fp3.text_sha256,
                person_id: p2.id.clone(),
                at: ts,
                live_decision: None,
            },
        ];
        meeting.segments = vec![seg1, seg2, seg3];
        meeting.speakers[1].identity_conflict =
            ops::UserSpeakerEvidence::of(&meeting).conflict(&meeting, s2, None);
        assert!(meeting.speakers[1].identity_conflict.is_some());

        lib.write(|tx| {
            tx.save_person(&p1)?;
            tx.save_person(&p2)?;
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            broscribe_core::index::Index::rebuild(tx)
        })
        .unwrap();

        let rows = LibraryRows::read(&lib, &config, true, Locale::EnUs).unwrap();
        let review_titles: Vec<_> = rows
            .review
            .iter()
            .map(|r| r.display_in(Locale::EnUs).0)
            .collect();
        assert_eq!(
            review_titles,
            vec!["2 speakers to check", "Conflicting names for 1 speaker"]
        );
        assert_eq!(rows.recent[0].hit.row.unnamed_voice_count, Some(2));
        assert_eq!(
            ops::meeting_voice_review(&lib, &config, &meeting)
                .unwrap()
                .needs_names
                .len(),
            2
        );
    }
}
