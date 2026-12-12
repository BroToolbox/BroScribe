#[cfg(test)]
mod cases {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use broscribe_core::config::{Config, ReadingSize};
    use broscribe_core::{Library, MeetingId};
    use broscribe_integrations::calendar::upcoming::{UpcomingCalendar, UpcomingEvent};
    use broscribe_ipc::{
        Call, CaptureAccess, CapturePermission, DaemonState, Event, IpcError, SavedRecording,
        StoppedRecording, StoppedRecordingState,
    };
    use broscribe_platform::{fakes::FakePaths, resolve_paths};
    use chrono::{TimeDelta, Utc};
    use gpui::{
        AppContext as _, Entity, KeyDownEvent, KeyUpEvent, Keystroke, TestAppContext,
        VisualTestContext,
    };
    use serde_json::{Value, json};

    use super::super::{
        Calendar, Capture, LibraryRows, RecordingCommand, Saving, SavingPhase, TodayView,
    };
    use crate::daemon::{DaemonClient, EventStream, Transport};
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
        let rows = LibraryRows::read(&lib, &config, true).unwrap();
        assert!(rows.review.is_empty());
        assert_eq!(rows.recent.len(), 2);
        for recent in &rows.recent {
            assert_eq!(recent.hit.row.unnamed_voice_count, Some(0));
            assert_eq!(recent.hit.row.short_voice_count, Some(1));
        }

        config.set_review_min_speech_s(2.0).unwrap();
        let rows = LibraryRows::read(&lib, &config, true).unwrap();
        assert_eq!(rows.review.len(), 1);
        assert_eq!(rows.review[0].title, "1 speaker to check");
        for recent in &rows.recent {
            assert_eq!(recent.hit.row.unnamed_voice_count, Some(1));
            assert_eq!(recent.hit.row.short_voice_count, Some(0));
        }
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
        let assert_index_problem = |visual: &mut VisualTestContext, words: &str, action: &str| {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("today-empty-title").is_empty());
                assert_eq!(
                    tree.read(tree.find("today-index-attention")),
                    ("Status", words)
                );
                assert_eq!(
                    tree.read(tree.find("today-index-repair")),
                    ("Button", action)
                );
            });
        };
        refresh(visual);
        assert_index_problem(
            visual,
            "The library index needs repair. Your meetings are safe in their folders.",
            "Repair index",
        );
        let index = Index::path(library.root());
        std::fs::remove_file(&index).unwrap();
        refresh(visual);
        assert_index_problem(
            visual,
            "The library index is missing. Your meetings are safe in their folders.",
            "Rebuild index",
        );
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
        assert_index_problem(
            visual,
            "Couldn’t read the library index. Rebuild it from your library files.",
            "Rebuild index",
        );
        assert!(library.load_meeting(&meeting.id).is_ok());
        std::fs::remove_file(&index).unwrap();
        library.write(|tx| Index::rebuild(tx)).unwrap();
        refresh(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("today-index-attention").is_empty());
            tree.find(&format!("today-recent-card-{}", meeting.id));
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
        let mut me = Person::new(PersonId::random(), "Arden Example");
        me.is_self = true;
        let guest = Person::new(PersonId::random(), "Robin Example");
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
                "actions": (0..3).map(|i| json!({
                    "id": format!("fixture-{i}"),
                    "text": format!("Prepare the observing plan for station {i}"),
                    "owner_name": me.name,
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
        let rows = LibraryRows::read(&library, &saved, true).unwrap();
        assert_eq!(
            rows.review
                .iter()
                .map(|r| r.title.as_str())
                .collect::<Vec<_>>(),
            vec!["Is this Robin Example?", "2 speakers to check"]
        );
        assert_eq!(rows.recent[0].hit.row.unnamed_voice_count, Some(2));
        assert_eq!(
            broscribe_core::ops::meeting_needs_names_count(&library, &saved, &meeting).unwrap(),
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
            view.rows = Some(LibraryRows::read(&library, &Config::default(), true).unwrap());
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

        const EXCERPT: &str = "The observing schedule includes several independent calibration passes for every telescope in the northern hemisphere. Volunteers will compare measurements at sunrise and send the resulting charts.";
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let library = state.read_with(cx, |state, _| state.library().clone());
        let now = Utc::now().fixed_offset();
        let mut meeting = Meeting::new(MeetingId::parse("m-7855ab").unwrap(), Source::Import, now);
        meeting.title = Some("Synthetic observatory report".into());
        meeting.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "synthetic",
                "created_at": now,
                "summary": EXCERPT,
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
            let (max_height, description) = visual.update(|window, cx| {
                crate::ui::apply_reading_size(reading, cx);
                let rem = gpui::Pixels::from(16.) * reading.scale();
                window.set_rem_size(rem);
                let tree = a11y_tree::draw_and_read(window, cx);
                let card = &tree.nodes[tree.find("today-recent-card-m-7855ab")];
                assert!(card.name.starts_with("Open Synthetic observatory report"));
                assert_eq!(window.rem_size(), rem);
                (rem * 2.5, card.description.clone())
            });
            let preview = visual
                .debug_bounds("today-recent-card-m-7855ab-preview")
                .unwrap();
            assert!(
                preview.size.height <= max_height,
                "{reading:?}: Recent preview {preview:?} exceeds two Body lines ({max_height})"
            );
            assert_eq!(description, format!("Summary · {EXCERPT}"));
        }
    }

    impl Transport for TestAgent {
        fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
            unreachable!("test client has no subscription pump")
        }

        fn call(&self, call: Call) -> Result<Value, IpcError> {
            let value = match &call {
                Call::CalendarUpcoming { .. } => serde_json::to_value(&self.agenda).unwrap(),
                Call::CalendarPolicy { .. } | Call::RecordRetry { .. } => json!({}),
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

        cx.update(|cx| {
            crate::ui::theme::init(cx);
            crate::ui::theme::apply_theme_choice(broscribe_core::config::ThemeChoice::Light, cx);
        });
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let state = state(cx, dir.path());
        let meeting = MeetingId::parse("m-22bc04").unwrap();
        let now = Utc::now();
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
                            title: "Published workshop title".into(),
                        }),
                        target: None,
                        state: ActivityState::Failed,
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
                assert_eq!(open.description, "Published workshop title");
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
                    event_id: Some(event_id.clone()),
                    title: Some("Workshop planning".into()),
                    start: now + TimeDelta::hours(1),
                    end: now + TimeDelta::hours(2),
                    join_links: vec![],
                    app: None,
                    meeting_app_detected: false,
                    attendees: vec![],
                    policy: Some(super::super::EventRecordingPolicy::Auto),
                    app_policy: None,
                    policy_overridden: false,
                    policy_applies: false,
                    effective_policy: None,
                    policy_label: "Recording policy unconfirmed".into(),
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
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("today-next-policy")),
                ("Label", "Recording policy unconfirmed")
            );
            assert_eq!(
                view.read(cx)
                    .policy_feedback
                    .as_ref()
                    .map(|(_, _, words)| words.as_str()),
                Some("Saved. Recording policy unconfirmed.")
            );
        });
        let calls = agent.calls.lock().unwrap();
        assert!(
            matches!(
                calls.as_slice(),
                [Call::CalendarUpcoming { library: Some(_), limit: 4 },
                 Call::CalendarPolicy { event_id: id, policy: super::super::EventRecordingPolicy::Ask },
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
    fn r21_neon_today_shows_and_enforces_the_app_recording_cap(cx: &mut TestAppContext) {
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
                    event_id: Some(event_id.clone()),
                    title: Some("Workshop planning".into()),
                    start: now + TimeDelta::hours(1),
                    end: now + TimeDelta::hours(2),
                    join_links: vec![],
                    app: Some("teams".into()),
                    meeting_app_detected: false,
                    attendees: vec![],
                    policy: Some(super::super::EventRecordingPolicy::Auto),
                    app_policy: Some(super::super::EventRecordingPolicy::Ask),
                    policy_overridden: true,
                    policy_applies: true,
                    effective_policy: Some(super::super::EventRecordingPolicy::Ask),
                    policy_label: "Will ask before recording".into(),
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
            let auto = &tree.nodes[tree.find("today-policy-option-auto")];
            assert!(!auto.actions.iter().any(|action| action == "Click"));
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.name.contains("set to Ask me in Recording settings"))
            );
            let dump = window.debug_a11y_tree_json().unwrap();
            let raw: Value = serde_json::from_str(&dump).unwrap();
            let ask = raw["nodes"]
                .as_object()
                .unwrap()
                .values()
                .find(|node| {
                    node["element_id"]
                        .as_str()
                        .is_some_and(|id| id.contains("today-policy-option-ask"))
                })
                .unwrap();
            assert_eq!(ask["aria"]["toggled"], "True");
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
        crate::ui::kit::dialog_gate::click(
            visual,
            "today-policy-option-auto",
            gpui::Role::RadioButton,
        );
        assert!(view.read_with(visual, |view, cx| view.policy_popover.is_open(cx)));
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
                .all(|call| !matches!(call, Call::CalendarPolicy { .. }))
        );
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
                        title: "Workshop planning".into(),
                    }),
                    target: None,
                    state: ActivityState::Failed,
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
                }],
                cx,
            );
        });
        let (view, visual) = cx.add_window_view(|_, cx| TodayView::new(state.clone(), cx));
        view.update(visual, |view, cx| {
            view.review_count = Some(5);
            view.rows = Some(LibraryRows {
                review: (0..5)
                    .map(|i| super::super::data::ReviewNeed {
                        title: format!("Check voice {i}"),
                        detail: None,
                        destination: super::super::data::ReviewDestination::Review,
                    })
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
            assert_eq!(open.description, "Workshop planning");
            let caption = tree
                .nodes
                .iter()
                .find(|node| node.name == "5 decisions waiting in Review")
                .unwrap();
            assert_eq!(caption.role, "Label");
            window.focus_next(cx); // Open Review
            window.focus_next(cx); // Open Workshop planning
            window.draw(cx).clear(cx);
        });
        press(visual, "enter");
        state.read_with(visual, |state, _| {
            assert_eq!(state.route(), &Route::Meeting { id });
        });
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

        let rows = LibraryRows::read(&lib, &config, true).unwrap();
        let review_titles: Vec<&str> = rows.review.iter().map(|r| r.title.as_str()).collect();
        assert_eq!(
            review_titles,
            vec!["2 speakers to check", "Conflicting names for 1 speaker"]
        );
        assert_eq!(rows.recent[0].hit.row.unnamed_voice_count, Some(2));
        assert_eq!(
            ops::meeting_needs_names_count(&lib, &config, &meeting).unwrap(),
            2
        );
    }
}
