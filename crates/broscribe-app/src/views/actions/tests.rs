//! Synthetic library fixtures and mounted keyboard/accessibility checks.

use std::sync::Arc;

use broscribe_core::config::{Config, ReadingSize};
use broscribe_core::index::{ActionItem, ActionQuery, Index};
use broscribe_core::schema::{Meeting, Person, Segment, Source as MeetingSource, StatusSource};
use broscribe_core::{Library, PersonId, ops};
use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};
use gpui::component::Root;
use gpui::component::searchable_list::SearchableListItem as _;
use gpui::{App, AppContext as _, Focusable as _, TestAppContext, VisualTestContext, px, size};
use serde_json::json;

use super::*;
use crate::ui::a11y_tree::draw_and_read;
use crate::views::setup::SetupDeps;

// A key pressed and released: buttons act on the release.
fn press(visual: &mut VisualTestContext, key: &'static str) {
    let keystroke = gpui::Keystroke::parse(key).unwrap();
    visual.simulate_event(gpui::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(gpui::KeyUpEvent { keystroke });
    visual.run_until_parked();
}

#[cfg(test)]
#[gpui::test]
fn due_filter_precedes_first_group_and_item_at_both_text_sizes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 24);
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount(app, cx);
    let capture_size = size(px(1440.), px(900.));
    visual.simulate_resize(capture_size);
    let first_row = visual.update(|_, cx| {
        view.update(cx, |view, cx| {
            view.advanced = true;
            let results = view.results.as_mut().unwrap();
            results.today = chrono::NaiveDate::from_ymd_opt(2000, 1, 1).unwrap();
            let first = &results.actions[0];
            let id = format!(
                "action-item-row-{}-{}",
                first.meeting_id.as_ref().unwrap(),
                first.action_id
            );
            view.rebuild();
            cx.notify();
            id
        })
    });
    for reading in [ReadingSize::Standard, ReadingSize::Largest] {
        let row = visual.update(|window, cx| {
            crate::ui::apply_reading_size(reading, cx);
            draw_and_read(window, cx);
            assert_eq!(window.viewport_size(), capture_size);
            let snapshots = gpui::base::test_support::snapshots(window);
            let due = snapshots
                .iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|id| id.to_string() == "input")
                        && node
                            .path()
                            .iter()
                            .any(|id| id.to_string() == "actions-due-filter")
                })
                .expect("due-date filter trigger");
            let heading = snapshots
                .iter()
                .find(|node| {
                    node.label() == Some("Open")
                        && node
                            .path()
                            .iter()
                            .any(|id| id.to_string() == "action-group-heading-0")
                })
                .expect("first due group heading");
            let row = snapshots
                .iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|id| id.to_string() == first_row)
                })
                .expect("first action row");
            for node in [heading, row] {
                assert!(
                    node.visible() && due.visible(),
                    "{reading:?}: {due:?}, {node:?}"
                );
                assert!(
                    due.bounds().bottom() <= node.bounds().top(),
                    "{reading:?}: due-date trigger {:?} must be above {:?}",
                    due.bounds(),
                    node.bounds()
                );
            }
            row.bounds()
        });
        let list_id = "actions-list";
        let viewport = visual.debug_bounds(list_id).unwrap();
        let track = gpui::component::scroll::Scrollbar::width();
        assert!(
            row.right() <= viewport.right() - track,
            "{reading:?}: action card {row:?} encroaches on the scrollbar in {viewport:?}"
        );
    }
}

#[gpui::test]
fn space_reveals_an_externally_reordered_action_before_toggling_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 65);
    let app = state(cx, dir.path(), lib.clone());
    let (view, visual) = mount_in_shell(app.clone(), cx);
    assert!(crate::ui::kit::tab_to(visual, "Action item list"));
    visual.simulate_keystrokes("home");
    let edit = view.read_with(visual, |view, _| {
        Edit::toggle(&view.results.as_ref().unwrap().actions[0])
    });
    data::write(&lib, edit).unwrap();
    app.update(visual, |s, cx| {
        s.library_changed(
            &crate::watch::Changes {
                index: true,
                ..Default::default()
            },
            cx,
        )
    });
    visual.run_until_parked();
    let done = || {
        items(&lib)
            .into_iter()
            .filter(|item| item.status == ActionStatus::Done)
            .count()
    };
    visual.simulate_keystrokes("space");
    visual.run_until_parked();
    assert_eq!(done(), 1);
    crate::ui::kit::dialog_gate::draw(visual);
    visual.simulate_keystrokes("space");
    visual.run_until_parked();
    assert_eq!(done(), 0);
}

/// The date filter's calendar is a kit popover: at both sizes Tab reveals
/// its presets, calendar and Clear, and Escape closes it back to its
/// button.
#[cfg(test)]
#[gpui::test]
fn actions_date_filter_popover_tab_reveals_and_escape_returns(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 4);
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount_in_shell(app.clone(), cx);
    crate::ui::kit::dialog_gate::click(visual, "actions-more-filters", gpui::Role::Button);
    visual.run_until_parked();
    for reading in [ReadingSize::Standard, ReadingSize::Largest] {
        shell_text_size(&app, visual, reading);
        view.update_in(visual, |view, window, cx| {
            view.dates.update(cx, |dates, cx| dates.open(window, cx));
        });
        visual.run_until_parked();
        crate::ui::kit::assert_tab_region(
            visual,
            &format!("Date filter at {reading:?}"),
            "actions-dates-popover-panel",
            &["Today", "Last 7 days", "Last 30 days"],
        );
        assert!(crate::ui::kit::tab_to(visual, "Last 7 days"));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let dates = view.read(cx).dates.read(cx);
            assert!(
                !dates.is_open(cx),
                "{reading:?}: Escape closes the calendar"
            );
            assert!(
                gpui::Focusable::focus_handle(dates, cx).is_focused(window),
                "{reading:?}: focus returns to the date button"
            );
        });
    }
}

/// Round 14, council (Fable #4): the When filter was the toolkit's date
/// picker, a Tab stop with no accessible name (only a group around it was
/// named). It is a button named for what it filters and what it holds;
/// the keyboard opens its calendar and picks a preset range, which filters
/// the list.
#[cfg(test)]
#[gpui::test]
fn actions_date_filter_is_named_and_works_from_the_keyboard(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 4);
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount(app, cx);
    crate::ui::kit::dialog_gate::click(visual, "actions-more-filters", gpui::Role::Button);
    visual.run_until_parked();
    assert!(
        crate::ui::kit::tab_to(visual, "Meeting date range, not set"),
        "Tab reaches the named date filter"
    );
    press(visual, "enter");
    assert!(
        crate::ui::kit::tab_to(visual, "Last 7 days"),
        "the calendar's presets are reached by Tab"
    );
    press(visual, "enter");
    let today = chrono::Local::now().date_naive();
    assert_eq!(
        view.read_with(visual, |view, _| view.filters.dates),
        Some((today - chrono::Days::new(6), today))
    );
    let name = visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.nodes[tree.find("actions-dates-button")].name.clone()
    });
    assert!(
        name.starts_with("Meeting date range, "),
        "the button says what it holds: \"{name}\""
    );
}

/// Round 14: the action list is a Tab stop (its arrow keys move the
/// selection; it used to say so to a div that ignored it). When the wheel
/// has moved its selected row out of view, Tab back to the list shows that
/// row again, at both sizes, so Enter and Space never act out of view. The
/// text size change in between keeps focus in the active tab.
#[cfg(test)]
#[gpui::test]
fn r14_action_list_is_a_tab_stop_that_shows_its_selection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 24);
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount_in_shell(app.clone(), cx);
    visual.update(|window, _| window.activate_window());
    for reading in [ReadingSize::Standard, ReadingSize::Largest] {
        shell_text_size(&app, visual, reading);
        let pane = Pane::Actions;
        if reading == ReadingSize::Largest {
            let focus = view.read_with(visual, |view, _| view.panes[pane.slot()].focus.clone());
            assert!(
                visual.update(|window, _| focus.is_focused(window)),
                "the active list kept focus across a change in text size"
            );
        }
        let label = "Action item list";
        assert!(
            crate::ui::kit::tab_to(visual, label),
            "{reading:?}: Tab reaches {label:?}"
        );
        visual.simulate_keystrokes("home");
        crate::ui::kit::dialog_gate::draw(visual);
        let (list, selected) = view.read_with(visual, |view, _| {
            let list = &view.panes[pane.slot()];
            let selected = view.rows[pane.slot()]
                .iter()
                .position(|row| list.selected.is_some() && view.selection(row) == list.selected);
            (
                list.list.clone(),
                selected.expect("Home selects the first row"),
            )
        });
        crate::ui::kit::wheel_to_edge(visual, &list, true);
        assert_ne!(
            list.item_is_above_viewport(selected),
            Some(false),
            "{reading:?}"
        );
        assert!(crate::ui::kit::tab_to(visual, label));
        assert_eq!(
            (
                list.item_is_above_viewport(selected),
                list.item_is_below_viewport(selected)
            ),
            (Some(false), Some(false)),
            "{reading:?}: the focused list shows its selected row"
        );
    }
}

fn seed(lib: &Library, extra: usize) -> (MeetingId, MeetingId, PersonId) {
    let start = chrono::Local::now().fixed_offset();
    let first = MeetingId::parse("m-0000a1").unwrap();
    let second = MeetingId::parse("m-0000b1").unwrap();
    let person = PersonId::parse("p-0000e1").unwrap();
    let make =
        |id, title, start, count| {
            let mut meeting = Meeting::new(id, MeetingSource::Import, start);
            meeting.title = Some(title);
            meeting.duration_s = 60.;
            meeting.segments = vec![Segment {
                original_text: None,
                id: 17,
                track: "mic".into(),
                speaker: None,
                start: 6.,
                end: 10.,
                text: "A synthetic source line.".into(),
                words: vec![],
                speech_overlap: vec![],
            }];
            let mut actions = vec![json!({
                "id": "action-1",
                "text": "Calibrate compass",
                "at_s": 8.,
                "owner_name": "P1",
                "due": "2000-01-01"
            })];
            actions.extend((0..count).map(|i| {
            json!({"id": format!("extra-{i}"), "text": format!("Synthetic action {i}"), "at_s": 8.})
        }));
            meeting.enrichment = Some(serde_json::from_value(json!({
            "provider": "synthetic",
            "created_at": start,
            "summary": "Synthetic summary",
            "topics": ["Navigation"],
            "line_people": { "P1": person.as_str() },
            "decisions": [{"id":"decision-1","text":"Use compass","at_s":8.,"by_name":"P1"}],
            "actions": actions,
        })).unwrap());
            meeting
        };
    let one = make(first.clone(), "Synthetic trial".to_owned(), start, extra);
    let two = make(
        second.clone(),
        "Synthetic rehearsal".to_owned(),
        start - chrono::Days::new(5),
        0,
    );
    ops::with_index(lib, |tx, index| {
        let mut person = Person::new(person.clone(), "Rivo Example");
        person.aliases.push("Návigator".into());
        tx.save_person(&person)?;
        index.upsert_person(tx, &person)?;
        for meeting in [one, two] {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)?;
        }
        Ok(())
    })
    .unwrap();
    (first, second, person)
}

fn items(lib: &Library) -> Vec<ActionItem> {
    Index::open_readonly(lib.root())
        .unwrap()
        .list_actions(&ActionQuery::default())
        .unwrap()
}

#[test]
fn a_new_library_is_empty_and_a_missing_existing_index_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let filter = Filters::default();
    let results = data::read(&lib, &filter, None).unwrap();
    assert!(results.actions.is_empty());
    assert!(results.decisions.is_empty());
    assert!(!Index::path(lib.root()).exists());

    seed(&lib, 0);
    std::fs::remove_file(Index::path(lib.root())).unwrap();
    assert_eq!(
        data::read(&lib, &filter, None).err().unwrap().code(),
        "actions_index_missing",
    );
}

#[test]
fn filters_use_index_semantics_and_only_their_own_list() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let (first, _, person) = seed(&lib, 2);
    let mut filter = Filters {
        words: "compass".into(),
        owner: Some(person),
        dates: Some((
            chrono::Local::now().date_naive(),
            chrono::Local::now().date_naive(),
        )),
        due: Due::Overdue,
        topic: Some("navigation".into()),
        ..Default::default()
    };
    let result = data::read(&lib, &filter, None).unwrap();
    assert_eq!(result.actions.len(), 1);
    assert_eq!(result.actions[0].meeting_id.as_ref(), Some(&first));
    assert_eq!(result.actions[0].owner.as_deref(), Some("Rivo Example"));
    assert_eq!(result.decisions.len(), 1);
    assert_eq!(result.decisions[0].by.as_deref(), Some("Rivo Example"));

    filter.status = Status::Done;
    let result = data::read(&lib, &filter, Some(result.catalog)).unwrap();
    assert!(result.actions.is_empty());
    assert_eq!(result.decisions.len(), 1);
    filter.topic = Some("Unrelated".into());
    let result = data::read(&lib, &filter, Some(result.catalog)).unwrap();
    assert!(result.decisions.is_empty());
    assert_eq!(result.catalog.meetings.len(), 2);
}

#[test]
fn word_filters_share_options_until_the_library_changes() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let (first, _, person) = seed(&lib, 0);
    let original = data::read(&lib, &Filters::default(), None).unwrap().catalog;
    let filter = Filters {
        words: "nomatches".into(),
        ..Default::default()
    };
    let filtered = data::read(&lib, &filter, Some(original.clone())).unwrap();
    assert!(filtered.actions.is_empty());
    assert!(Arc::ptr_eq(&original.owners, &filtered.catalog.owners));
    assert!(Arc::ptr_eq(&original.meetings, &filtered.catalog.meetings));
    assert!(Arc::ptr_eq(&original.topics, &filtered.catalog.topics));
    assert!(original.owners[0].matches("navigator"));

    ops::with_index(&lib, |tx, index| {
        let mut person = lib.load_person(&person)?;
        person.aliases = vec!["Cartographer".into()];
        tx.save_person(&person)?;
        index.upsert_person(tx, &person)?;
        ops::set_title(tx, index, &first, "Renamed trial")?;
        Ok(())
    })
    .unwrap();
    let refreshed = data::read(&lib, &filter, Some(original)).unwrap().catalog;
    assert!(refreshed.owners[0].matches("cartographer"));
    assert!(!refreshed.owners[0].matches("navigator"));
    assert!(refreshed.meetings.iter().any(|option| {
        option.value == first.as_str() && option.label.as_ref() == "Renamed trial"
    }));
}

#[gpui::test]
fn coming_back_to_actions_reads_the_library_again_only_after_a_change(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, ..) = seed(&lib, 0);
    let (view, visual) = mount(state(cx, dir.path(), lib.clone()), cx);
    let catalog = |visual: &mut VisualTestContext| {
        view.read_with(visual, |view, _| {
            view.results.as_ref().unwrap().catalog.clone()
        })
    };
    let come_back = |visual: &mut VisualTestContext| {
        view.update_in(visual, |view, window, cx| {
            view.show(false, false, window, cx);
            view.show(true, false, window, cx);
        });
        visual.run_until_parked();
        catalog(visual)
    };
    let shown = catalog(visual);
    assert!(Arc::ptr_eq(&shown, &come_back(visual)));
    // Another page opens Actions with its filters.
    view.update_in(visual, |view, window, cx| {
        let filters = Filters {
            due: Due::Today,
            ..Default::default()
        };
        view.arrive(filters, false, window, cx);
        assert!(view.results.is_none(), "the rows before go at once");
    });
    visual.run_until_parked();
    assert!(Arc::ptr_eq(&shown, &catalog(visual)));
    // The file watcher did not report this change.
    ops::with_index(&lib, |tx, index| {
        ops::set_title(tx, index, &first, "Renamed trial")
    })
    .unwrap();
    let changed = come_back(visual);
    assert!(
        changed
            .meetings
            .iter()
            .any(|option| option.label.as_ref() == "Renamed trial")
    );
}

/// The labels of two meetings with one title say Today and Yesterday.
#[test]
fn the_catalog_is_read_again_on_another_local_day() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    seed(&lib, 0);
    let read = |catalog| {
        let read = data::read(&lib, &Filters::default(), catalog);
        read.unwrap().catalog
    };
    let mut catalog = read(None);
    let version = &mut Arc::get_mut(&mut catalog).unwrap().version;
    let day = &mut version.as_mut().unwrap().2.0;
    *day = day.pred_opt().unwrap();
    let today = read(Some(catalog.clone()));
    assert!(!Arc::ptr_eq(&catalog, &today));
    assert!(Arc::ptr_eq(&today, &read(Some(today.clone()))));
}

#[test]
fn updates_and_undo_are_fenced_by_meeting_and_shown_status() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let (first, second, _) = seed(&lib, 0);
    let actions = items(&lib);
    let item = actions
        .iter()
        .find(|item| item.meeting_id.as_ref() == Some(&first))
        .unwrap();
    let shown = Edit::toggle(item);
    let undo = data::write(&lib, shown.clone()).unwrap();
    let done = items(&lib)
        .into_iter()
        .find(|item| item.meeting_id.as_ref() == Some(&first))
        .unwrap();
    assert_eq!(done.status, ActionStatus::Done);
    assert_eq!(done.status_source, StatusSource::User);
    assert!(done.status_updated_at.is_some());
    assert_eq!(
        data::write(&lib, shown).err().unwrap().code(),
        "action_changed"
    );
    assert!(
        items(&lib)
            .iter()
            .any(|item| item.meeting_id.as_ref() == Some(&second)
                && item.status == ActionStatus::Open)
    );
    data::write(&lib, undo.clone()).unwrap();
    assert!(
        items(&lib)
            .iter()
            .all(|item| item.status == ActionStatus::Open
                && item.status_source == StatusSource::Llm
                && item.status_updated_at.is_none())
    );
    let saved = lib.load_meeting(&first).unwrap().enrichment.unwrap();
    assert_eq!(saved.actions[0].status, ActionStatus::Open);
    assert_eq!(saved.actions[0].status_source, StatusSource::Llm);
    assert_eq!(saved.actions[0].status_updated_at, None);
    let mut regenerated = saved.clone();
    regenerated.actions.clear();
    broscribe_pipeline::enrich::merge_user_actions(&mut regenerated, Some(&saved.actions));
    assert!(regenerated.actions.is_empty());
    assert_eq!(
        data::write(&lib, undo).err().unwrap().code(),
        "action_changed"
    );
}

#[gpui::test]
fn a_standalone_action_shows_its_status_control_without_any_meetings(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    ops::with_index(&lib, |tx, index| {
        broscribe_core::manual_actions::create(
            tx,
            index,
            broscribe_core::manual_actions::Create {
                text: "Send the revised agenda".into(),
                ..Default::default()
            },
        )
    })
    .unwrap();
    let (_, visual) = mount(state(cx, dir.path(), lib), cx);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(tree.all("actions-empty-heading").is_empty());
        assert_eq!(tree.read(tree.find("actions-source")).1, "1 manual action");
        tree.assert_button_label("actions-source-settings", "Summary settings");
        assert_eq!(
            tree.read(tree.find("action-item-done-0")),
            ("CheckBox", "Done: Send the revised agenda")
        );
    });
}

#[gpui::test]
fn filtering_keeps_manual_actions_distinct_from_meeting_summaries(cx: &mut TestAppContext) {
    use broscribe_core::manual_actions::{self, Create};
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 0);
    let id = MeetingId::random();
    ops::with_index(&lib, |tx, index| {
        let meeting = Meeting::new(
            id.clone(),
            MeetingSource::Import,
            chrono::Local::now().fixed_offset(),
        );
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)?;
        for meeting_id in [Some(id.clone()), None] {
            manual_actions::create(
                tx,
                index,
                Create {
                    text: "Recheck the agenda".into(),
                    meeting_id,
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    let (view, visual) = mount(state(cx, dir.path(), lib), cx);
    visual.update(|_, cx| {
        view.update(cx, |view, cx| {
            assert_eq!(view.results.as_ref().unwrap().catalog.meetings.len(), 3);
            view.filters.meeting = Some(id);
            view.filter_changed(false, cx);
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(view.read(cx).results.as_ref().unwrap().actions.len(), 1);
        assert_eq!(
            tree.read(tree.find("actions-source")).1,
            "2 manual actions · 2 meeting summaries"
        );
    });
}

#[test]
fn manual_status_undo_respects_revisions_with_and_without_a_meeting() {
    use broscribe_core::manual_actions::{self, Create};
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let (meeting, _, _) = seed(&lib, 0);
    for link in [None, Some(meeting.clone())] {
        let created = ops::with_index(&lib, |tx, index| {
            manual_actions::create(
                tx,
                index,
                Create {
                    text: "Check the venue".into(),
                    meeting_id: link.clone(),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let item = items(&lib)
            .into_iter()
            .find(|row| row.action_id == created.id)
            .unwrap();
        let edit = Edit::toggle(&item);
        let undo = data::write(&lib, edit.clone()).unwrap();
        assert_eq!(
            manual_actions::get(&lib, &created.id).unwrap().status,
            ActionStatus::Done
        );
        assert_eq!(
            data::write(&lib, edit).err().unwrap().code(),
            "action_changed"
        );
        data::write(&lib, undo).unwrap();
        let restored = manual_actions::get(&lib, &created.id).unwrap();
        assert_eq!(restored.status, ActionStatus::Open);
        assert_eq!(restored.status_updated_at, None);
        assert_eq!(restored.meeting_id, link);
    }
    assert_eq!(
        lib.load_meeting(&meeting)
            .unwrap()
            .enrichment
            .unwrap()
            .actions[0]
            .status_source,
        StatusSource::Llm
    );
}

#[test]
fn undo_restores_the_previous_user_status_and_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let (first, _, _) = seed(&lib, 0);
    let previous = ops::with_index(&lib, |tx, index| {
        ops::set_action_status(tx, index, &first, "action-1", ActionStatus::Done)
    })
    .unwrap();
    let done = items(&lib)
        .into_iter()
        .find(|item| item.meeting_id.as_ref() == Some(&first))
        .unwrap();
    let undo = data::write(&lib, Edit::toggle(&done)).unwrap();
    data::write(&lib, undo).unwrap();

    let meeting = lib.load_meeting(&first).unwrap();
    assert_eq!(meeting.enrichment.unwrap().actions, vec![previous]);
    let restored = items(&lib)
        .into_iter()
        .find(|item| item.meeting_id.as_ref() == Some(&first))
        .unwrap();
    assert_eq!(restored.status, ActionStatus::Done);
    assert_eq!(restored.status_source, StatusSource::User);
    assert_eq!(restored.status_updated_at, done.status_updated_at);
}

#[test]
fn only_current_timestamps_inside_a_line_open_a_segment() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let (meeting, _, _) = seed(&lib, 0);
    let mut source = Source {
        meeting,
        action: true,
        id: "action-1".into(),
        at: Some(8.),
        stale: false,
    };
    assert_eq!(source.place(&lib), Some(data::Place::Line(17)));
    source.stale = true;
    assert_eq!(source.place(&lib), None);
    source.stale = false;
    source.at = Some(5.);
    assert_eq!(source.place(&lib), None);
    source.id = "decision-1".into();
    source.action = false;
    source.at = Some(8.);
    assert_eq!(source.place(&lib), Some(data::Place::Line(17)));

    ops::with_index(&lib, |tx, index| {
        let mut meeting = tx.load_meeting(&source.meeting)?;
        meeting.enrichment.as_mut().unwrap().actions[0].at_s = 5.;
        let mut overlap = meeting.segments[0].clone();
        overlap.id = 18;
        overlap.track = "system".into();
        // It starts just where the decision points to.
        overlap.start = 8.;
        meeting.segments.push(overlap);
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    assert_eq!(source.place(&lib), None, "overlapping lines");
    source.action = true;
    source.id = "action-1".into();
    source.at = Some(5.);
    assert_eq!(source.place(&lib), None, "timestamp in a gap");
}

fn state(cx: &mut TestAppContext, dir: &std::path::Path, lib: Library) -> Entity<AppState> {
    state_with_cli(cx, dir, lib, dir.join("no-such-cli"))
}

fn state_with_fake_cli(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    lib: Library,
    handler: impl crate::test_support::FakeCliFn,
) -> Entity<AppState> {
    let mut config = Config::default();
    config
        .setup
        .completed_steps
        .push(crate::views::setup::ASSISTANT_DONE.into());
    let state = cx.new(|cx| {
        AppState::new(
            crate::test_support::app_init_fake(
                crate::test_support::test_paths(dir),
                config,
                lib,
                handler,
            ),
            cx,
        )
    });
    cx.run_until_parked();
    state
}

fn state_with_cli(
    cx: &mut TestAppContext,
    dir: &std::path::Path,
    lib: Library,
    cli: std::path::PathBuf,
) -> Entity<AppState> {
    let mut config = Config::default();
    config
        .setup
        .completed_steps
        .push(crate::views::setup::ASSISTANT_DONE.into());
    let state = cx.new(|cx| {
        AppState::new(
            crate::test_support::app_init(crate::test_support::test_paths(dir), config, lib, cli),
            cx,
        )
    });
    state.update(cx, |state, cx| state.set_local_jobs_allowed(false, cx));
    state
}

fn mount(
    state: Entity<AppState>,
    cx: &mut TestAppContext,
) -> (Entity<ActionsView>, &mut VisualTestContext) {
    cx.update(crate::ui::theme::init);
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (_, visual) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            window.resize(size(px(1280.), px(900.)));
            let view = cx.new(|cx| {
                let mut view = ActionsView::new(state, window, cx);
                view.show(true, false, window, cx);
                view
            });
            *slot.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        }
    });
    let view = slot.borrow_mut().take().unwrap();
    visual.run_until_parked();
    (view, visual)
}

/// [`mount_in_shell`] for a test of another page.
pub(crate) fn window_with_actions(
    state: Entity<AppState>,
    cx: &mut TestAppContext,
) -> VisualTestContext {
    mount_in_shell(state, cx).1.clone()
}

/// The Actions page in the app's own window, its toolbar and sidebar
/// around it, for the Tab-through tests: every lap crosses the shell's stops
/// too (round 15, council: Astra B, Fable #5).
fn mount_in_shell(
    state: Entity<AppState>,
    cx: &mut TestAppContext,
) -> (Entity<ActionsView>, &mut VisualTestContext) {
    cx.update(crate::ui::theme::init);
    let mut config = state.read_with(cx, |state, _| state.config().clone());
    config
        .setup
        .completed_steps
        .push(crate::views::setup::ASSISTANT_DONE.into());
    state.update(cx, |state, cx| {
        state.set_config(config, cx);
        state.navigate(Route::Actions, cx);
    });
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (_, visual) = cx.add_window_view({
        let slot = slot.clone();
        move |window, cx| {
            window.resize(size(px(1280.), px(900.)));
            let main = cx.new(|cx| {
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
            *slot.borrow_mut() = Some(main.clone());
            Root::new(main, window, cx)
        }
    });
    let main = slot.borrow_mut().take().unwrap();
    visual.run_until_parked();
    let view = main.read_with(visual, |main, _| main.actions_surface().view().clone());
    (view, visual)
}

/// Round 16 (found moving the Tab-through tests into the real shell): at
/// Largest in a window as short as the app allows, the toolbar leaves the
/// page a strip, and the filters were drawn below the window's edge. The
/// page scrolls: Tab reaches and reveals its filters and its rows.
#[gpui::test]
fn r16_actions_page_reaches_its_filters_and_rows_in_a_short_window(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 6);
    let app = state(cx, dir.path(), lib);
    let (_, visual) = mount_in_shell(app.clone(), cx);
    crate::ui::kit::dialog_gate::click(visual, "actions-more-filters", gpui::Role::Button);
    visual.run_until_parked();
    crate::ui::kit::resize(visual, 900., 420.);
    for (size, name) in [
        (ReadingSize::Standard, "Standard"),
        (ReadingSize::Largest, "Largest"),
    ] {
        shell_text_size(&app, visual, size);
        crate::ui::kit::assert_tab_region(
            visual,
            &format!("Actions in a short window at {name}"),
            "actions-page",
            &[
                "Meeting",
                "Done: Synthetic action 0",
                "Done: Synthetic action 5",
            ],
        );
    }
}

/// Set the reading size in the app's settings, as the shell reads it, and
/// prove it took.
fn shell_text_size(state: &Entity<AppState>, visual: &mut VisualTestContext, size: ReadingSize) {
    state.update(visual, |state, cx| {
        let mut config = state.config().clone();
        config.appearance.reading_size = size;
        state.set_config(config, cx);
    });
    crate::ui::kit::use_text_size(visual, size);
}

/// With no action items, the page's empty state scrolls in a short window;
/// its action stays reachable at both sizes.
#[gpui::test]
fn r13_empty_actions_page_tab_reveals_its_action(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let app = state(cx, dir.path(), lib);
    let (_, visual) = mount_in_shell(app.clone(), cx);
    crate::ui::kit::resize(visual, 900., 420.);
    for (size, name) in [
        (ReadingSize::Standard, "Standard"),
        (ReadingSize::Largest, "Largest"),
    ] {
        shell_text_size(&app, visual, size);
        crate::ui::kit::assert_tab_region(
            visual,
            &format!("Empty Actions at {name}"),
            "actions-page",
            &[],
        );
    }
}

/// The empty page suggests automatic summaries, so it says who then receives
/// each transcript.
#[gpui::test]
fn the_empty_page_names_who_receives_automatic_summaries(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let app = state_with_fake_cli(cx, dir.path(), lib, |_, _| {
        Ok(json!({
            "providers": ["Synthetic AI"],
            "provider_confirmation": "synthetic-grant",
            "recorded_recipients": "synthetic-recipients"
        }))
    });
    let (view, visual) = mount_in_shell(app.clone(), cx);
    let repaints = std::rc::Rc::new(std::cell::Cell::new(0));
    let _watch = visual.update(|_, cx| {
        let repaints = repaints.clone();
        cx.observe(&view, move |_, _| repaints.set(repaints.get() + 1))
    });
    // Settings is another window, so the page stays open while they change.
    for (provider, named) in [(false, "your AI provider"), (true, "Synthetic AI")] {
        repaints.set(0);
        app.update(visual, |state, cx| {
            let mut config = state.config().clone();
            if provider {
                config.providers.insert(
                    "synthetic-ai".into(),
                    broscribe_core::config::ProviderConfig {
                        enabled: true,
                        consented_at: Some(broscribe_core::schema::now()),
                        ..Default::default()
                    },
                );
            }
            state.set_config(config, cx);
        });
        visual.run_until_parked();
        assert_eq!(repaints.get() > 0, provider, "only new names repaint it");
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let body = tree.read(tree.find("actions-empty-body")).1;
            assert!(
                body.contains(&format!(
                    "transcript of each meeting to {named} with your word list, without asking again"
                )),
                "{body}"
            );
        });
    }
}

#[gpui::test]
fn owner_filter_can_select_by_alias_after_a_words_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (_, _, owner) = seed(&lib, 0);
    ops::with_index(&lib, |tx, index| {
        let other = Person::new(PersonId::parse("p-0000e2").unwrap(), "Aven Example");
        tx.save_person(&other)?;
        index.upsert_person(tx, &other)
    })
    .unwrap();
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount(app, cx);
    visual.simulate_input("compass");
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    crate::ui::kit::dialog_gate::draw(visual);
    let trigger = visual.update(|window, _| {
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| {
                node.path()
                    .last()
                    .is_some_and(|id| id.to_string() == "input")
                    && node
                        .path()
                        .iter()
                        .any(|id| id.to_string() == "actions-owner-filter")
            })
            .expect("owner filter trigger")
            .bounds()
            .center()
    });
    visual.simulate_click(trigger, gpui::Modifiers::none());
    crate::ui::kit::dialog_gate::draw(visual);
    visual.simulate_input("nav");
    crate::ui::kit::dialog_gate::draw(visual);
    visual.simulate_keystrokes("down enter");
    visual.run_until_parked();
    visual.update(|_, cx| {
        let filters = &view.read(cx).filters;
        assert_eq!(filters.words, "compass");
        assert_eq!(filters.owner.as_ref(), Some(&owner));
    });
}

#[gpui::test]
fn wide_rows_have_unique_ids_that_survive_filtering(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, second, _) = seed(&lib, 0);
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount(app, cx);
    let first_action = format!("action-item-row-{first}-action-1");
    let second_action = format!("action-item-row-{second}-action-1");
    let first_decision = format!("decision-row-{first}-decision-1");
    let second_decision = format!("decision-row-{second}-decision-1");

    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        for id in [&first_action, &second_action] {
            let rows = tree.all(id);
            assert_eq!(rows.len(), 1, "{id}");
            assert_eq!(tree.nodes[rows[0]].role, "ListItem");
        }
        view.update(cx, |view, cx| {
            view.pane = Pane::Decisions;
            cx.notify();
        });
        let tree = draw_and_read(window, cx);
        let source = tree.assert_button_label("decision-source-0", "Decided at 0:08");
        assert_eq!(source.description, "Open the transcript at 8 seconds");
        for id in [&first_decision, &second_decision] {
            let rows = tree.all(id);
            assert_eq!(rows.len(), 1, "{id}");
            assert_eq!(tree.nodes[rows[0]].role, "ListItem");
        }
        view.update(cx, |view, cx| {
            view.filters.meeting = Some(second);
            view.filter_changed(false, cx);
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(tree.all(&first_decision).is_empty());
        assert_eq!(tree.all(&second_decision).len(), 1);
        view.update(cx, |view, cx| {
            view.pane = Pane::Actions;
            cx.notify();
        });
        let tree = draw_and_read(window, cx);
        assert!(tree.all(&first_action).is_empty());
        assert_eq!(tree.all(&second_action).len(), 1);
    });
}

#[gpui::test]
fn actions_structure_keyboard_status_and_undo(cx: &mut TestAppContext) {
    use crate::views::retention_fixtures::{due_recording, retention_args, retention_cli};

    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, second, _) = seed(&lib, 75);
    let audio = [&first, &second].map(|id| due_recording(&lib, id));
    let app = state_with_fake_cli(cx, dir.path(), lib.clone(), retention_cli(dir.path()));
    app.update(cx, |state, cx| state.navigate(Route::Actions, cx));
    let (view, visual) = mount(app, cx);
    crate::ui::kit::dialog_gate::click(visual, "actions-more-filters", gpui::Role::Button);
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        tree.assert_heading("action-group-heading-0", 2);
        assert_eq!(tree.read(tree.find("actions-tabs")).0, "TabList");
        assert_eq!(
            tree.read(tree.find("actions-status-filter")),
            ("RadioGroup", "Action item status")
        );
        assert_eq!(
            tree.read(tree.find("actions-list")),
            ("List", "Action item list")
        );
        assert_eq!(
            tree.read(tree.find("action-item-done-0")),
            ("CheckBox", "Done: Calibrate compass")
        );
        assert_eq!(
            tree.read(tree.find("action-item-owner-0")),
            ("Label", "Rivo Example")
        );
        assert!(
            tree.all("action-item-text-74").is_empty(),
            "offscreen rows are virtual"
        );
    });
    crate::ui::kit::dialog_gate::click(visual, "actions-status-choice-1", gpui::Role::RadioButton);
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert_eq!(view.read(cx).filters.status, Status::Done);
        draw_and_read(window, cx).assert_heading("no-action-items", 2);
    });
    visual.simulate_keystrokes("left");
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert_eq!(view.read(cx).filters.status, Status::Open);
        let focus = view.read(cx).panes[Pane::Actions.slot()].focus.clone();
        focus.focus(window, cx);
    });
    // A refreshed list can have focus without a selected action.
    visual.simulate_keystrokes("space");
    visual.run_until_parked();
    assert!(
        items(&lib)
            .iter()
            .all(|item| item.status == ActionStatus::Open)
    );
    visual.simulate_keystrokes("home space");
    visual.run_until_parked();
    assert_eq!(
        items(&lib)
            .into_iter()
            .find(|item| item.meeting_id.as_ref() == Some(&first))
            .unwrap()
            .status,
        ActionStatus::Done
    );
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("actions-undo")),
            ("Button", "Undo status change for Calibrate compass")
        );
    });
    crate::ui::kit::dialog_gate::click(visual, "actions-undo", gpui::Role::Button);
    visual.run_until_parked();
    assert!(
        items(&lib)
            .iter()
            .all(|item| item.status == ActionStatus::Open)
    );
    assert!(retention_args(dir.path()).is_empty());
    assert!(audio.iter().all(|path| path.is_file()));

    visual.update(|window, cx| {
        crate::ui::apply_reading_size(ReadingSize::Largest, cx);
        window.resize(size(px(800.), px(640.)));
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("actions-list")),
            ("List", "Action item list")
        );
        assert!(tree.all("decisions-list").is_empty());
    });
}

#[gpui::test]
fn r21_neon_actions_find_focuses_the_words_filter(cx: &mut TestAppContext) {
    use gpui::Focusable as _;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 2);
    cx.update(|cx| {
        let bindings = crate::menu::key_bindings(cx);
        cx.bind_keys(bindings);
    });
    let (view, visual) = mount_in_shell(state(cx, dir.path(), lib), cx);
    visual.update(|window, cx| {
        view.read(cx).panes[Pane::Actions.slot()]
            .focus
            .clone()
            .focus(window, cx);
        draw_and_read(window, cx);
    });
    visual.simulate_keystrokes("secondary-f");
    visual.update(|window, cx| {
        assert!(
            view.read(cx)
                .words
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        );
    });
}

#[gpui::test]
fn r21_neon_actions_undo_shortcut_reverses_the_last_status_edit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, _, _) = seed(&lib, 2);
    cx.update(|cx| {
        let bindings = crate::menu::key_bindings(cx);
        cx.bind_keys(bindings);
    });
    let (view, visual) = mount_in_shell(state(cx, dir.path(), lib.clone()), cx);
    visual.update(|window, cx| {
        view.read(cx).panes[Pane::Actions.slot()]
            .focus
            .clone()
            .focus(window, cx);
        draw_and_read(window, cx);
    });
    let status = || {
        items(&lib)
            .into_iter()
            .find(|item| item.meeting_id.as_ref() == Some(&first))
            .unwrap()
            .status
    };
    visual.simulate_keystrokes("home space");
    visual.run_until_parked();
    assert_eq!(status(), ActionStatus::Done);
    visual.simulate_keystrokes("secondary-z");
    visual.run_until_parked();
    assert_eq!(status(), ActionStatus::Open);
}

#[gpui::test]
fn r21_neon_actions_edit_menu_is_bound_to_the_shown_edit(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, _, _) = seed(&lib, 2);
    let state = state(cx, dir.path(), lib.clone());
    cx.update(|cx| crate::menu::install_app_menu(Some(&state), |_, _| {}, cx));
    let (view, visual) = mount_in_shell(state, cx);
    let focus_list = |visual: &mut VisualTestContext| {
        visual.update(|window, cx| {
            window.activate_window();
            view.read(cx).panes[Pane::Actions.slot()]
                .focus
                .clone()
                .focus(window, cx);
            draw_and_read(window, cx);
        });
    };
    let command = |visual: &mut VisualTestContext| {
        visual.run_until_parked();
        visual.update(|_, cx| {
            cx.get_menus()
                .unwrap()
                .into_iter()
                .find(|menu| menu.name == "Edit")
                .unwrap()
                .items
                .into_iter()
                .find_map(|item| match item {
                    gpui::OwnedMenuItem::Action {
                        name,
                        action,
                        disabled: false,
                        ..
                    } if name == "Undo Action Item Status Change" => Some(action),
                    _ => None,
                })
                .expect("Edit menu must show the pending action item undo")
        })
    };
    let status = || {
        items(&lib)
            .into_iter()
            .find(|item| item.meeting_id.as_ref() == Some(&first))
            .unwrap()
            .status
    };

    focus_list(visual);
    visual.simulate_keystrokes("home space");
    visual.run_until_parked();
    assert_eq!(status(), ActionStatus::Done);
    let retired = command(visual);
    let undo = command(visual);
    visual.update(|window, cx| window.dispatch_action(undo, cx));
    visual.run_until_parked();
    assert_eq!(status(), ActionStatus::Open);

    focus_list(visual);
    visual.simulate_keystrokes("home space");
    visual.run_until_parked();
    assert_eq!(status(), ActionStatus::Done);
    let _current = command(visual);
    visual.update(|window, cx| window.dispatch_action(retired, cx));
    visual.run_until_parked();
    assert_eq!(
        status(),
        ActionStatus::Done,
        "an older menu cannot undo the newer edit"
    );
}

#[gpui::test]
fn undo_focuses_the_visible_list_after_resizing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 0);
    let app = state(cx, dir.path(), lib.clone());
    let (view, visual) = mount(app, cx);

    for width in [800., 1280.] {
        visual.update(|window, cx| {
            let focus = view.read(cx).panes[Pane::Actions.slot()].focus.clone();
            focus.focus(window, cx);
        });
        visual.simulate_keystrokes("home space");
        visual.run_until_parked();
        assert!(
            items(&lib)
                .iter()
                .any(|item| item.status == ActionStatus::Done)
        );

        visual.simulate_resize(size(px(width), px(900.)));
        crate::ui::kit::dialog_gate::click(visual, "actions-undo", gpui::Role::Button);
        visual.update(|window, cx| {
            let panes = &view.read(cx).panes;
            assert!(panes[Pane::Actions.slot()].focus.is_focused(window));
            assert!(!panes[Pane::Decisions.slot()].focus.is_focused(window));
        });
        assert!(
            items(&lib)
                .iter()
                .all(|item| item.status == ActionStatus::Open)
        );
    }
}

#[gpui::test]
fn search_toolbar_carries_words_and_source_opens_the_transcript(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, second, _) = seed(&lib, 0);
    // Give the second meeting a distinct action word so prior meeting filters
    // targeting `first` would hide it if Search did not reset constraints.
    ops::with_index(&lib, |tx, index| {
        let mut m2 = tx.load_meeting(&second)?;
        m2.enrichment.as_mut().unwrap().actions[0].text = "Check sextant".into();
        tx.save_meeting(&m2)?;
        index.upsert_meeting(tx, &m2)
    })
    .unwrap();
    let lib_root = lib.root().to_path_buf();
    let app = state(cx, dir.path(), lib);
    cx.update(crate::ui::theme::init);
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (_, visual) = cx.add_window_view({
        let slot = slot.clone();
        let app = app.clone();
        move |window, cx| {
            let main = cx.new(|cx| {
                MainWindow::new(
                    app,
                    SetupDeps {
                        mic: Arc::new(FakeMicCapture::new(16_000)),
                        system: Arc::new(FakeSystemInfo::default()),
                    },
                    window,
                    cx,
                )
            });
            *slot.borrow_mut() = Some(main.clone());
            Root::new(main, window, cx)
        }
    });
    let main = slot.borrow_mut().take().unwrap();
    visual.run_until_parked();

    // First arrive at Actions linked to meeting `first`.
    app.update(visual, |_, cx| {
        cx.emit(AppEvent::OpenLinkedActions {
            meeting: Some(first.clone()),
            owner: None,
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert_eq!(app.read(cx).route(), &Route::Actions);
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("action-item-text-0")),
            ("Label", "Calibrate compass")
        );
    });

    // Go to global Search with words matching only `second`.
    app.update(visual, |state, cx| {
        state.navigate(
            Route::Search {
                query: "sextant".into(),
            },
            cx,
        );
    });
    visual.run_until_parked();

    // Ordinary navigation back to Actions (without clicking "All action items")
    // must keep the existing Actions meeting filter instead of copying Search words.
    app.update(visual, |state, cx| {
        state.navigate(Route::Actions, cx);
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("action-item-text-0")),
            ("Label", "Calibrate compass")
        );
    });

    // Return to Search and click the explicit "All action items" link:
    // prior meeting filter must clear so `second`'s match is shown.
    app.update(visual, |state, cx| {
        state.navigate(
            Route::Search {
                query: "sextant".into(),
            },
            cx,
        );
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("search-all-action-items")),
            ("Button", "All action items")
        );
    });
    crate::ui::kit::dialog_gate::click(visual, "search-all-action-items", gpui::Role::Button);
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert_eq!(app.read(cx).route(), &Route::Actions);
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("action-item-text-0")),
            ("Label", "Check sextant")
        );
    });
    crate::ui::kit::dialog_gate::click(visual, "action-item-meeting-0", gpui::Role::Button);
    visual.run_until_parked();
    visual.update(|_, cx: &mut App| {
        assert_eq!(app.read(cx).route(), &Route::meeting(second));
        assert_eq!(
            main.read(cx).meeting_view().unwrap().read(cx).tab(),
            crate::views::meeting::MeetingTab::Transcript
        );
    });

    // On a failed read when arriving from Search's "All action items", previous
    // Actions rows from `first` must be cleared immediately rather than shown under
    // the new search words.
    app.update(visual, |_, cx| {
        cx.emit(AppEvent::OpenLinkedActions {
            meeting: Some(first.clone()),
            owner: None,
        });
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("action-item-text-0")),
            ("Label", "Calibrate compass")
        );
    });
    app.update(visual, |state, cx| {
        state.navigate(
            Route::Search {
                query: "sextant".into(),
            },
            cx,
        );
    });
    visual.run_until_parked();
    std::fs::remove_dir_all(lib_root.join(".index")).unwrap();
    crate::ui::kit::dialog_gate::click(visual, "search-all-action-items", gpui::Role::Button);
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert_eq!(app.read(cx).route(), &Route::Actions);
        let tree = draw_and_read(window, cx);
        tree.find("actions-read-error");
        assert!(
            tree.all("action-item-text-0").is_empty(),
            "stale rows from prior meeting filter must not show on failed read"
        );
    });
}

/// Round 14: the Actions list draws only the rows in view, and Tab
/// reached only their controls: from the last drawn row it left the list,
/// so the actions below the fold could not be marked done from the
/// keyboard. Tab and Shift+Tab now walk every row.
#[cfg(test)]
fn actions_tab_reveals_virtual_row_controls(cx: &mut TestAppContext, reading: ReadingSize) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    // Enough rows that the list draws only some of them at both sizes.
    const ROWS: usize = 24;
    seed(&lib, ROWS);
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount_in_shell(app.clone(), cx);
    crate::ui::kit::dialog_gate::click(visual, "actions-more-filters", gpui::Role::Button);
    visual.run_until_parked();
    visual.simulate_resize(size(px(1440.), px(900.)));
    shell_text_size(&app, visual, reading);
    let last = format!("Done: Synthetic action {}", ROWS - 1);
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    assert!(
        tree.nodes.iter().all(|node| node.name != last),
        "{reading:?}: the last action starts undrawn"
    );
    crate::ui::kit::assert_tab_region(
        visual,
        &format!("Actions at {reading:?}"),
        "actions-rows",
        &[
            "Due date",
            "Meeting date range",
            "Done: Synthetic action 0",
            &last,
        ],
    );

    view.update(visual, |view, cx| {
        view.pane = Pane::Decisions;
        cx.notify();
    });
    crate::ui::kit::assert_tab_region(
        visual,
        &format!("Decisions at {reading:?}"),
        "actions-rows",
        &["Decided at"],
    );
}

#[gpui::test]
fn actions_tab_reveals_virtual_row_controls_at_standard(cx: &mut TestAppContext) {
    actions_tab_reveals_virtual_row_controls(cx, ReadingSize::Standard);
}

#[gpui::test]
fn actions_tab_reveals_virtual_row_controls_at_largest(cx: &mut TestAppContext) {
    actions_tab_reveals_virtual_row_controls(cx, ReadingSize::Largest);
}

#[gpui::test]
fn meeting_action_opens_a_focused_form_and_saves_the_preset_and_selected_person(
    cx: &mut TestAppContext,
) {
    use crate::ui::kit::dialog_gate::{click, draw};
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (meeting, _, owner) = seed(&lib, 0);
    let app = state(cx, dir.path(), lib.clone());
    let (view, visual) = mount_in_shell(app.clone(), cx);
    app.update(visual, |s, cx| s.open_meeting(meeting.clone(), cx));
    visual.run_until_parked();
    click(visual, "meeting-new-action", gpui::Role::Button);
    assert_eq!(
        app.read_with(visual, |s, _| s.route().clone()),
        Route::Actions
    );
    visual.simulate_input("Review the map");
    draw(visual);
    let trigger = visual.update(|window, cx| {
        let editor = view.read(cx).editor.as_ref().unwrap();
        assert_eq!(editor.text.read(cx).value().as_str(), "Review the map");
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| {
                node.path()
                    .last()
                    .is_some_and(|id| id.to_string() == "input")
                    && node
                        .path()
                        .iter()
                        .any(|id| id.to_string() == "action-edit-owner")
            })
            .unwrap()
            .bounds()
            .center()
    });
    visual.simulate_click(trigger, gpui::Modifiers::none());
    draw(visual);
    visual.simulate_input("nav");
    draw(visual);
    visual.simulate_keystrokes("down enter");
    visual.run_until_parked();
    click(visual, "action-save", gpui::Role::Button);
    let saved = broscribe_core::manual_actions::load(&lib).unwrap();
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].owner_person_id, Some(owner));
    assert_eq!(saved[0].meeting_id, Some(meeting));
    assert_eq!(
        saved[0].due,
        Some(broscribe_core::index::week_end(
            chrono::Local::now().date_naive()
        ))
    );
    assert_eq!(saved[0].text, "Review the map");
    assert!(view.read_with(visual, |v, _| v.editor.is_none()));
}

#[gpui::test]
fn an_action_from_a_line_is_filled_in_and_opens_that_line_again(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (meeting, ..) = seed(&lib, 0);
    let app = state(cx, dir.path(), lib.clone());
    let (main, visual) = crate::ui::u56_tests::root_shell(&app, cx);
    crate::ui::kit::resize(visual, 1280., 900.);
    let view = main.read_with(visual, |main, _| main.actions_surface().view().clone());
    app.update(visual, |s, cx| s.open_meeting(meeting.clone(), cx));
    visual.run_until_parked();
    app.update(visual, |_, cx| {
        cx.emit(AppEvent::NewMeetingAction {
            meeting: meeting.clone(),
            line: Some(SpokenLine {
                text: "A synthetic source line.".into(),
                start: 6.,
            }),
        })
    });
    visual.run_until_parked();
    let tree = visual.update(draw_and_read);
    assert!(tree.read(tree.find("action-edit-line")).1.contains("6 s"));
    // Cancel and Add stay on one row at every width.
    for width in (640..1280).step_by(20) {
        crate::ui::kit::resize(visual, width as f32, 900.);
        let rows = visual.update(|window, cx| {
            draw_and_read(window, cx);
            let nodes = gpui::base::test_support::snapshots(window);
            ["action-cancel", "action-save"].map(|name| {
                let button = nodes
                    .iter()
                    .find(|node| node.path().last().is_some_and(|id| id.to_string() == name));
                button.unwrap().bounds().center().y
            })
        });
        assert_eq!(rows[0], rows[1], "at {width} px");
    }
    click(visual, "action-save", gpui::Role::Button);
    let saved = broscribe_core::manual_actions::load(&lib)
        .unwrap()
        .remove(0);
    assert_eq!(saved.text, "A synthetic source line.");
    assert_eq!((&saved.meeting_id, saved.at_s), (&Some(meeting), Some(6.)));
    let source = view.read_with(visual, |view, _| {
        let actions = &view.results.as_ref().unwrap().actions;
        let row = actions.iter().position(|item| item.action_id == saved.id);
        view.row_source(&Row::Action(row.unwrap())).unwrap()
    });
    assert_eq!(source.place(&lib), Some(data::Place::Line(17)));
    // Once the line is gone, or another speaker's starts with it, only the
    // time is known.
    for change in [
        |lines: &mut Vec<Segment>| {
            let mut other = lines[0].clone();
            (other.id, other.track) = (18, "system".into());
            lines.insert(0, other);
        },
        |lines: &mut Vec<Segment>| {
            lines.truncate(1);
            lines[0].start = 4.;
        },
    ] {
        lib.write(|tx| {
            tx.update_meeting(source.meeting(), |meeting| {
                change(&mut meeting.segments);
                Ok(())
            })
        })
        .unwrap();
        assert_eq!(source.place(&lib), Some(data::Place::Time(6.)));
    }
    let tab = |visual: &mut VisualTestContext| {
        visual.run_until_parked();
        main.read_with(visual, |main, cx| {
            main.meeting_view().unwrap().read(cx).tab()
        })
    };
    app.update(visual, |s, cx| s.open_source(source.clone(), cx));
    assert_eq!(tab(visual), crate::views::meeting::MeetingTab::Transcript);
    // Going elsewhere first wins over the answer.
    app.update(visual, |s, cx| {
        s.open_source(source.clone(), cx);
        s.navigate(Route::Today, cx);
    });
    visual.run_until_parked();
    assert_eq!(
        app.read_with(visual, |s, _| s.route().clone()),
        Route::Today
    );
    // Returning to Actions before the read finishes is a different visit.
    app.update(visual, |s, cx| {
        s.navigate(Route::Actions, cx);
        s.open_source(source, cx);
        s.navigate(Route::Today, cx);
        s.navigate(Route::Actions, cx);
    });
    visual.run_until_parked();
    assert_eq!(
        app.read_with(visual, |s, _| s.route().clone()),
        Route::Actions
    );
}

#[gpui::test]
fn standalone_action_edit_and_delete_use_the_revision_shown_before_confirmation(
    cx: &mut TestAppContext,
) {
    use crate::ui::kit::dialog_gate::{click, draw};
    use broscribe_core::manual_actions;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let app = state(cx, dir.path(), lib.clone());
    let (view, visual) = mount_in_shell(app, cx);
    click(visual, "actions-new", gpui::Role::Button);
    visual.simulate_keystrokes("enter");
    assert!(manual_actions::load(&lib).unwrap().is_empty());
    visual.simulate_input("  Prepare the draft  ");
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    let shown = items(&lib).pop().unwrap();
    assert_eq!(shown.text, "Prepare the draft");
    assert!(shown.meeting_id.is_none());
    let menu = format!("actions-options--{}", shown.action_id);
    click(visual, &menu, gpui::Role::Button);
    visual.simulate_keystrokes("home enter");
    visual.run_until_parked();
    visual.update(|window, cx| {
        let text = view
            .read(cx)
            .editor
            .as_ref()
            .expect("Edit opens the form")
            .text
            .clone();
        text.update(cx, |field, cx| {
            field.set_value("Check the draft", window, cx)
        });
    });
    click(visual, "action-save", gpui::Role::Button);
    let current = items(&lib).pop().unwrap();
    assert_eq!(current.text, "Check the draft");
    view.read_with(visual, |v, _| {
        assert_eq!(
            v.panes[Pane::Actions.slot()].selected,
            Some(Selection::Action(Key::from(&current)))
        );
    });
    assert_ne!(current.revision, shown.revision);
    let open = |visual: &mut VisualTestContext, item: &ActionItem| {
        click(visual, &menu, gpui::Role::Button);
        visual.simulate_keystrokes("end enter");
        visual.run_until_parked();
        draw(visual);
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("action-delete-text")).1, item.text);
            assert!(
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|node| node
                        .path()
                        .last()
                        .is_some_and(|id| id.to_string() == "action-delete-cancel")
                        && node.focused() == Some(true))
            );
        });
    };
    open(visual, &current);
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    assert_eq!(items(&lib), std::slice::from_ref(&current));
    open(visual, &current);
    let _reverse = data::write(&lib, data::Edit::toggle(&current)).unwrap();
    click(visual, "action-delete-confirm", gpui::Role::Button);
    let changed = items(&lib).pop().unwrap();
    assert_eq!(changed.status, ActionStatus::Done);
    assert_eq!(
        view.read_with(visual, |v, _| v.outcome.map(|(_, key)| key)),
        Some(CopyKey::ActionsChanged)
    );
    let stale = data::save_fields(
        &lib,
        Some(&current),
        manual_actions::Create {
            text: "Overwrite".into(),
            ..Default::default()
        },
        false,
    )
    .unwrap_err();
    assert_eq!(stale.code(), "action_changed");
    open(visual, &changed);
    click(visual, "action-delete-confirm", gpui::Role::Button);
    assert!(items(&lib).is_empty());
    assert!(manual_actions::load(&lib).unwrap().is_empty());
}

#[test]
fn summary_corrections_preserve_text_and_reject_a_changed_owner_or_deadline() {
    use broscribe_core::manual_actions::Create;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 0);
    let shown = items(&lib).remove(0);
    assert!(shown.owner_person_id.is_some());
    let fields = || Create {
        meeting_id: shown.meeting_id.clone(),
        text: "Unexpected".into(),
        ..Default::default()
    };
    data::save_fields(&lib, Some(&shown), fields(), false).unwrap();
    let corrected = items(&lib)
        .into_iter()
        .find(|a| a.meeting_id == shown.meeting_id)
        .unwrap();
    assert_eq!(corrected.text, shown.text);
    assert_eq!(corrected.owner_person_id, None);
    assert_eq!(corrected.due, None);
    assert_eq!(
        data::save_fields(&lib, Some(&shown), fields(), false)
            .unwrap_err()
            .code(),
        "action_changed"
    );
    assert!(
        broscribe_core::manual_actions::load(&lib)
            .unwrap()
            .is_empty()
    );
}

/// A written name has no ID that says it changed.
#[test]
fn an_owner_cleared_elsewhere_is_not_replaced_from_an_old_row() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (id, _, person) = seed(&lib, 0);
    ops::with_index(&lib, |tx, index| {
        let mut meeting = tx.load_meeting(&id)?;
        let action = &mut meeting.enrichment.as_mut().unwrap().actions[0];
        action.owner_name = Some("Sam Example".into());
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    let read = || {
        let mut items = items(&lib).into_iter();
        items.find(|a| a.meeting_id.as_ref() == Some(&id)).unwrap()
    };
    let shown = read();
    assert_eq!(shown.owner.as_deref(), Some("Sam Example"));
    ops::with_index(&lib, |tx, index| {
        let edit = ops::ActionEdit {
            clear_owner: true,
            ..Default::default()
        };
        ops::edit_action(tx, index, &id, &shown.action_id, edit)
    })
    .unwrap();
    let fields = broscribe_core::manual_actions::Create {
        meeting_id: Some(id.clone()),
        text: shown.text.clone(),
        due: shown.due,
        owner: Some(person),
        ..Default::default()
    };
    let stale = data::save_fields(&lib, Some(&shown), fields, false);
    assert_eq!(stale.unwrap_err().code(), "action_changed");
    assert_eq!(read().owner, None);
}

/// The list names a voice in the reader's language, the writer in English.
#[test]
fn an_action_of_an_unnamed_voice_is_corrected_in_every_language() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (id, ..) = seed(&lib, 0);
    ops::with_index(&lib, |tx, index| {
        let voice = broscribe_core::SpeakerId::new(2).unwrap();
        let mut meeting = tx.load_meeting(&id)?;
        meeting
            .speakers
            .push(broscribe_core::schema::Speaker::new(voice, "system"));
        let action = &mut meeting.enrichment.as_mut().unwrap().actions[0];
        action.text = "{{S2}} sends the plan".into();
        (action.owner_speaker, action.owner_name) = (Some(voice), None);
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    let filters = data::Filters {
        meeting: Some(id.clone()),
        ..Default::default()
    };
    for (locale, voice) in [
        (i18n::Locale::EnUs, "Voice 2"),
        (i18n::Locale::PtBr, "Voz 2"),
        (i18n::Locale::FrFr, "Voix 2"),
    ] {
        let read = || {
            let read = data::read_in(&lib, &filters, None, locale).unwrap();
            ActionItem::clone(&read.actions[0])
        };
        let shown = read();
        assert_eq!(shown.text, format!("{voice} sends the plan"));
        assert_eq!(shown.owner.as_deref(), Some(voice));
        let due = shown.due.unwrap().succ_opt();
        let fields = broscribe_core::manual_actions::Create {
            meeting_id: Some(id.clone()),
            text: shown.text.clone(),
            due,
            ..Default::default()
        };
        data::save_fields(&lib, Some(&shown), fields.clone(), false).unwrap();
        assert_eq!(read().due, due);
        let stale = data::save_fields(&lib, Some(&shown), fields, false);
        assert_eq!(stale.unwrap_err().code(), "action_changed");
    }
}

#[gpui::test]
fn today_shows_unassigned_deadlines_and_routes_to_the_same_open_items(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (meeting, ..) = seed(&lib, 0);
    let today = chrono::Local::now().date_naive();
    for due in [Some(today), today.succ_opt()] {
        data::save_fields(
            &lib,
            None,
            broscribe_core::manual_actions::Create {
                text: format!("Task {}", due.unwrap()),
                due,
                // From the line the meeting has at 6 s.
                meeting_id: Some(meeting.clone()),
                at_s: Some(6.),
                ..Default::default()
            },
            false,
        )
        .unwrap();
    }
    let app = state(cx, dir.path(), lib.clone());
    let (main, visual) = crate::ui::u56_tests::root_shell(&app, cx);
    crate::ui::kit::resize(visual, 1280., 900.);
    let view = main.read_with(visual, |main, _| main.actions_surface().view().clone());
    app.update(visual, |s, cx| s.navigate(Route::Today, cx));
    visual.run_until_parked();
    click(visual, "today-action-meeting-0", gpui::Role::Button);
    main.read_with(visual, |main, cx| {
        assert_eq!(app.read(cx).route(), &Route::meeting(meeting.clone()));
        let tab = main.meeting_view().unwrap().read(cx).tab();
        assert_eq!(tab, crate::views::meeting::MeetingTab::Transcript);
    });
    app.update(visual, |s, cx| s.navigate(Route::Today, cx));
    visual.run_until_parked();
    click(visual, "today-action-done-0", gpui::Role::CheckBox);
    for due in [Due::Today, Due::Week] {
        let filters = Filters {
            due,
            status: Status::Done,
            ..Default::default()
        };
        let done = data::read(&lib, &filters, None).unwrap().actions;
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].status, ActionStatus::Done);
        assert_eq!(done[0].due, Some(today));
    }
    click(visual, "today-action-undo", gpui::Role::Button);
    assert!(items(&lib).iter().all(|a| a.status == ActionStatus::Open));
    click(visual, "today-actions-due", gpui::Role::Button);
    view.read_with(visual, |v, cx| {
        assert_eq!(app.read(cx).route(), &Route::Actions);
        assert_eq!(v.filters.due, Due::Today);
        let rows = &v.results.as_ref().unwrap().actions;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].due, Some(today));
    });
}

#[gpui::test]
fn missing_summary_footer_navigates_to_the_filtered_meeting_library(cx: &mut TestAppContext) {
    use broscribe_core::schema::ImportKind;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    seed(&lib, 0);
    ops::with_index(&lib, |tx, index| {
        for (title, kind) in [
            ("Workshop without notes", ImportKind::Meeting),
            ("Recorded lecture", ImportKind::OtherAudio),
        ] {
            let mut meeting = Meeting::new(
                MeetingId::random(),
                MeetingSource::Import,
                chrono::Local::now().fixed_offset(),
            );
            meeting.import_kind = kind;
            meeting.title = Some(title.into());
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)?;
        }
        Ok(())
    })
    .unwrap();
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount_in_shell(app.clone(), cx);
    assert_eq!(
        view.read_with(visual, |v, _| v
            .results
            .as_ref()
            .unwrap()
            .catalog
            .without_summary),
        1
    );
    crate::ui::kit::dialog_gate::click(visual, "actions-without-summary", gpui::Role::Button);
    visual.update(|window, cx| {
        assert_eq!(app.read(cx).route(), &Route::Meetings);
        let tree = draw_and_read(window, cx);
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.name == "Remove filter No summary")
        );
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.name.contains("Workshop without notes"))
        );
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.name.contains("Recorded lecture"))
        );
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.name.contains("Synthetic trial"))
        );
    });
}

#[test]
fn action_sorts_keep_status_groups_and_put_unset_fields_last() {
    use broscribe_core::manual_actions::Create;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (_, _, owner) = seed(&lib, 0);
    let today = chrono::Local::now().date_naive();
    for (text, owner, due) in [
        ("Task one", None, Some(today)),
        ("Task two", Some(owner), None),
        ("Task three", None, today.succ_opt()),
    ] {
        data::save_fields(
            &lib,
            None,
            Create {
                text: text.into(),
                owner,
                due,
                ..Default::default()
            },
            false,
        )
        .unwrap();
    }
    let mut filter = Filters {
        words: "Task".into(),
        ..Default::default()
    };
    let result = data::read(&lib, &filter, None).unwrap();
    assert_eq!(
        result
            .actions
            .iter()
            .map(|a| a.text.as_str())
            .collect::<Vec<_>>(),
        ["Task one", "Task three", "Task two"]
    );
    let reverse = data::write(&lib, Edit::set(&result.actions[0], ActionStatus::Dropped)).unwrap();
    data::write(&lib, Edit::toggle(&result.actions[1])).unwrap();
    filter.sort = data::Sort::Owner;
    let result = data::read(&lib, &filter, None).unwrap();
    assert_eq!(result.open_count, 1);
    assert_eq!(
        result.actions.iter().map(|a| a.status).collect::<Vec<_>>(),
        [
            ActionStatus::Open,
            ActionStatus::Done,
            ActionStatus::Dropped
        ]
    );
    data::write(&lib, reverse).unwrap();
    let result = data::read(&lib, &filter, None).unwrap();
    assert_eq!(result.open_count, 2);
    assert_eq!(result.actions[0].text, "Task two");
    assert_eq!(result.actions[1].text, "Task one");
}

#[gpui::test]
fn escape_returns_from_the_new_action_form_and_row_menu_to_their_openers(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::{click, draw};
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (meeting, _, _) = seed(&lib, 0);
    let (view, visual) = mount_in_shell(state(cx, dir.path(), lib.clone()), cx);
    click(visual, "actions-new", gpui::Role::Button);
    visual.simulate_input("Cancel this draft");
    visual.simulate_keystrokes("escape");
    draw(visual);
    visual.update(|window, cx| {
        assert!(view.read(cx).editor.is_none());
        assert!(view.read(cx).new_action_focus.is_focused(window));
    });
    assert!(
        broscribe_core::manual_actions::load(&lib)
            .unwrap()
            .is_empty()
    );
    let trigger = format!("actions-options-{meeting}-action-1");
    click(visual, &trigger, gpui::Role::Button);
    visual.simulate_keystrokes("escape");
    draw(visual);
    let opener = visual.update(|window, cx| window.focused(cx).unwrap());
    press(visual, "enter");
    draw(visual);
    visual.simulate_keystrokes("home enter");
    draw(visual);
    assert!(view.read_with(visual, |v, _| v.editor.is_some()));
    visual.simulate_keystrokes("escape");
    draw(visual);
    visual.update(|window, cx| {
        assert!(view.read(cx).editor.is_none());
        assert!(opener.is_focused(window));
    });
}

/// F23: the form offered today, tomorrow, two Sundays or none, so an action
/// due on another day could only be made from the CLI.
#[gpui::test]
fn an_exact_due_date_is_chosen_cleared_and_kept_from_the_keyboard(cx: &mut TestAppContext) {
    use crate::ui::kit::{
        dialog_gate::{click, draw},
        focused_node, tab_to,
    };
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (view, visual) = mount_in_shell(state(cx, dir.path(), lib.clone()), cx);
    let today = chrono::Local::now().date_naive();
    let reason = |visual: &mut VisualTestContext| {
        view.read_with(visual, |v, cx| {
            v.editor.as_ref().unwrap().fields(today, cx).err()
        })
    };
    let calendar_open = |visual: &mut VisualTestContext| {
        view.read_with(visual, |v, cx| {
            v.editor.as_ref().unwrap().date.read(cx).is_open(cx)
        })
    };
    let keys = |visual: &mut VisualTestContext, keys: &[&'static str]| {
        for key in keys {
            press(visual, key);
            draw(visual);
        }
    };
    let on_picker = |visual: &mut VisualTestContext| {
        visual.update(|window, cx| {
            let focus = view.read(cx).editor.as_ref().unwrap().due_focus.borrow();
            focus.as_ref().unwrap().is_focused(window)
        })
    };
    let to_picker = |visual: &mut VisualTestContext| {
        assert!(
            (0..40).any(|_| {
                visual.simulate_keystrokes("tab");
                draw(visual);
                on_picker(visual)
            }),
            "Tab reaches the due date picker"
        );
    };
    let start_from = |visual: &mut VisualTestContext, preset: CopyKey| {
        view.update_in(visual, |v, window, cx| {
            let editor = v.editor.as_mut().unwrap();
            editor.preset = Some(preset);
            editor.text.update(cx, |text, cx| text.focus(window, cx));
            cx.notify();
        });
        draw(visual);
        to_picker(visual);
    };
    click(visual, "actions-new", gpui::Role::Button);
    visual.simulate_input("Book the room");

    // Without a deadline there is no day to start from: Escape closes only
    // the calendar, and Save waits for a day.
    start_from(visual, CopyKey::ActionsNoDue);
    keys(visual, &["enter", "down", "enter"]);
    assert!(calendar_open(visual));
    keys(visual, &["escape"]);
    assert!(!calendar_open(visual));
    assert_eq!(reason(visual), Some(CopyKey::MeetingActionChooseDate));

    // From this week's Sunday, the arrow keys move on to the next Thursday.
    start_from(visual, CopyKey::ActionsThisWeek);
    keys(visual, &["enter", "down", "down", "down", "enter"]);
    keys(visual, &["right", "right", "right", "right", "enter"]);
    let thursday = broscribe_core::index::week_end(today) + chrono::Days::new(4);
    assert!(!calendar_open(visual));
    click(visual, "action-save", gpui::Role::Button);
    let saved = items(&lib).pop().unwrap();
    assert_eq!(saved.due, Some(thursday));

    // Editing shows that day and changes nothing until another is chosen.
    let menu = format!("actions-options--{}", saved.action_id);
    click(visual, &menu, gpui::Role::Button);
    visual.simulate_keystrokes("home enter");
    visual.run_until_parked();
    let field = visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        tree.nodes[tree.find("action-edit-date-button")]
            .name
            .clone()
    });
    assert!(field.contains(&thursday.format("%B %-d, %Y").to_string()));
    assert_eq!(reason(visual), Some(CopyKey::ActionsNoChanges));

    // A day a preset also names stays in the field, which keeps focus.
    click(visual, "action-edit-date-button", gpui::Role::Button);
    keys(visual, &["left", "left", "left", "left", "enter"]);
    let focused = visual.update(|window, _| focused_node(window));
    assert!(focused.1.starts_with("Due date, Sunday"));
    assert_eq!(reason(visual), None);

    // Clear hands over to No due date, and focus stays in the form.
    click(visual, "action-edit-date-button", gpui::Role::Button);
    click(visual, "action-edit-date-clear", gpui::Role::Button);
    assert!(on_picker(visual), "Clear returns focus to the picker");
    click(visual, "action-save", gpui::Role::Button);
    let saved = items(&lib).pop().unwrap();
    assert_eq!(saved.due, None);

    // Another choice closes a calendar left open, which then opens afresh.
    click(visual, &menu, gpui::Role::Button);
    visual.simulate_keystrokes("home enter");
    to_picker(visual);
    keys(visual, &["enter", "down", "enter"]);
    to_picker(visual);
    assert!(calendar_open(visual), "focus can leave the open calendar");
    keys(visual, &["enter", "up", "enter"]);
    assert!(!calendar_open(visual));
    keys(visual, &["enter", "down", "enter", "enter"]);
    assert!(!calendar_open(visual));
    assert_eq!(reason(visual), None, "Enter chose the focused day");

    // A refused save brings the field back without its calendar.
    keys(visual, &["enter"]);
    assert!(calendar_open(visual));
    data::write(&lib, data::Edit::toggle(&saved)).unwrap();
    view.update_in(visual, |v, window, cx| {
        let text = v.editor.as_ref().unwrap().text.clone();
        text.update(cx, |text, cx| text.focus(window, cx));
    });
    keys(visual, &["enter"]);
    assert!(!calendar_open(visual));

    // Back on the button, one Escape closes the calendar, the next the form.
    assert!(tab_to(visual, "Due date, "));
    keys(visual, &["enter"]);
    assert!(tab_to(visual, "Due date, "));
    assert!(calendar_open(visual));
    keys(visual, &["escape"]);
    assert!(!calendar_open(visual));
    let focused = visual.update(|window, _| focused_node(window));
    assert!(focused.1.starts_with("Due date, "));
    let text = view.read_with(visual, |v, cx| {
        v.editor.as_ref().unwrap().text.read(cx).value().to_string()
    });
    assert_eq!(text, "Book the room");
    keys(visual, &["escape"]);
    assert!(view.read_with(visual, |v, _| v.editor.is_none()));
}

#[gpui::test]
fn the_exact_due_date_fits_and_is_reached_at_largest_in_every_language(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount_in_shell(app.clone(), cx);
    click(visual, "actions-new", gpui::Role::Button);
    view.update_in(visual, |v, window, cx| {
        let editor = v.editor.as_mut().unwrap();
        editor.preset = Some(CopyKey::MeetingActionChooseDate);
        editor.date.update(cx, |date, cx| {
            let day = chrono::NaiveDate::from_ymd_opt(2026, 9, 30);
            date.set_date(kit::DateSelection::Single(day), window, cx);
        });
        cx.notify();
    });
    crate::ui::kit::resize(visual, 900., 640.);
    shell_text_size(&app, visual, ReadingSize::Largest);
    for locale in [i18n::Locale::EnUs, i18n::Locale::PtBr, i18n::Locale::FrFr] {
        visual.update(|_, cx| i18n::apply_locale(locale, cx));
        visual.run_until_parked();
        let day = chrono::NaiveDate::from_ymd_opt(2026, 9, 30).unwrap();
        let name = format!(
            "{}, {}",
            i18n::t_in(locale, CopyKey::ActionsDue),
            crate::ui::format::calendar_day_in(locale, day)
        );
        crate::ui::kit::assert_tab_stops(visual, &name, &[&name]);
    }
}

#[gpui::test]
fn a_meeting_without_a_summary_shows_its_manual_actions_and_opens_them(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (_, meeting, _) = seed(&lib, 0);
    ops::with_index(&lib, |tx, index| {
        let mut plain = tx.library().load_meeting(&meeting)?;
        plain.enrichment = None;
        tx.save_meeting(&plain)?;
        index.upsert_meeting(tx, &plain)
    })
    .unwrap();
    let add = |text: &str, meeting_id: Option<MeetingId>| {
        let fields = broscribe_core::manual_actions::Create {
            text: text.into(),
            meeting_id,
            ..Default::default()
        };
        data::save_fields(&lib, None, fields, false).unwrap();
    };
    add("Print the map", Some(meeting.clone()));
    add("Water the plants", None);
    let app = state(cx, dir.path(), lib.clone());
    app.update(cx, |s, cx| s.open_meeting(meeting.clone(), cx));
    let (shell, visual) = crate::ui::u56_tests::root_shell(&app, cx);
    crate::ui::kit::resize(visual, 1440., 900.);
    let page = shell.read_with(visual, |shell, _| shell.meeting_view().unwrap().clone());
    page.update(visual, |page, cx| {
        page.set_tab(crate::views::meeting::MeetingTab::Overview, cx)
    });
    visual.run_until_parked();
    let count = |visual: &mut VisualTestContext| {
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            tree.read(tree.find("meeting-linked-actions")).1.to_owned()
        })
    };
    assert_eq!(count(visual), "1 manual action");
    // Added elsewhere: meeting.json is unchanged, the count still follows.
    add("Fold the map", Some(meeting.clone()));
    app.update(visual, |s, cx| {
        let index = crate::watch::Changes {
            index: true,
            ..Default::default()
        };
        s.library_changed(&index, cx)
    });
    visual.run_until_parked();
    assert_eq!(count(visual), "2 manual actions");
    assert!(crate::ui::kit::tab_to(visual, "Open Actions"));
    press(visual, "enter");
    let view = shell.read_with(visual, |shell, _| shell.actions_surface().view().clone());
    view.read_with(visual, |view, cx| {
        assert_eq!(app.read(cx).route(), &Route::Actions);
        assert_eq!(view.filters.meeting.as_ref(), Some(&meeting));
        let rows = &view.results.as_ref().unwrap().actions;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|a| a.meeting_id.as_ref() == Some(&meeting)));
    });
}

#[gpui::test]
fn a_profile_completes_its_actions_and_opens_their_meeting_and_the_filtered_list(
    cx: &mut TestAppContext,
) {
    use crate::ui::kit::dialog_gate::click;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, _, person) = seed(&lib, 1);
    let app = state(cx, dir.path(), lib.clone());
    let profile = Route::People {
        person: Some(person.clone()),
    };
    app.update(cx, |s, cx| s.navigate(profile.clone(), cx));
    cx.update(|cx| crate::menu::install_app_menu(Some(&app), |_, _| {}, cx));
    let (shell, visual) = crate::ui::u56_tests::root_shell(&app, cx);
    crate::ui::kit::resize(visual, 1440., 900.);
    visual.run_until_parked();
    let open = || {
        items(&lib)
            .iter()
            .filter(|a| {
                a.owner_person_id.as_ref() == Some(&person) && a.status == ActionStatus::Open
            })
            .count()
    };
    assert_eq!(open(), 2);
    assert!(crate::ui::kit::tab_to(visual, "Done: Calibrate compass"));
    press(visual, "space");
    assert_eq!(open(), 1);
    visual.update(|_, cx| {
        let edit = cx
            .get_menus()
            .unwrap()
            .into_iter()
            .find(|menu| menu.name == "Edit")
            .unwrap();
        assert!(edit.items.iter().any(|item| matches!(
            item,
            gpui::OwnedMenuItem::Action { name, disabled: false, .. }
                if name == "Undo Action Item Status Change"
        )));
    });
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(tree.all("person-action-done-0").len(), 1);
        assert!(tree.all("person-action-done-1").is_empty());
    });
    assert!(crate::ui::kit::tab_to(visual, "Undo status change"));
    press(visual, "enter");
    assert_eq!(open(), 2);
    assert!(crate::ui::kit::tab_to(visual, "Synthetic trial"));
    press(visual, "enter");
    shell.read_with(visual, |shell, cx| {
        assert_eq!(app.read(cx).route(), &Route::meeting(first.clone()));
        // At the line the action points to, not on the summary.
        let tab = shell.meeting_view().unwrap().read(cx).tab();
        assert_eq!(tab, crate::views::meeting::MeetingTab::Transcript);
    });
    app.update(visual, |s, cx| s.navigate(profile, cx));
    visual.run_until_parked();
    click(visual, "person-all-actions", gpui::Role::Button);
    let view = shell.read_with(visual, |shell, _| shell.actions_surface().view().clone());
    view.read_with(visual, |view, cx| {
        assert_eq!(app.read(cx).route(), &Route::Actions);
        assert_eq!(view.filters.owner.as_ref(), Some(&person));
        assert_eq!(view.results.as_ref().unwrap().actions.len(), 2);
    });
}

#[gpui::test]
fn a_profile_cannot_complete_an_action_reassigned_to_someone_else(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, second, person) = seed(&lib, 0);
    let app = state(cx, dir.path(), lib.clone());
    let profile = Route::People {
        person: Some(person),
    };
    app.update(cx, |s, cx| s.navigate(profile, cx));
    let (_, visual) = crate::ui::u56_tests::root_shell(&app, cx);
    crate::ui::kit::resize(visual, 1440., 900.);
    visual.run_until_parked();
    // The page has not heard of the change: its first row still offers Done.
    let refused = |visual: &mut VisualTestContext, meeting: &MeetingId| {
        crate::ui::kit::dialog_gate::click(visual, "person-action-done-0", gpui::Role::CheckBox);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("person-action-status")).1,
                i18n::t(CopyKey::ActionsChanged, cx)
            );
        });
        let saved = lib.load_meeting(meeting).unwrap().enrichment.unwrap();
        assert_eq!(saved.actions[0].status, ActionStatus::Open);
    };

    let other = Person::new(PersonId::parse("p-0000e2").unwrap(), "Kim Example");
    ops::with_index(&lib, |tx, index| {
        tx.save_person(&other)?;
        index.upsert_person(tx, &other)?;
        let change = ops::ActionEdit {
            owner: Some(other.id.clone()),
            ..Default::default()
        };
        ops::edit_action(tx, index, &first, "action-1", change)
    })
    .unwrap();
    refused(visual, &first);

    // Saved, but not indexed yet: the index still names the previous owner.
    lib.write(|tx| {
        let mut saved = tx.library().load_meeting(&second)?;
        let result = saved.enrichment.as_mut().unwrap();
        result.line_people.insert("P1".into(), other.id.clone());
        tx.save_meeting(&saved)
    })
    .unwrap();
    refused(visual, &second);
}

#[gpui::test]
fn actions_opened_from_a_meeting_never_show_the_rows_of_the_one_before(cx: &mut TestAppContext) {
    use crate::state::AppEvent;
    use crate::ui::kit::dialog_gate::click;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, second, _) = seed(&lib, 0);
    let app = state(cx, dir.path(), lib.clone());
    let (view, visual) = mount_in_shell(app.clone(), cx);
    let open = |visual: &mut VisualTestContext, meeting: &MeetingId| {
        app.update(visual, |s, cx| s.open_meeting(meeting.clone(), cx));
        visual.run_until_parked();
        app.update(visual, |_, cx| {
            cx.emit(AppEvent::OpenLinkedActions {
                meeting: Some(meeting.clone()),
                owner: None,
            })
        });
        visual.run_until_parked();
    };
    let shown = |visual: &VisualTestContext| {
        view.read_with(visual, |view, _| {
            view.results.as_ref().map(|results| {
                results
                    .actions
                    .iter()
                    .map(|a| a.meeting_id.clone().unwrap())
                    .collect::<Vec<_>>()
            })
        })
    };
    open(visual, &first);
    assert_eq!(shown(visual), Some(vec![first.clone()]));
    // The next read fails: its error stands alone.
    std::fs::remove_dir_all(lib.root().join(".index")).unwrap();
    open(visual, &second);
    assert_eq!(shown(visual), None);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        tree.find("actions-read-error");
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.name.contains("Calibrate compass"))
        );
    });
    lib.write(|tx| Index::rebuild(tx)).unwrap();
    click(visual, "actions-retry", gpui::Role::Button);
    visual.run_until_parked();
    assert_eq!(shown(visual), Some(vec![second]));
    visual.update(|window, cx| {
        let words = view.read(cx).words.clone();
        assert!(words.read(cx).focus_handle(cx).contains_focused(window, cx));
    });
}

#[gpui::test]
fn f27_copy_list_copies_visible_actions_and_decisions_with_meeting_titles_and_status_notice(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, second, _) = seed(&lib, 0);
    // Attach private Saved Notes to verify Copy list never leaks notes_body,
    // and mark the second meeting's action Done to verify status formatting.
    ops::with_index(&lib, |tx, index| {
        let mut m1 = tx.load_meeting(&first)?;
        m1.notes_body = Some("PRIVATE_SAVED_NOTE_DO_NOT_COPY".into());
        tx.save_meeting(&m1)?;
        index.upsert_meeting(tx, &m1)?;
        ops::set_action_status(tx, index, &second, "action-1", ActionStatus::Done)
    })
    .unwrap();

    let lib_root = lib.root().to_path_buf();
    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount(app, cx);
    visual.simulate_resize(size(px(1280.), px(800.)));
    visual.run_until_parked();

    // Filter Actions to the first meeting only, then click "Copy list".
    view.update(visual, |view, cx| {
        view.filters.meeting = Some(first.clone());
        view.filter_changed(false, cx);
    });
    visual.run_until_parked();
    let copy_bounds = visual
        .debug_bounds("actions-copy-list")
        .expect("Copy list button");
    visual.simulate_click(copy_bounds.center(), gpui::Modifiers::none());
    visual.run_until_parked();

    let copied_actions = visual
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("actions copied to clipboard");
    assert!(
        copied_actions.contains("- [ ] Calibrate compass"),
        "{copied_actions}"
    );
    assert!(
        copied_actions.contains("Synthetic trial"),
        "{copied_actions}"
    );
    assert!(
        !copied_actions.contains("Synthetic rehearsal"),
        "must only copy currently visible filtered rows: {copied_actions}"
    );
    assert!(
        !copied_actions.contains("PRIVATE_SAVED_NOTE_DO_NOT_COPY"),
        "must never copy private Saved Notes: {copied_actions}"
    );
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        let status = tree.find("actions-copy-status");
        assert_eq!(tree.nodes[status].role, "Status");
        assert_eq!(tree.read(status).1, "Copied 1 action item.");
    });

    // While a debounced filter read is still pending, Copy list is disabled and
    // refuses to overwrite a distinct clipboard sentinel with stale rows.
    visual.write_to_clipboard(gpui::ClipboardItem::new_string(
        "SENTINEL_PRIOR_CLIPBOARD".into(),
    ));
    view.update(visual, |view, cx| {
        view.filters.words = "unmatched-pending-token".into();
        view.filter_changed(true, cx);
    });
    visual.update(|window, cx| {
        window.draw(cx).clear(cx);
        let copy_snap = gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|n| {
                n.path()
                    .last()
                    .is_some_and(|part| part.to_string() == "actions-copy-list")
            })
            .expect("Copy list button snapshot");
        assert_eq!(
            copy_snap.disabled(),
            Some(true),
            "Copy list must be disabled while a filter read is pending"
        );
    });
    view.update_in(visual, |view, window, cx| view.copy_list(window, cx));
    assert_eq!(
        visual.read_from_clipboard().and_then(|item| item.text()),
        Some("SENTINEL_PRIOR_CLIPBOARD".into()),
        "copy_list must not overwrite clipboard with stale rows while a filter read is pending"
    );

    // Clear filter so both Open and Done actions are visible, and copy again.
    view.update_in(visual, |view, window, cx| view.clear(window, cx));
    visual.run_until_parked();
    let copy_bounds = visual.debug_bounds("actions-copy-list").unwrap();
    visual.simulate_click(copy_bounds.center(), gpui::Modifiers::none());
    visual.run_until_parked();
    let both_actions = visual
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap();
    assert!(
        both_actions.contains("- [ ] Calibrate compass"),
        "{both_actions}"
    );
    assert!(
        both_actions.contains("- [x] Calibrate compass"),
        "{both_actions}"
    );
    assert!(both_actions.contains("Synthetic trial"), "{both_actions}");
    assert!(
        both_actions.contains("Synthetic rehearsal"),
        "{both_actions}"
    );

    // Click the real Decisions tab: previous Actions copy notice clears via the
    // real tab-click handler; clicking Copy list copies visible decisions grouped
    // by meeting title with accessible notice.
    let decisions_tab = visual.update(|window, cx| {
        window.draw(cx).clear(cx);
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.role() == Some(gpui::Role::Tab) && node.label() == Some("Decisions"))
            .expect("Decisions tab")
            .bounds()
    });
    visual.simulate_click(decisions_tab.center(), gpui::Modifiers::none());
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.element_id.as_deref() == Some("actions-copy-status")),
            "clicking Decisions tab must clear previous Actions copy notice"
        );
    });
    let copy_bounds = visual.debug_bounds("actions-copy-list").unwrap();
    visual.simulate_click(copy_bounds.center(), gpui::Modifiers::none());
    visual.run_until_parked();
    let copied_decisions = visual
        .read_from_clipboard()
        .and_then(|item| item.text())
        .unwrap();
    assert!(
        copied_decisions.contains("Synthetic trial"),
        "{copied_decisions}"
    );
    assert!(
        copied_decisions.contains("- Use compass"),
        "{copied_decisions}"
    );
    assert!(
        !copied_decisions.contains("PRIVATE_SAVED_NOTE_DO_NOT_COPY"),
        "{copied_decisions}"
    );
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        let status = tree.find("actions-copy-status");
        assert_eq!(tree.nodes[status].role, "Status");
        assert_eq!(tree.read(status).1, "Copied 2 decisions.");
    });

    // Opening the new-action editor from Decisions switches back to Actions via
    // set_pane and clears the Decisions copy notice.
    view.update_in(visual, |view, window, cx| {
        view.begin(None, None, None, window, cx);
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.element_id.as_deref() == Some("actions-copy-status")),
            "switching back to Actions via + New action must clear Decisions copy notice"
        );
    });
    view.update_in(visual, |view, window, cx| {
        view.cancel_editor(window, cx);
    });
    visual.run_until_parked();

    // Filter so nothing matches: Copy list is disabled and leaves clipboard unchanged.
    view.update(visual, |view, cx| {
        view.filters.words = "unmatched-synthetic-token-xyz".into();
        view.filter_changed(false, cx);
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.element_id.as_deref() == Some("actions-copy-status")),
            "filter change clears stale copy notice"
        );
    });
    let before = visual.read_from_clipboard().and_then(|item| item.text());
    let copy_bounds = visual.debug_bounds("actions-copy-list").unwrap();
    visual.simulate_click(copy_bounds.center(), gpui::Modifiers::none());
    visual.run_until_parked();
    assert_eq!(
        visual.read_from_clipboard().and_then(|item| item.text()),
        before
    );

    // On a failed filter read while stale results remain loaded, Copy list is
    // disabled and refuses to overwrite the clipboard.
    view.update_in(visual, |view, window, cx| view.clear(window, cx));
    visual.run_until_parked();
    visual.write_to_clipboard(gpui::ClipboardItem::new_string(
        "SENTINEL_FAILED_READ_CLIPBOARD".into(),
    ));
    std::fs::remove_dir_all(lib_root.join(".index")).unwrap();
    view.update(visual, |view, cx| {
        view.filters.words = "triggers-failed-read".into();
        view.filter_changed(false, cx);
    });
    visual.run_until_parked();
    assert!(
        view.read_with(visual, |view, _| {
            view.results.is_some() && view.read_error.is_some()
        }),
        "failed filter read should retain stale results while setting read_error"
    );
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        tree.find("actions-read-error");
        let copy_snap = gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|n| {
                n.path()
                    .last()
                    .is_some_and(|part| part.to_string() == "actions-copy-list")
            })
            .expect("Copy list button snapshot on failed read");
        assert_eq!(
            copy_snap.disabled(),
            Some(true),
            "Copy list must be disabled after a failed filter read"
        );
    });
    view.update_in(visual, |view, window, cx| view.copy_list(window, cx));
    assert_eq!(
        visual.read_from_clipboard().and_then(|item| item.text()),
        Some("SENTINEL_FAILED_READ_CLIPBOARD".into()),
        "copy_list must not overwrite clipboard after a failed filter read"
    );
}

#[gpui::test]
fn f27_copy_list_localizes_unnamed_self_and_preserves_fallbacks_across_tabs(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("lib")).unwrap();
    let (first, _, named_id) = seed(&lib, 0);
    let self_id = PersonId::parse("p-0000f1").unwrap();
    let blank_other_id = PersonId::parse("p-0000b2").unwrap();
    ops::with_index(&lib, |tx, index| {
        let mut me = Person::new(self_id.clone(), "");
        me.is_self = true;
        let blank_other = Person::new(blank_other_id.clone(), "   ");
        tx.save_person(&me)?;
        index.upsert_person(tx, &me)?;
        tx.save_person(&blank_other)?;
        index.upsert_person(tx, &blank_other)?;

        let mut m1 = tx.load_meeting(&first)?;
        m1.enrichment = Some(
            serde_json::from_value(json!({
                "provider": "synthetic",
                "created_at": m1.started_at,
                "summary": "Synthetic summary",
                "topics": ["Navigation"],
                "line_people": {
                    "P1": self_id.as_str(),
                    "P2": named_id.as_str(),
                    "P3": blank_other_id.as_str(),
                },
                "actions": [
                    {"id": "a-self", "text": "Self task", "at_s": 8., "owner_name": "P1"},
                    {"id": "a-named", "text": "Named task", "at_s": 8., "owner_name": "P2"},
                    {"id": "a-blank", "text": "Fallback task", "at_s": 8., "owner_name": "P3"},
                    {"id": "a-none", "text": "Unassigned task", "at_s": 8.},
                ],
                "decisions": [
                    {"id": "d-self", "text": "Self decision", "at_s": 8., "by_name": "P1"},
                    {"id": "d-named", "text": "Named decision", "at_s": 8., "by_name": "P2"},
                    {"id": "d-blank", "text": "Fallback decision", "at_s": 8., "by_name": "P3"},
                    {"id": "d-none", "text": "Unassigned decision", "at_s": 8.},
                ],
            }))
            .unwrap(),
        );
        tx.save_meeting(&m1)?;
        index.upsert_meeting(tx, &m1)
    })
    .unwrap();

    let app = state(cx, dir.path(), lib);
    let (view, visual) = mount(app, cx);
    visual.simulate_resize(size(px(1280.), px(800.)));
    visual.update(|_, cx| i18n::apply_locale(i18n::Locale::PtBr, cx));
    visual.run_until_parked();

    // Verify blank non-self catalog entry falls back to item label while unnamed
    // self uses localized ActionsMe.
    view.read_with(visual, |view, _| {
        let catalog = &view.results.as_ref().unwrap().catalog;
        assert_eq!(
            person_label(i18n::Locale::PtBr, catalog, Some(&self_id), None).as_deref(),
            Some("Eu")
        );
        assert_eq!(
            person_label(
                i18n::Locale::PtBr,
                catalog,
                Some(&blank_other_id),
                Some("Fallback Voice")
            )
            .as_deref(),
            Some("Fallback Voice")
        );
        assert_eq!(
            person_label(i18n::Locale::PtBr, catalog, Some(&blank_other_id), None),
            None
        );
    });

    // Limit to `first` and copy Actions in pt-BR.
    view.update(visual, |view, cx| {
        view.filters.meeting = Some(first.clone());
        view.filter_changed(false, cx);
    });
    visual.run_until_parked();
    view.update_in(visual, |view, window, cx| view.copy_list(window, cx));
    let actions_pt = visual
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("copied actions in pt-BR");
    assert!(
        actions_pt.contains("- [ ] Self task (Eu) — Synthetic trial"),
        "unnamed self must copy localized ActionsMe in Actions: {actions_pt}"
    );
    assert!(
        actions_pt.contains("- [ ] Named task (Rivo Example) — Synthetic trial"),
        "named person must keep actual name: {actions_pt}"
    );
    assert!(
        actions_pt.contains("- [ ] Fallback task (Unknown) — Synthetic trial"),
        "blank non-self catalog name must fall back to item owner label: {actions_pt}"
    );
    assert!(
        actions_pt.contains("- [ ] Unassigned task — Synthetic trial"),
        "genuinely unassigned action must omit owner: {actions_pt}"
    );

    // Switch to Decisions tab and copy in pt-BR.
    view.update(visual, |view, cx| {
        view.set_pane(Pane::Decisions);
        cx.notify();
    });
    visual.run_until_parked();
    view.update_in(visual, |view, window, cx| view.copy_list(window, cx));
    let decisions_pt = visual
        .read_from_clipboard()
        .and_then(|item| item.text())
        .expect("copied decisions in pt-BR");
    assert!(
        decisions_pt.contains("- Self decision (Eu)"),
        "unnamed self must copy localized ActionsMe in Decisions: {decisions_pt}"
    );
    assert!(
        decisions_pt.contains("- Named decision (Rivo Example)"),
        "{decisions_pt}"
    );
    assert!(
        decisions_pt.contains("- Fallback decision (Unknown)"),
        "blank non-self catalog name must fall back to item author label: {decisions_pt}"
    );
    assert!(
        decisions_pt
            .lines()
            .any(|line| line == "- Unassigned decision"),
        "genuinely unassigned decision must omit author: {decisions_pt}"
    );

    visual.update(|_, cx| i18n::apply_locale(i18n::Locale::EnUs, cx));
}
