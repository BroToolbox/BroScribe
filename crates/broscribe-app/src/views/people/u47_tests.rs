use super::*;
use crate::ui::a11y_tree::draw_and_read;
use crate::ui::kit::dialog_gate::{click, draw};
use broscribe_core::config::ReadingSize;
use broscribe_core::ops::playback_cache_path;
use broscribe_core::schema::{Meeting, ProcessingStatus, RecordingState, Source, VoiceprintSource};
use broscribe_platform::fakes::{FakeAudioPlayer, FakeMicCapture, FakeSystemInfo};
use gpui::component::Root;
use gpui::{TestAppContext, VisualTestContext, WindowHandle};

fn setup_deps() -> crate::views::setup::SetupDeps {
    crate::views::setup::SetupDeps {
        mic: Arc::new(FakeMicCapture::new(16_000)),
        system: Arc::new(FakeSystemInfo::default()),
    }
}

fn save_people(lib: &Library, people: &[&Person]) {
    lib.write(|tx| {
        let mut index = Index::open(tx.root())?;
        for &person in people {
            tx.save_person(person)?;
            index.upsert_person(tx, person)?;
        }
        Ok(())
    })
    .unwrap();
}

fn state(dir: &Path, lib: Library, cli: PathBuf, cx: &mut TestAppContext) -> Entity<AppState> {
    let paths = crate::test_support::test_paths(dir);
    cx.update(|cx| {
        crate::ui::theme::init(cx);
        cx.bind_keys(crate::ui::keymap::key_bindings(cx));
    });
    cx.new(|cx| {
        let mut state = AppState::new(
            crate::test_support::app_init(paths, Default::default(), lib, cli),
            cx,
        );
        state.set_local_jobs_allowed(false, cx);
        state
    })
}

fn state_with_fake_cli(
    dir: &Path,
    lib: Library,
    handler: impl crate::test_support::FakeCliFn,
    cx: &mut TestAppContext,
) -> Entity<AppState> {
    let paths = crate::test_support::test_paths(dir);
    cx.update(|cx| {
        crate::ui::theme::init(cx);
        cx.bind_keys(crate::ui::keymap::key_bindings(cx));
    });
    cx.new(|cx| {
        let mut state = AppState::new(
            crate::test_support::app_init_fake(paths, Default::default(), lib, handler),
            cx,
        );
        state.set_local_jobs_allowed(false, cx);
        state
    })
}

fn mounted(
    state: &Entity<AppState>,
    cx: &mut TestAppContext,
) -> (Entity<PeopleView>, WindowHandle<Root>) {
    let mut people = None;
    let window = cx.add_window(|window, cx| {
        let entity = cx.new(|cx| {
            let mut view = PeopleView::new(state.clone(), window, cx);
            view.setup_deps = Some(setup_deps());
            view
        });
        people = Some(entity.clone());
        Root::new(entity, window, cx)
    });
    (people.unwrap(), window)
}

fn select(view: &Entity<PeopleView>, person: &Person, cx: &mut VisualTestContext) {
    view.update(cx, |view, cx| view.select(person.id.clone(), cx));
    cx.run_until_parked();
    draw(cx);
}

fn people_window<'a>(
    state: &Entity<AppState>,
    reading_size: ReadingSize,
    cx: &'a mut TestAppContext,
) -> &'a mut VisualTestContext {
    let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
    std::fs::create_dir_all(&data_dir).unwrap();
    let (config, ()) = broscribe_core::config::Config::update(&data_dir, |config| {
        config.appearance.reading_size = reading_size;
        Ok(())
    })
    .unwrap();
    state.update(cx, |state, cx| {
        state.set_config(config, cx);
        state.navigate(crate::state::Route::People { person: None }, cx);
    });
    let (_, visual) = cx.add_window_view(|window, cx| {
        let main = cx.new(|cx| crate::ui::MainWindow::new(state.clone(), setup_deps(), window, cx));
        Root::new(main, window, cx)
    });
    visual.simulate_resize(gpui::size(1440., 900.).map(gpui::px));
    visual.run_until_parked();
    visual.refresh().unwrap();
    assert_eq!(
        visual.update(|window, _| window.rem_size()),
        gpui::Pixels::from(16.) * reading_size.scale(),
    );
    visual
}

#[gpui::test]
fn r38_forget_reports_retained_items_at_standard_size(cx: &mut TestAppContext) {
    forget_reports_retained_items(cx, ReadingSize::Standard);
}

#[test]
fn the_forget_report_reads_each_meeting_once() {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path()).unwrap();
    let person = Person::new(PersonId::random(), "Synthetic person");
    save_people(&lib, &[&person]);
    for n in 1..=3 {
        meeting_for(&lib, &person, n);
    }
    let items = lib
        .write(|tx| {
            let mut index = Index::open(tx.root())?;
            let outcome = broscribe_core::ops::forget_person(tx, &mut index, person.id.as_str())?;
            #[cfg(debug_assertions)]
            let before = broscribe_core::library::meeting_reads();
            let items = retained_after_forget(tx, &outcome, ForgetKind::Person, i18n::Locale::EnUs);
            #[cfg(debug_assertions)]
            assert_eq!(broscribe_core::library::meeting_reads() - before, 3);
            Ok(items)
        })
        .unwrap();
    assert_eq!(items.titles.len(), 3);
}

#[gpui::test]
fn r38_forget_reports_retained_items_in_a_single_pane(cx: &mut TestAppContext) {
    forget_reports_retained_items(cx, ReadingSize::Largest);
}

#[cfg(test)]
fn forget_reports_retained_items(cx: &mut TestAppContext, size: ReadingSize) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Synthetic person");
    let next = Person::new(PersonId::random(), "Workshop guest");
    save_people(&lib, &[&person, &next]);
    let mut meeting = meeting_for(&lib, &person, 1);
    let retained = lib.meeting_dir(&meeting.id).unwrap();
    use broscribe_core::schema::{Handling, Recording, RecordingSource};
    let primary = dir.path().join("primary.wav");
    let secondary = dir.path().join("secondary.wav");
    let missing = dir.path().join("missing.wav");
    for path in [&primary, &secondary] {
        std::fs::write(path, b"synthetic audio").unwrap();
    }
    meeting.recording = Some(Recording {
        state: RecordingState::Available,
        handling: Handling::Reference,
        path: primary.clone(),
        original_path: None,
        sha256: "ab".repeat(32),
        source_sha256: None,
        sources: [&primary, &secondary, &secondary, &missing]
            .into_iter()
            .map(|path| RecordingSource {
                path: path.clone(),
                track_index: 0,
                offset_s: 0.,
                sha256: "ab".repeat(32),
            })
            .collect(),
        bytes: 15,
        retention_override: None,
        delete_after: None,
    });
    lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let state = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    crate::ui::kit::resize(&mut visual, 1440., 900.);
    crate::ui::kit::use_text_size(&mut visual, size);
    people.update(&mut visual, |view, cx| {
        view.embedded = true;
        cx.notify();
    });
    select(&people, &person, &mut visual);
    people.update_in(&mut visual, |view, window, cx| {
        if size == ReadingSize::Largest {
            assert!(view.detail_is_visible());
        }
        view.ask_forget(ForgetKind::Person, window, cx);
    });
    draw(&mut visual);
    click(&mut visual, "forget-confirm-yes", Role::Button);
    visual.run_until_parked();
    assert!(lib.load_person(&person.id).is_err());
    assert!(retained.join("meeting.json").is_file());
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        let words = tree.read(tree.find("people-message")).1;
        for expected in [
            "Forgot Synthetic person",
            "left in place",
            "Synthetic working session 1",
        ] {
            assert!(words.contains(expected), "{size:?}: {words}");
        }
    });
    for locale in [i18n::Locale::PtBr, i18n::Locale::FrFr] {
        visual.update(|window, cx| {
            i18n::apply_locale(locale, cx);
            let tree = draw_and_read(window, cx);
            let words = tree.read(tree.find("people-message")).1;
            assert!(
                words.contains(i18n::t_in(locale, Key::PeopleStateRetained)),
                "{}",
                locale.tag()
            );
            assert!(words.contains("Synthetic working session 1"));
        });
    }
    click(&mut visual, "people-forget-copy", Role::Button);
    let copied = visual.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap());
    assert!(copied.starts_with("Forgot Synthetic person"));
    assert!(copied.contains(&retained.display().to_string()), "{copied}");
    for path in [&primary, &secondary] {
        assert_eq!(
            copied
                .lines()
                .filter(|line| *line == path.to_str().unwrap())
                .count(),
            1,
            "{copied}"
        );
    }
    assert!(!copied.contains(missing.to_str().unwrap()), "{copied}");
}

#[gpui::test]
fn a_profile_names_a_voice_in_the_language_of_the_app(cx: &mut TestAppContext) {
    use broscribe_core::config::AppLanguage;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Synthetic person");
    save_people(&lib, &[&person]);
    let mut meeting = meeting_for(&lib, &person, 1);
    let voice = broscribe_core::SpeakerId::new(2).unwrap();
    meeting
        .speakers
        .push(broscribe_core::schema::Speaker::new(voice, "system"));
    meeting.enrichment = Some(
        serde_json::from_value(serde_json::json!({
            "provider": "synthetic", "created_at": meeting.started_at,
            "actions": [{"id": "a1", "text": "{{S2}} sends the plan", "owner_name": person.name}],
        }))
        .unwrap(),
    );
    ops::with_index(&lib, |tx, index| {
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&state, ReadingSize::Standard, cx);
    let profile = crate::state::Route::People {
        person: Some(person.id.clone()),
    };
    state.update(visual, |state, cx| state.navigate(profile, cx));
    for (locale, voice) in [
        (i18n::Locale::EnUs, "Voice 2"),
        (i18n::Locale::PtBr, "Voz 2"),
    ] {
        state.update(visual, |state, cx| {
            let mut config = state.config().clone();
            config.app.language = AppLanguage::Fixed(locale);
            state.set_config(config, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            let words = format!("{voice} sends the plan");
            assert!(
                tree.nodes.iter().any(|node| node.name.contains(&words)),
                "{words}"
            );
        });
    }
}

#[gpui::test]
fn standard_people_count_shares_the_heading_row(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let people: Vec<_> = (1..=10)
        .map(|ix| Person::new(PersonId::random(), format!("Synthetic Person {ix:02}")))
        .collect();
    save_people(&lib, &people.iter().collect::<Vec<_>>());
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&state, ReadingSize::Standard, cx);
    let pane = visual.debug_bounds("people-list-pane").unwrap();
    let heading = visual.debug_bounds("people-list-heading").unwrap();
    let count = visual.debug_bounds("people-count").unwrap();
    let row = visual.debug_bounds("people-row-0").unwrap();
    assert!(pane.size.width > gpui::Pixels::from(1000.));
    assert!(heading.right() < count.left() && count.right() < pane.right());
    assert!(heading.top() <= count.center().y && count.center().y < heading.bottom());
    assert!(row.size.height >= gpui::Pixels::from(52.));
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        tree.assert_heading("people-list-heading", 2);
        assert_eq!(
            tree.read(tree.find("people-count")),
            ("Status", "10 people")
        );
    });
}

#[gpui::test]
fn largest_people_list_shows_two_complete_profiles(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let people: Vec<_> = (1..=10)
        .map(|ix| Person::new(PersonId::random(), format!("Synthetic Person {ix:02}")))
        .collect();
    save_people(&lib, &people.iter().collect::<Vec<_>>());
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&state, ReadingSize::Largest, cx);
    let viewport = visual.debug_bounds("people-list-viewport").unwrap();
    let first = visual.debug_bounds("people-row-0").unwrap();
    let second = visual.debug_bounds("people-row-1").unwrap();
    assert!(viewport.top() <= first.top());
    assert!(first.bottom() <= second.top());
    assert!(second.bottom() <= viewport.bottom());
    let track = gpui::component::scroll::Scrollbar::width();
    assert!(first.right() <= viewport.right() - track);
    assert!(second.right() <= viewport.right() - track);
}

#[cfg(test)]
#[gpui::test]
fn selected_people_row_clears_the_scrollbar_at_capture_size(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let people: Vec<_> = (1..=30)
        .map(|ix| Person::new(PersonId::random(), format!("Synthetic Person {ix:02}")))
        .collect();
    save_people(&lib, &people.iter().collect::<Vec<_>>());
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&state, ReadingSize::Standard, cx);
    let first = visual.debug_bounds("people-row-0").unwrap();
    visual.simulate_click(first.center(), gpui::Modifiers::none());
    visual.run_until_parked();
    draw(visual);
    click(visual, "person-back", Role::Button);
    let row = visual.debug_bounds("people-row-0").unwrap();
    let viewport = visual.debug_bounds("people-list-viewport").unwrap();
    let track = gpui::component::scroll::Scrollbar::width();
    assert!(
        row.right() <= viewport.right() - track,
        "Selected row {row:?} encroaches on the scrollbar in {viewport:?}"
    );
}

#[gpui::test]
fn largest_person_shows_voice_status_below_the_facts(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut person = Person::new(PersonId::random(), "Synthetic Volunteer");
    person.is_self = true;
    save_people(&lib, &[&person]);
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&state, ReadingSize::Largest, cx);
    let first = visual.debug_bounds("people-row-0").unwrap();
    visual.simulate_click(first.center(), gpui::Modifiers::none());
    visual.run_until_parked();
    visual.refresh().unwrap();
    let viewport = visual.debug_bounds("person-detail-viewport").unwrap();
    let header = visual.debug_bounds("person-profile-header").unwrap();
    let notes = visual.debug_bounds("person-notes-value").unwrap();
    let voice = visual.debug_bounds("person-voice-status").unwrap();
    assert!(viewport.top() <= header.top());
    assert!(header.bottom() <= notes.top());
    assert!(notes.bottom() < voice.top());
    assert!(voice.bottom() <= viewport.bottom());
    visual.update(|window, cx| {
        draw_and_read(window, cx).assert_heading("person-samples-heading", 2);
    });
    visual.simulate_resize(gpui::size(gpui::px(880.), gpui::px(720.)));
    for locale in i18n::Locale::ALL {
        visual.update(|_, cx| i18n::apply_locale(locale, cx));
        draw(visual);
        let status = visual
            .debug_bounds("person-identity-checks-status")
            .unwrap();
        let viewport = visual.debug_bounds("person-detail-viewport").unwrap();
        assert!(
            status.size.width > viewport.size.width * 0.5,
            "identity check {}",
            locale.tag()
        );
    }
}

#[gpui::test]
fn people_rows_keep_the_height_of_all_metadata_when_the_list_scrolls(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let people: Vec<_> = (1..=40)
        .map(|ix| Person::new(PersonId::random(), format!("Moonberry Person {ix:02}")))
        .collect();
    save_people(&lib, &people.iter().collect::<Vec<_>>());
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1120.), gpui::px(720.)));
    visual.update(|_, cx| {
        crate::ui::apply_reading_size(broscribe_core::config::ReadingSize::Largest, cx);
    });
    draw(&mut visual);
    visual.update(|window, cx| {
        let list = &people.read(cx).list_scroll;
        let first = list.bounds_for_item(0).unwrap();
        let second = list.bounds_for_item(1).unwrap();
        assert!(first.size.height > window.rem_size() * 2.);
        assert!(first.bottom() <= second.top());
        assert!(
            list.bounds_for_item(39).is_none(),
            "Off-screen rows stay unmeasured"
        );
        people.read(cx).focus_handle.clone().focus(window, cx);
    });
    draw(&mut visual);
    visual.simulate_keystrokes("end");
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(
            tree.read(tree.find("person-row-39"))
                .1
                .starts_with("Moonberry Person 40")
        );
        assert!(tree.all("person-row-0").is_empty());
        let list = &people.read(cx).list_scroll;
        let last = list.bounds_for_item(39).unwrap();
        assert!(last.bottom() <= list.viewport_bounds().bottom());
    });
}

#[gpui::test]
fn people_list_search_keyboard_and_self_metadata_are_mounted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut me = Person::new(PersonId::random(), "");
    me.is_self = true;
    let mut an = Person::new(
        PersonId::random(),
        "Anita Synthetic With An Exceptionally Long Display Name",
    );
    an.aliases.push("June Fiction".into());
    an.company = Some("Atelier Azur".into());
    an.role = Some("Éditrice".into());
    an.emails
        .push("anita.with.a.long.address@meetings.example.invalid".into());
    let zo = Person::new(PersonId::random(), "Zora Fiction");
    save_people(&lib, &[&me, &an, &zo]);
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(760.)));
    visual.update(|window, cx| people.read(cx).focus_handle.clone().focus(window, cx));
    draw(&mut visual);
    for (key, expected) in [
        ("end", &zo.id),
        ("home", &me.id),
        ("down", &an.id),
        ("up", &me.id),
        ("z o", &zo.id),
    ] {
        visual.simulate_keystrokes(key);
        visual.run_until_parked();
        people.read_with(&visual, |view, _| {
            assert_eq!(view.selected.as_ref(), Some(expected))
        });
    }
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("people-list")), ("ListBox", "People"));
        assert_eq!(tree.read(tree.find("people-count")), ("Status", "3 people"));
        assert_eq!(
            tree.read(tree.find("person-row-0")),
            (
                "ListBoxOption",
                "Me, You, No email, Not named in a meeting yet, No voice yet",
            )
        );
        assert_eq!(
            tree.read(tree.find("person-row-1")).1,
            format!(
                "{}, {}, Atelier Azur, Éditrice, Not named in a meeting yet, No voice yet",
                an.name, an.emails[0],
            )
        );
        let raw: serde_json::Value =
            serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
        assert!(raw["active_descendant_focus"].is_string());
    });
    visual.update(|window, cx| people.update(cx, |view, cx| view.focus_search(window, cx)));
    visual.simulate_keystrokes("c a r l");
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("people-none")),
            ("Status", "Nobody matches “carl”.")
        );
    });
    visual.simulate_keystrokes("escape a z u r space e d i t");
    people.read_with(&visual, |view, _| assert_eq!(view.visible_rows, [1]));
    visual.simulate_keystrokes("escape j u n e");
    people.read_with(&visual, |view, _| {
        assert_eq!(view.visible_rows, [1]);
        assert_eq!(view.selected.as_ref(), Some(&an.id));
    });
    visual.simulate_keystrokes("escape");
    people.read_with(&visual, |view, _| {
        assert_eq!(view.visible_rows.len(), 3);
        assert_eq!(view.selected.as_ref(), Some(&an.id));
    });
    visual.update(|_, cx| crate::i18n::apply_locale(crate::i18n::Locale::PtBr, cx));
    visual.simulate_keystrokes("e u");
    people.read_with(&visual, |view, _| assert_eq!(view.visible_rows, [0]));
}

#[gpui::test]
fn filtered_contacts_open_assigned_actions_and_return_to_the_same_row(cx: &mut TestAppContext) {
    use broscribe_core::manual_actions;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut person = Person::new(PersonId::random(), "Jo Fiction");
    person.company = Some("Cloud Museum".into());
    person.role = Some("Curator".into());
    save_people(&lib, &[&person]);
    lib.write(|tx| {
        let mut index = Index::open(tx.root())?;
        for number in 1..=6 {
            manual_actions::create(
                tx,
                &mut index,
                manual_actions::Create {
                    text: format!("Check gallery {number}"),
                    owner: Some(person.id.clone()),
                    due: chrono::NaiveDate::from_ymd_opt(2000, 1, 1),
                    ..Default::default()
                },
            )?;
        }
        Ok(())
    })
    .unwrap();
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1040.)));
    visual.run_until_parked();
    visual.update(|window, cx| people.update(cx, |view, cx| view.focus_search(window, cx)));
    visual.simulate_keystrokes("c l o u d");
    visual.update(|window, cx| people.read(cx).focus_handle.clone().focus(window, cx));
    draw(&mut visual);
    visual.simulate_keystrokes("home space");
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(tree.all("people-list").is_empty());
        for (id, text) in [
            ("person-company", "Company: Cloud Museum"),
            ("person-role", "Role: Curator"),
        ] {
            assert_eq!(tree.read(tree.find(id)).1, text);
        }
        assert!(
            tree.read(tree.find("person-action-0"))
                .1
                .starts_with("Check gallery ")
        );
        assert_eq!(
            tree.read(tree.find("person-action-meta-0")),
            ("Label", "Due Saturday, January 1, 2000, overdue")
        );
        assert!(tree.all("person-action-5").is_empty());
    });
    assert!(kit::tab_to(&mut visual, "Show all assigned actions"));
    click(&mut visual, "person-more-actions", Role::Button);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        tree.find("person-action-5");
    });
    assert!(kit::tab_to(&mut visual, "Back to People"));
    click(&mut visual, "person-back", Role::Button);
    visual.update(|window, cx| window.simulate_next_frame(cx));
    draw(&mut visual);
    visual.update(|window, cx| {
        let view = people.read(cx);
        assert!(view.list_is_visible());
        assert_eq!(view.selected.as_ref(), Some(&person.id));
        assert_eq!(view.search.read(cx).value().as_ref(), "cloud");
        assert!(view.focus_handle.is_focused(window));
    });
}

#[gpui::test]
fn leaving_people_discards_an_unnamed_contact_but_preserves_a_named_draft(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let previous = Person::new(PersonId::random(), "First Fiction");
    save_people(&lib, &[&previous]);
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    for name in ["   ", "Jo Fiction"] {
        state.update(&mut visual, |state, cx| state.navigate(Route::people(), cx));
        visual.update(|window, cx| {
            people.update(cx, |view, cx| {
                view.embedded = true;
                view.highlight(previous.id.clone(), cx);
                view.start_add(window, cx);
                assert!(view.selected_person().is_none());
                let editor = view.editor.as_ref().unwrap();
                editor
                    .name
                    .update(cx, |field, cx| field.set_value(name, window, cx));
                editor
                    .company
                    .update(cx, |field, cx| field.set_value("Cloud Museum", window, cx));
            })
        });
        state.update(&mut visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        people.read_with(&visual, |view, cx| {
            assert_eq!(view.adding_person(), !name.trim().is_empty());
            if let Some(editor) = &view.editor {
                assert_eq!(editor.form(cx).company, "Cloud Museum");
            }
        });
    }
}

#[gpui::test]
fn empty_and_loading_people_and_detail_show_the_correct_header(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let state = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.update(|window, cx| {
        people.update(cx, |view, _| view.list_loading = true);
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("people-list-loading")),
            ("Status", "Loading people…")
        );
        assert!(tree.all("people-empty-title").is_empty());
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("people-empty-title")).1,
            "No people yet"
        );
    });

    let mut a = Person::new(PersonId::random(), "Amira Fiction");
    a.emails.push("amira@example.invalid".into());
    let b = Person::new(PersonId::random(), "Bela Fiction");
    save_people(&lib, &[&a, &b]);
    people.update(&mut visual, |view, cx| view.reload(cx));
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        tree.find("people-list");
        assert!(tree.all("person-detail").is_empty());
        people.update(cx, |view, cx| {
            view.message = Some(PeopleMessage::Added("Synthetic contact ".repeat(8)));
            cx.notify();
        });
    });
    draw(&mut visual);
    let list_width = visual.debug_bounds("people-list-pane").unwrap().size.width;
    assert!(
        visual.debug_bounds("people-message").unwrap().size.width > list_width * 0.5,
        "list status"
    );
    visual.update(|window, cx| {
        people.update(cx, |view, cx| view.select(a.id.clone(), cx));
        let tree = draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("person-name")).1, "Amira Fiction");
        assert_eq!(
            tree.read(tree.find("person-summary")).1,
            "amira@example.invalid · 0 s of speech"
        );
        assert_eq!(
            tree.read(tree.find("person-detail-loading")),
            ("Status", "Loading voice samples and meetings…")
        );
        assert_eq!(tree.read(tree.find("person-edit")).0, "Button");
        people.update(cx, |view, cx| view.select(b.id.clone(), cx));
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("person-name")).1, "Bela Fiction");
        assert!(tree.all("person-detail-loading").is_empty());
        assert_eq!(tree.read(tree.find("person-samples-none")).1, "No voice samples yet. BroScribe learns Bela Fiction’s voice when you name them in a meeting.");
        assert!(tree.find("person-forget-section") != tree.find("person-detail"));
        let detail = tree.nodes[tree.find("person-detail")].children.clone();
        let meetings = tree.find("person-meetings-heading");
        let forget = tree.find("person-forget-heading");
        let position = |target| detail.iter()
            .position(|id| *id == target || tree.subtree(*id).contains(&target)).unwrap();
        let voice = tree.find("person-samples-heading");
        let checks = tree.find("person-identification-heading");
        let directory = tree.find("person-directory-section");
        assert!(position(voice) < position(meetings));
        assert!(position(meetings) < position(checks));
        assert!(position(checks) < position(directory));
        assert!(position(directory) < position(forget));
    });

    // A failed refresh keeps the last snapshot usable, with a visible retry.
    let prints = lib
        .person_dir(&b.id)
        .join(broscribe_core::paths::VOICEPRINTS_JSON);
    std::fs::write(&prints, "{corrupt").unwrap();
    people.update(&mut visual, |view, cx| view.load_detail(cx));
    visual.run_until_parked();
    let tree = visual.update(draw_and_read);
    tree.find("person-contact-heading");
    tree.find("person-detail-state-retry");
    std::fs::remove_file(prints).unwrap();
    people.update(&mut visual, |view, cx| view.load_detail(cx));
    visual.run_until_parked();
    assert!(
        visual
            .update(draw_and_read)
            .all("person-detail-state")
            .is_empty()
    );
}

#[gpui::test]
fn people_editor_return_escape_and_draft_discard_are_fenced(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let a = Person::new(PersonId::random(), "Amira Fiction");
    let b = Person::new(PersonId::random(), "Bela Fiction");
    save_people(&lib, &[&a, &b]);
    let state = state_with_fake_cli(
        dir.path(),
        lib,
        |req, _| {
            if req.joined().contains("people edit") {
                Ok(serde_json::json!({"undo_id": "pu-u47"}))
            } else {
                Ok(serde_json::json!({}))
            }
        },
        cx,
    );
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1040.)));
    select(&people, &a, &mut visual);
    click(&mut visual, "person-edit", Role::Button);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-editor")),
            ("Form", "Edit person")
        );
        assert_eq!(
            tree.read(tree.find("person-emails-help")),
            ("Label", "Separate with commas")
        );
        assert!(
            kit::painted_primary_actions(window, cx)
                .iter()
                .any(|id| id == "person-save")
        );
        people.update(cx, |view, cx| {
            view.editor
                .as_ref()
                .unwrap()
                .name
                .update(cx, |input, cx| input.set_value("", window, cx));
        });
    });
    visual.simulate_keystrokes("enter");
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-name-error")),
            ("Alert", "The name can't be empty.")
        );
        people.update(cx, |view, cx| {
            view.editor
                .as_ref()
                .unwrap()
                .name
                .update(cx, |input, cx| input.set_value("Amira Draft", window, cx));
            view.request_selection(b.id.clone(), false, window, cx);
            assert_eq!(view.selected.as_ref(), Some(&a.id));
            assert!(view.discard_focus.is_focused(window));
        });
    });
    draw(&mut visual);
    visual.simulate_keystrokes("enter");
    people.read_with(&visual, |view, _| assert!(view.pending_selection.is_none()));
    visual.update(|window, cx| {
        people.update(cx, |view, cx| {
            assert!(
                view.editor
                    .as_ref()
                    .unwrap()
                    .name
                    .focus_handle(cx)
                    .is_focused(window)
            );
            assert_eq!(
                view.editor.as_ref().unwrap().name.read(cx).value().as_ref(),
                "Amira Draft"
            );
            view.request_selection(b.id.clone(), false, window, cx);
        })
    });
    click(&mut visual, "person-discard-changes", Role::Button);
    people.read_with(&visual, |view, _| {
        assert_eq!(view.selected.as_ref(), Some(&b.id));
        assert!(view.editor.is_none());
    });

    click(&mut visual, "person-edit", Role::Button);
    visual.simulate_keystrokes("escape");
    people.read_with(&visual, |view, _| assert!(view.editor.is_none()));
    click(&mut visual, "person-edit", Role::Button);
    visual.update(|window, cx| {
        people.update(cx, |view, cx| {
            view.editor
                .as_ref()
                .unwrap()
                .name
                .update(cx, |input, cx| input.set_value("Bela Revised", window, cx));
        })
    });
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    people.read_with(&visual, |view, _| {
        assert!(view.editor.is_none());
        assert!(view.undo.is_some());
    });
    for locale in i18n::Locale::ALL {
        visual.update(|window, cx| {
            i18n::apply_locale(locale, cx);
            let tree = draw_and_read(window, cx);
            let saved = i18n::fmt(Key::PeopleEditSaved, &[("name", "Bela Revised")], cx);
            assert!(
                tree.read(tree.find("people-message")).1 == saved,
                "{}",
                locale.tag()
            );
        });
    }
    visual.update(|window, cx| people.read(cx).detail_focus.clone().focus(window, cx));
    draw(&mut visual);
    visual.simulate_keystrokes("secondary-z");
    visual.run_until_parked();
    visual.update(|window, cx| {
        i18n::apply_locale(i18n::Locale::EnUs, cx);
        let tree = draw_and_read(window, cx);
        assert!(
            tree.read(tree.find("people-message")).1 == "Undone: the previous details are back."
        );
    });
}

#[gpui::test]
fn a_contact_undo_stays_until_it_worked_or_never_can(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let a = Person::new(PersonId::random(), "Amira Fiction");
    save_people(&lib, &[&a]);
    let answers = Arc::new(std::sync::Mutex::new(vec![
        Err("undo_unavailable"),
        Ok(()),
        Err("busy"),
    ]));
    let next = answers.clone();
    let state = state_with_fake_cli(
        dir.path(),
        lib,
        move |req, _| {
            if req.joined().contains("people undo-edit")
                && let Err(code) = next.lock().unwrap().pop().unwrap()
            {
                return Err(CliError::new(code, "synthetic"));
            }
            Ok(serde_json::json!({}))
        },
        cx,
    );
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1040.)));
    select(&people, &a, &mut visual);
    let offer = |visual: &mut VisualTestContext| {
        people.update(visual, |view, cx| {
            view.undo = Some(PeopleView::offer_undo(a.id.clone(), "pu-u47".into(), cx));
            view.message = Some(PeopleMessage::Saved(PersonLabel::Name(a.name.clone())));
            cx.notify();
        })
    };
    let offered =
        |visual: &VisualTestContext| people.read_with(visual, |view, _| view.undo.is_some());
    offer(&mut visual);
    click(&mut visual, "person-undo-edit", Role::Button);
    assert!(offered(&visual), "busy");
    click(&mut visual, "person-undo-edit", Role::Button);
    assert!(!offered(&visual), "done");
    offer(&mut visual);
    click(&mut visual, "person-undo-edit", Role::Button);
    assert!(!offered(&visual), "refused for good");
    assert!(answers.lock().unwrap().is_empty());
}

#[gpui::test]
fn people_undo_expiry_clears_only_its_saved_message(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, _) = mounted(&state, cx);
    for newer_error in [false, true] {
        people.update(cx, |view, cx| {
            view.undo = Some(PeopleView::offer_undo(
                PersonId::random(),
                "pu-expiry".into(),
                cx,
            ));
            view.message_kind = if newer_error {
                StatusKind::Failed
            } else {
                StatusKind::Done
            };
            view.message = Some(if newer_error {
                Key::PeopleEditUndoExpired.into()
            } else {
                PeopleMessage::Saved(PersonLabel::Name("Amira Fiction".into()))
            });
        });
        cx.run_until_parked();
        cx.executor().advance_clock(UNDO_WINDOW);
        cx.run_until_parked();
        people.read_with(cx, |view, _| {
            assert!(view.undo.is_none());
            if newer_error {
                assert!(matches!(
                    view.message,
                    Some(PeopleMessage::Label(Key::PeopleEditUndoExpired))
                ));
            } else {
                assert!(view.message.is_none());
            }
        });
    }
}

#[test]
fn person_conflict_copy_names_the_fields_and_keeps_the_draft() {
    assert_eq!(
        external_change_notice(&[PersonField::Emails], crate::i18n::Locale::EnUs).as_deref(),
        Some(
            "Emails changed elsewhere while you were editing. Your changes to other fields will still save."
        )
    );
    assert_eq!(
        conflict_message(&[PersonField::Emails], crate::i18n::Locale::EnUs),
        "Not saved: emails also changed elsewhere. Your text is still here. Cancel to see the current emails, then edit again."
    );
}

fn meeting_for(lib: &Library, person: &Person, n: u32) -> Meeting {
    use broscribe_core::schema::Participant;
    let date = DateTime::parse_from_rfc3339("2026-11-20T08:00:00Z").unwrap()
        + chrono::Duration::hours(i64::from(n));
    let mut meeting = Meeting::new(MeetingId::random(), Source::Import, date);
    meeting.title = Some(format!("Synthetic working session {n}"));
    meeting.duration_s = 420.;
    meeting.participants.push(Participant {
        name: Some(person.name.clone()),
        person_id: Some(person.id.clone()),
        ..Participant::default()
    });
    lib.write(|tx| {
        tx.create_meeting_dir(&meeting)?;
        tx.save_meeting(&meeting)?;
        Index::open(tx.root())?.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    meeting
}

#[gpui::test]
fn person_meetings_open_with_keyboard_and_full_library_filter(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Amira Fiction");
    save_people(&lib, &[&person]);
    let meetings: Vec<_> = (0..12).map(|i| meeting_for(&lib, &person, i)).collect();
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let people_route = Route::People {
        person: Some(person.id.clone()),
    };
    state.update(cx, |state, cx| state.navigate(people_route.clone(), cx));
    let mut window = None;
    cx.update(|cx| crate::ui::show_main_window(&mut window, &state, &setup_deps(), cx));
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.unwrap().into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(1360.)));
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        let item = tree.find("person-meeting-0");
        let action = tree.find("person-meeting-open-0");
        assert_eq!(tree.read(item), ("ListItem", ""));
        assert_eq!(tree.nodes[item].children, [action]);
        assert_eq!(tree.nodes[action].role, "Button");
        assert_eq!(
            tree.nodes[action].name,
            format!(
                "Open Synthetic working session 11, {}, {}",
                crate::ui::format::spoken_date_time_in(
                    crate::i18n::Locale::EnUs,
                    &meetings[11].started_at
                ),
                spoken_length(meetings[11].duration_s),
            )
        );
        assert!(tree.nodes[action].description.is_empty());
        assert!(
            tree.nodes[action]
                .actions
                .iter()
                .any(|action| action == "Click")
        );
        assert!(tree.all("person-meeting-10").is_empty());
        // All twelve are participant links, without any assigned speaker.
        assert!(
            tree.read(tree.find("person-summary"))
                .1
                .contains("12 meetings")
        );
        assert_eq!(
            tree.read(tree.find("person-meetings-all")),
            ("Link", "Show all 12 meetings")
        );
    });
    let press = |visual: &mut VisualTestContext, key| {
        let keystroke = visual
            .update(|_, cx| gpui::Keystroke::parse_with_os(key, cx.platform_info().os).unwrap());
        visual.simulate_event(gpui::KeyDownEvent {
            keystroke: keystroke.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke });
        visual.run_until_parked();
    };
    let back = if broscribe_platform_native::NativePlatform::host_platform()
        == broscribe_platform::HostPlatform::MacOs
    {
        "secondary-["
    } else {
        "alt-left"
    };
    for key in ["enter", "space"] {
        let mut reached = false;
        for _ in 0..40 {
            reached = visual.update(|window, cx| {
                draw_and_read(window, cx);
                let raw: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                raw["gpui_focus"]
                    .as_str()
                    .and_then(|id| raw["nodes"][id]["element_id"].as_str())
                    .is_some_and(|id| id.contains("person-meeting-open"))
            });
            if reached {
                break;
            }
            visual.update(|window, cx| window.focus_next(cx));
        }
        assert!(reached, "Tab did not reach a meeting button");
        for modified in ["ctrl-enter", "shift-space"] {
            press(&mut visual, modified);
            state.read_with(&visual, |state, _| assert_eq!(state.route(), &people_route));
        }
        press(&mut visual, key);
        state.read_with(&visual, |state, _| {
            assert_eq!(state.route(), &Route::meeting(meetings[11].id.clone()))
        });
        visual.simulate_keystrokes(back);
        visual.run_until_parked();
    }
    click(&mut visual, "person-meetings-all", Role::Link);
    state.read_with(&visual, |state, _| {
        assert_eq!(
            state.route(),
            &Route::LibraryPerson {
                person: person.id.clone()
            }
        );
        assert_eq!(
            state.search().query().person.as_deref(),
            Some(person.id.as_str())
        );
        assert_eq!(state.search().results().len(), 12);
    });
}

#[gpui::test]
fn r12_person_trailing_links_reveal_their_own_bounds(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Amira Fiction");
    save_people(&lib, &[&person]);
    for i in 0..12 {
        meeting_for(&lib, &person, i);
    }
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(720.)));
    select(&people, &person, &mut visual);
    crate::ui::kit::use_text_size(&mut visual, ReadingSize::Standard);
    crate::ui::kit::assert_tab_region(
        &mut visual,
        "Person detail at Standard",
        "person-detail",
        &["Show all 12 meetings"],
    );

    people.update(&mut visual, |people, cx| {
        people.detail.as_mut().unwrap().samples = (0..6)
            .map(|ix| VoiceSample {
                id: format!("synthetic-{ix}"),
                kind: VoiceprintKind::Confirmation,
                strength: Strength::Weak,
                device: None,
                meeting_id: None,
                meeting_title: None,
                meeting_date: None,
                clip: None,
                outlier: None,
                removable: true,
            })
            .collect();
        cx.notify();
    });
    visual.simulate_resize(gpui::size(gpui::px(1440.), gpui::px(900.)));
    crate::ui::kit::use_text_size(&mut visual, ReadingSize::Largest);
    crate::ui::kit::assert_tab_region(
        &mut visual,
        "Person detail at Largest",
        "person-detail",
        &["Show all 12 meetings", "Show all 6 samples"],
    );
}

#[gpui::test]
fn person_editor_reveals_its_save_and_cancel_in_a_short_window(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Synthetic person");
    save_people(&lib, &[&person]);
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let [width, height] = [960., 640.].map(gpui::Pixels::from);
    visual.simulate_resize(gpui::size(width, height));
    people.update(&mut visual, |people, cx| {
        people.embedded = true;
        cx.notify();
    });
    select(&people, &person, &mut visual);
    people.update_in(&mut visual, |view, window, cx| {
        crate::ui::apply_reading_size(ReadingSize::Largest, cx);
        window.set_rem_size(gpui::Pixels::from(32.));
        assert!(view.detail_is_visible());
        view.start_edit(window, cx);
    });
    visual.run_until_parked();
    draw(&mut visual);
    crate::ui::kit::assert_tab_region(
        &mut visual,
        "Person editor at Largest",
        "person-detail",
        &[
            "Name",
            "Other names",
            "Emails",
            "Company",
            "Role",
            "Notes",
            "Cancel",
            "Save",
        ],
    );
}

#[gpui::test]
fn people_and_person_tab_reveal_their_controls(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Amira Fiction");
    save_people(&lib, &[&person]);
    for i in 0..12 {
        meeting_for(&lib, &person, i);
    }
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    let [width, height] = [1440., 900.].map(gpui::Pixels::from);
    visual.simulate_resize(gpui::size(width, height));
    people.update(&mut visual, |people, cx| {
        people.embedded = true;
        cx.notify();
    });
    visual.run_until_parked();
    draw(&mut visual);
    // The People list has one Tab stop. Its rows use arrow navigation.
    visual.update(|window, cx| window.focus_next(cx));
    let list_focus = people.read_with(&visual, |view, _| view.focus_handle.clone());
    list_focus_in_tab_cycle(&mut visual, &list_focus);
    visual.update(|window, cx| {
        people.update(cx, |v, cx| {
            v.request_selection(person.id.clone(), true, window, cx)
        })
    });
    visual.run_until_parked();
    draw(&mut visual);
    crate::ui::kit::assert_tab_region(
        &mut visual,
        "Person detail",
        "person-detail",
        &["Show all 12 meetings"],
    );
    people.update_in(&mut visual, |view, window, cx| {
        crate::ui::apply_reading_size(ReadingSize::Largest, cx);
        window.set_rem_size(gpui::Pixels::from(32.));
        assert!(view.detail_is_visible());
    });
    visual.run_until_parked();
    draw(&mut visual);
    crate::ui::kit::assert_tab_region(&mut visual, "Person page", "person-detail", &[]);
}

fn list_focus_in_tab_cycle(visual: &mut VisualTestContext, focus: &gpui::FocusHandle) {
    for reverse in [false, true] {
        assert!(
            (0..32).any(|_| visual.update(|window, cx| {
                if reverse {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                focus.is_focused(window)
            })),
            "People list is a Tab stop, reverse={reverse}"
        );
    }
}

#[gpui::test]
fn forgetting_keeps_voice_focus_and_selects_the_next_or_previous_person(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut me = Person::new(PersonId::random(), "Zara Fiction");
    me.is_self = true;
    let a = Person::new(PersonId::random(), "Amira Fiction");
    let b = Person::new(PersonId::random(), "Bela Fiction");
    save_people(&lib, &[&me, &a, &b]);
    let state = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1040.)));
    state.update(&mut visual, |state, cx| {
        state.navigate(
            Route::People {
                person: Some(me.id.clone()),
            },
            cx,
        );
    });
    select(&people, &me, &mut visual);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-record-voice")).1,
            "Record your voice…"
        );
    });
    assert!(kit::tab_to(&mut visual, "Forget voice"));
    click(&mut visual, "person-forget-voice", Role::Button);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        let dialog = tree
            .nodes
            .iter()
            .find(|node| node.role == "AlertDialog")
            .unwrap();
        assert_eq!(dialog.name, "Forget your voice?");
        assert!(
            dialog
                .description
                .contains("Me on your lines: the microphone track still marks them")
        );
    });
    click(&mut visual, "forget-confirm-yes", Role::Button);
    visual.update(|window, cx| {
        assert!(people.read(cx).forget_voice_focus.is_focused(window));
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-record-after-forget")).1,
            "Record your voice…"
        );
        assert!(tree.all("person-undo-edit").is_empty());
    });
    assert!(kit::tab_to(&mut visual, "Forget person"));
    click(&mut visual, "person-forget", Role::Button);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        let dialog = tree
            .nodes
            .iter()
            .find(|node| node.role == "AlertDialog")
            .unwrap();
        assert_eq!(dialog.name, "Forget yourself?");
        assert!(
            dialog
                .description
                .contains("The meetings, their transcripts and recordings")
        );
    });
    click(&mut visual, "forget-confirm-yes", Role::Button);
    visual.update(|window, cx| {
        let view = people.read(cx);
        assert_eq!(view.selected.as_ref(), Some(&a.id));
        assert!(view.focus_handle.is_focused(window));
        assert!(view.record_after_forget);
        assert_eq!(state.read(cx).route(), &Route::people());
    });
    assert!(lib.load_person(&me.id).is_err());
    people.update(&mut visual, |view, cx| view.highlight(b.id.clone(), cx));
    draw(&mut visual);
    visual.update(|window, cx| people.read(cx).focus_handle.clone().focus(window, cx));
    draw(&mut visual);
    visual.simulate_keystrokes(
        if broscribe_platform_native::NativePlatform::host_platform()
            == broscribe_platform::HostPlatform::MacOs
        {
            "secondary-backspace"
        } else {
            "delete"
        },
    );
    draw(&mut visual);
    assert!(
        lib.load_person(&b.id).is_ok(),
        "The shortcut only opens the alert"
    );
    // A background refresh must keep a list-only confirmation usable.
    visual.run_until_parked();
    draw(&mut visual);
    people.update(&mut visual, |view, cx| view.reload(cx));
    visual.run_until_parked();
    draw(&mut visual);
    click(&mut visual, "forget-confirm-yes", Role::Button);
    visual.update(|window, cx| {
        let view = people.read(cx);
        assert_eq!(view.selected.as_ref(), Some(&a.id));
        assert!(view.focus_handle.is_focused(window));
    });
}

#[gpui::test]
fn durable_forget_recheck_shows_links_and_dismisses(cx: &mut TestAppContext) {
    use broscribe_core::learning::{AffectedMeeting, LearningReport, ReidentifyInput};
    use broscribe_core::queue::{JOB_JSON, JobState, Queue};
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Amira Fiction");
    save_people(&lib, &[&person]);
    let meeting = meeting_for(&lib, &person, 1);
    let state = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let (lib, data_dir, model) = state.read_with(cx, |state, _| {
        (
            state.library().clone(),
            state.paths().data_dir.clone(),
            state.config().profile.speaker_embedding.clone(),
        )
    });
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1050.)));
    for kind in [ForgetKind::Voice, ForgetKind::Person] {
        let model = if kind == ForgetKind::Voice {
            "synthetic-previous-model"
        } else {
            model.as_str()
        };
        select(&people, &person, &mut visual);
        lib.write(|tx| broscribe_core::learning::request(tx, model, None))
            .unwrap();
        // The user requested the deletion in French but switched to English
        // before it finished. Copy details must keep one language throughout.
        let request_locale = i18n::Locale::FrFr;
        let forgotten = forget_in(&lib, &data_dir, &person.id, kind, request_locale).unwrap();
        let request = forgotten
            .outcome
            .learning
            .iter()
            .find(|r| r.job_id == broscribe_core::learning::profile_job_id(&lib, model))
            .unwrap()
            .clone();
        people.update(&mut visual, |view, cx| {
            view.finish_forget(&person.id, person_label(&person), kind, Ok(forgotten), cx);
            let message = view.message.as_ref().unwrap();
            assert!(message.text(cx).starts_with("Forgot "));
            let details = message.copy_details().unwrap();
            assert!(details.starts_with("BroScribe a oublié "));
            assert!(details.contains(i18n::t_in(request_locale, Key::PeopleStateRetained)));
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("people-recheck")),
                ("Group", "Speaker recheck")
            );
            assert_eq!(tree.read(tree.find("people-recheck-line-0")).0, "Label");
        });

        let queue = Queue::open(lib.root()).unwrap();
        let mut job = queue.get(&request.job_id).unwrap();
        let mut input = ReidentifyInput::of(&job).unwrap();
        input.processed = request.generation;
        input.report = Some(LearningReport {
            generation: input.processed,
            newly_named: 1,
            meetings: vec![AffectedMeeting {
                meeting_id: meeting.id.clone(),
                source: false,
                newly_named: 1,
                replaced: 0,
                demoted: 0,
                suggested: 0,
                cleared: 0,
                changes: Vec::new(),
            }],
            ..Default::default()
        });
        job.state = JobState::Done;
        job.input = input.to_value().unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &queue.job_dir(&request.job_id).join(JOB_JSON),
            &job,
        )
        .unwrap();
        state.update(&mut visual, |state, cx| state.refresh_recheck(cx));
        visual.run_until_parked();
        click(&mut visual, "people-recheck-open-0", Role::Link);
        state.read_with(&visual, |state, _| {
            assert_eq!(state.route(), &Route::meeting(meeting.id.clone()))
        });
        click(&mut visual, "people-recheck-hide", Role::Button);
        visual.update(|window, cx| {
            assert!(draw_and_read(window, cx).all("people-recheck").is_empty())
        });
        state.update(&mut visual, |state, cx| state.navigate(Route::people(), cx));
    }
}

#[gpui::test]
fn switching_speaker_model_hides_active_forget_recheck_and_keeps_older_model_forget(
    cx: &mut TestAppContext,
) {
    use broscribe_core::learning::{AffectedMeeting, LearningReport, ReidentifyInput};
    use broscribe_core::queue::{JOB_JSON, JobState, Queue};
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Amira Fiction");
    save_people(&lib, &[&person]);
    let meeting = meeting_for(&lib, &person, 1);
    let state = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let (lib, data_dir, model_a) = state.read_with(cx, |state, _| {
        (
            state.library().clone(),
            state.paths().data_dir.clone(),
            state.config().profile.speaker_embedding.clone(),
        )
    });
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1050.)));

    let finish_job = |request: &broscribe_core::learning::LearningRequest| {
        let queue = Queue::open(lib.root()).unwrap();
        let mut job = queue.get(&request.job_id).unwrap();
        let mut input = ReidentifyInput::of(&job).unwrap();
        input.processed = request.generation;
        input.report = Some(LearningReport {
            generation: input.processed,
            newly_named: 1,
            meetings: vec![AffectedMeeting {
                meeting_id: meeting.id.clone(),
                source: false,
                newly_named: 1,
                replaced: 0,
                demoted: 0,
                suggested: 0,
                cleared: 0,
                changes: Vec::new(),
            }],
            ..Default::default()
        });
        job.state = JobState::Done;
        job.input = input.to_value().unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &queue.job_dir(&request.job_id).join(JOB_JSON),
            &job,
        )
        .unwrap();
    };
    let switch_model = |next_model: &str, visual: &mut VisualTestContext| {
        state.update(visual, |state, cx| {
            let mut config = state.config().clone();
            config.profile.speaker_embedding = next_model.into();
            state.set_config(config, cx);
        });
    };

    // (a) Active-model A forget completes, then switching A -> B (no B job)
    //     hides the panel immediately and after pending reads settle; switching
    //     back to A shows A's completed result again.
    select(&people, &person, &mut visual);
    lib.write(|tx| broscribe_core::learning::request(tx, &model_a, None))
        .unwrap();
    let forgotten = forget_in(
        &lib,
        &data_dir,
        &person.id,
        ForgetKind::Voice,
        i18n::Locale::EnUs,
    )
    .unwrap();
    let req_a = forgotten
        .outcome
        .learning
        .iter()
        .find(|r| r.job_id == broscribe_core::learning::profile_job_id(&lib, &model_a))
        .unwrap()
        .clone();
    people.update(&mut visual, |view, cx| {
        view.finish_forget(
            &person.id,
            person_label(&person),
            ForgetKind::Voice,
            Ok(forgotten),
            cx,
        );
    });
    finish_job(&req_a);
    state.update(&mut visual, |state, cx| state.refresh_recheck(cx));
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(tree.all("people-recheck").len(), 1);
        assert_eq!(tree.all("people-recheck-open-0").len(), 1);
    });

    switch_model("synthetic-model-b", &mut visual);
    visual.update(|window, cx| {
        assert!(
            draw_and_read(window, cx).all("people-recheck").is_empty(),
            "active-model forget panel must hide immediately on model switch"
        );
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert!(
            draw_and_read(window, cx).all("people-recheck").is_empty(),
            "active-model forget panel must not fall back to checking after reads settle"
        );
    });

    switch_model(&model_a, &mut visual);
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(tree.all("people-recheck").len(), 1);
        assert_eq!(tree.all("people-recheck-open-0").len(), 1);
    });

    // (b) Explicit older-model X forget while B is active survives B -> C.
    std::fs::remove_dir_all(Queue::open(lib.root()).unwrap().job_dir(&req_a.job_id)).unwrap();
    switch_model("synthetic-model-b", &mut visual);
    visual.run_until_parked();
    select(&people, &person, &mut visual);
    lib.write(|tx| broscribe_core::learning::request(tx, "synthetic-previous-model", None))
        .unwrap();
    let forgotten_x = forget_in(
        &lib,
        &data_dir,
        &person.id,
        ForgetKind::Voice,
        i18n::Locale::EnUs,
    )
    .unwrap();
    let req_x = forgotten_x
        .outcome
        .learning
        .iter()
        .find(|r| {
            r.job_id == broscribe_core::learning::profile_job_id(&lib, "synthetic-previous-model")
        })
        .unwrap()
        .clone();
    assert_eq!(forgotten_x.outcome.learning.len(), 1);
    people.update(&mut visual, |view, cx| {
        view.finish_forget(
            &person.id,
            person_label(&person),
            ForgetKind::Voice,
            Ok(forgotten_x),
            cx,
        );
    });
    finish_job(&req_x);
    state.update(&mut visual, |state, cx| state.refresh_recheck(cx));
    visual.run_until_parked();
    switch_model("synthetic-model-c", &mut visual);
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.all("people-recheck").len(),
            1,
            "explicit older-model forget must stay visible across B -> C"
        );
        assert_eq!(tree.all("people-recheck-open-0").len(), 1);
    });
}

#[gpui::test]
fn sample_control_plays_the_pending_cache_once_and_stop_cancels(cx: &mut TestAppContext) {
    use broscribe_core::queue::{JOB_JSON, JobState, Queue};
    use broscribe_core::schema::{Handling, Recording, Voiceprints};
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Amira Fiction");
    save_people(&lib, &[&person]);
    let mut meeting = meeting_for(&lib, &person, 1);
    let audio = dir.path().join("synthetic-audio.custom");
    std::fs::write(&audio, b"synthetic").unwrap();
    let sha = "a".repeat(64);
    meeting.recording = Some(Recording {
        state: RecordingState::Available,
        handling: Handling::Reference,
        path: audio,
        original_path: None,
        sha256: sha.clone(),
        bytes: 9,
        source_sha256: None,
        sources: Vec::new(),
        retention_override: None,
        delete_after: None,
    });
    lib.write(|tx| {
        tx.save_meeting(&meeting)?;
        let mut voice = Voiceprints::empty(person.id.clone());
        voice.embeddings.push(broscribe_core::schema::Voiceprint {
            id: "synthetic-sample".into(),
            model: "synthetic-model".into(),
            dim: 1,
            vector_b64: "AACAPw==".into(),
            strength: Strength::Weak,
            source: VoiceprintSource {
                kind: VoiceprintKind::Confirmation,
                meeting_id: Some(meeting.id.clone()),
                sha256: Some(sha.clone()),
                start: 3.,
                end: 5.,
                ranges: Vec::new(),
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            created_at: meeting.started_at,
        });
        tx.save_voiceprints(&voice)
    })
    .unwrap();

    let state = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let player = FakeAudioPlayer::new(420.);
    state.update(cx, |state, _| state.set_player(Box::new(player)));
    let cache = state.read_with(cx, |state, _| {
        playback_cache_path(&state.paths().cache_dir, &sha)
    });
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1050.)));
    select(&people, &person, &mut visual);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-samples-heading")).1,
            "Voice (1)"
        );
        assert!(
            tree.read(tree.find("sample-row-0"))
                .1
                .contains("Unconfirmed")
        );
        assert!(tree.read(tree.find("sample-row-0")).1.contains("2 seconds"));
    });
    click(&mut visual, "sample-play-0", Role::Button);
    for (locale, stop) in [
        (i18n::Locale::EnUs, "Stop sample:"),
        (i18n::Locale::PtBr, "Parar amostra"),
        (i18n::Locale::FrFr, "Arrêter l’échantillon"),
    ] {
        visual.update(|window, cx| {
            i18n::apply_locale(locale, cx);
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("sample-status-0")),
                ("Status", i18n::t_in(locale, Key::PeopleStatePreparingCache))
            );
            assert!(tree.read(tree.find("sample-play-0")).1.starts_with(stop));
        });
    }
    click(&mut visual, "sample-play-0", Role::Button);
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, b"synthetic wav").unwrap();
    visual.executor().advance_clock(PLAYBACK_TICK);
    visual.run_until_parked();
    people.read_with(&visual, |view, _| assert!(view.playback.active().is_none()));
    std::fs::remove_file(&cache).unwrap();
    click(&mut visual, "sample-play-0", Role::Button);
    let queue = Queue::open(lib.root()).unwrap();
    let job = queue
        .jobs()
        .unwrap()
        .into_iter()
        .find(|job| job.kind == "playback-cache")
        .unwrap();
    let mut failed = job.clone();
    failed.state = JobState::Failed;
    failed.error = Some("decode error: /synthetic/private/voice-sample.m4a".into());
    broscribe_core::fsutil::write_json_atomic(&queue.job_dir(&job.id).join(JOB_JSON), &failed)
        .unwrap();
    visual.executor().advance_clock(PLAYBACK_TICK);
    visual.run_until_parked();
    for locale in [i18n::Locale::FrFr, i18n::Locale::EnUs, i18n::Locale::PtBr] {
        visual.update(|window, cx| {
            i18n::apply_locale(locale, cx);
            let tree = draw_and_read(window, cx);
            let expected = failure_text(
                i18n::t_in(locale, Key::PeopleStatePrepareFailed),
                i18n::t_in(locale, Key::FeedbackCauseLibrary),
                "",
            );
            assert_eq!(
                tree.read(tree.find("sample-status-0")),
                ("Alert", expected.as_str())
            );
        });
    }
    click(&mut visual, "sample-retry-0", Role::Button);
    std::fs::write(&cache, b"synthetic wav").unwrap();
    use broscribe_core::ledger::{Kind, Owner, Store};
    let cache_dir = state.read_with(&visual, |s, _| s.paths().cache_dir.clone());
    Store::cache(&cache_dir, lib.root())
        .record(&Owner::Meeting(meeting.id), &cache, Kind::PlaybackCache)
        .unwrap();
    visual.executor().advance_clock(PLAYBACK_TICK);
    visual.run_until_parked();
    people.read_with(&visual, |view, _| {
        assert!(view.playback.is_playing("sample-synthetic-sample"))
    });
}

#[gpui::test]
fn people_rows_keep_one_height_and_use_a_cached_photo_or_neutral_initials(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let a = Person::new(
        PersonId::random(),
        "Amira Fiction with a very long synthetic name",
    );
    let b = Person::new(PersonId::random(), "Bela Fiction");
    save_people(&lib, &[&a, &b]);
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(800.), gpui::px(760.)));
    let inspect = |visual: &mut VisualTestContext| {
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(tree.nodes[tree.find("people-list")].children.len(), 2);
            let view = people.read(cx);
            let first = view.list_scroll.bounds_for_item(0).unwrap().size.height;
            let second = view.list_scroll.bounds_for_item(1).unwrap().size.height;
            assert_eq!(first, second, "An elongated name must not wrap");
            let size = (window.rem_size() * 1.75).scale(window.scale_factor());
            let fill: gpui::Background = cx.theme().muted.into();
            crate::ui::kit::painted_boxes(window, fill)
                .iter()
                .filter(|(bounds, _)| bounds.size.width == size && bounds.size.height == size)
                .count()
        })
    };
    assert_eq!(inspect(&mut visual), 2);
    // One transparent synthetic PNG is enough to exercise the actual photo branch.
    let image: [u8; 67] = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 6,
        0, 0, 0, 31, 21, 196, 137, 0, 0, 0, 10, 73, 68, 65, 84, 120, 156, 99, 0, 1, 0, 0, 5, 0, 1,
        13, 10, 45, 180, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    people.update(&mut visual, |view, cx| {
        view.photos.insert(
            a.id.clone(),
            Arc::new(Image::from_bytes(ImageFormat::Png, image.to_vec())),
        );
        cx.notify();
    });
    assert_eq!(inspect(&mut visual), 1);
}

#[gpui::test]
fn record_your_voice_opens_setup_at_the_voice_step(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut person = Person::new(PersonId::random(), "Amira Fiction");
    person.is_self = true;
    save_people(&lib, &[&person]);
    let state = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    select(&people, &person, &mut visual);
    click(&mut visual, "person-record-voice", Role::Button);
    visual.update(|_, cx| {
        let assistant = crate::ui::setup_window::show(&state, &setup_deps(), cx).unwrap();
        assert_eq!(assistant.read(cx).step(), crate::views::setup::Step::Voice);
    });
}

#[gpui::test]
fn directory_link_keeps_the_saved_email_when_the_photo_fails(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Synthetic contact");
    save_people(&lib, &[&person]);
    let mut updated = person.clone();
    let email = "directory@example.invalid";
    updated.emails.push(email.into());
    let photos = std::sync::atomic::AtomicBool::new(false);
    let app = state_with_fake_cli(
        dir.path(),
        lib.clone(),
        move |req, _| {
            let command = req.joined();
            if command.contains("people edit") {
                save_people(&lib, &[&updated]);
                return Ok(serde_json::json!({"changed": true}));
            }
            if command.contains("people photo")
                && !photos.swap(true, std::sync::atomic::Ordering::Relaxed)
            {
                return Err(CliError::answered("account_not_found", "Account removed."));
            }
            Ok(serde_json::json!({}))
        },
        cx,
    );
    let (people, window) = mounted(&app, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    select(&people, &person, &mut visual);
    people.update(&mut visual, |view, cx| {
        view.directory.search = Some(DirectorySearch {
            results: vec![DirectoryMatch {
                integration: IntegrationId::Google,
                generation: 0,
                source: None,
                name: None,
                email: Some(email.into()),
            }],
            errors: vec![],
        });
        view.link_directory_match(0, cx);
    });
    visual.run_until_parked();
    people.update(&mut visual, |view, cx| {
        assert_eq!(view.detail().unwrap().person.emails, [email]);
        let message = view
            .directory
            .message
            .as_ref()
            .unwrap()
            .text_in(i18n::Locale::EnUs);
        assert!(
            message.starts_with(&format!("Added {email}. Couldn't get the photo.")),
            "{message}"
        );
        // A second photo lookup does not add the same email again.
        view.link_directory_match(0, cx);
    });
    visual.run_until_parked();
    people.read_with(&visual, |view, cx| {
        let message = view
            .directory
            .message
            .as_ref()
            .unwrap()
            .text_in(i18n::locale(cx));
        assert_eq!(message, i18n::t(Key::PeopleStateNoPhoto, cx));
    });
}

#[gpui::test]
fn directory_popover_names_the_account_and_uses_add_email(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Amira Fiction");
    save_people(&lib, &[&person]);
    let state = state_with_fake_cli(
        dir.path(),
        lib,
        |_, _| Ok(serde_json::json!({"integrations": []})),
        cx,
    );
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(900.)));
    select(&people, &person, &mut visual);
    assert!(kit::tab_to(&mut visual, "Find in directory…"));
    click(&mut visual, "person-directory", Role::Button);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-directory-none")).1,
            "Connect a Microsoft 365 or Google account to search your work directory."
        );
        assert_eq!(
            tree.read(tree.find("person-directory-integrations")),
            ("Link", "Connect an account…")
        );
        let view = people.read(cx);
        assert_eq!(view.directory_input.read(cx).value().as_ref(), person.name);
        assert!(view.directory.search.is_none());
    });
    let account: broscribe_integrations::AccountDirectorySource = serde_json::from_value(serde_json::json!({
        "account":{"integration":"microsoft-graph","account_id":"11111111111111111111111111111111"},
        "generation":4,
    })).unwrap();
    people.update(&mut visual, |view, cx| {
        view.photo_accounts.choices.push(PhotoAccountChoice {
            source: PhotoSource::Microsoft(account.account.clone()),
            name: Some("Synthetic Work Account".into()),
            number: 1,
            available: true,
        });
        view.directory.search = Some(DirectorySearch {
            results: vec![DirectoryMatch {
                integration: IntegrationId::MicrosoftGraph,
                generation: 4,
                source: Some(account),
                name: Some("Amira Directory".into()),
                email: Some("directory@example.invalid".into()),
            }],
            errors: vec![],
        });
        cx.notify();
    });
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-directory-result-0")),
            (
                "ListItem",
                "Amira Directory · directory@example.invalid · Microsoft account 1 · Synthetic Work Account",
            )
        );
        assert_eq!(
            tree.read(tree.find("person-directory-link-0")),
            ("Button", "Add email")
        );
        people
            .read(cx)
            .directory_input
            .focus_handle(cx)
            .focus(window, cx);
    });
    draw(&mut visual);
    visual.simulate_keystrokes("escape");
    draw(&mut visual);
    visual.update(|window, cx| {
        let view = people.read(cx);
        assert!(!view.directory.open);
        assert!(view.directory_focus.is_focused(window));
    });
}

#[cfg(test)]
#[gpui::test]
fn people_row_menu_uses_the_selected_person_and_opens_the_shared_alert(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let first = Person::new(PersonId::random(), "Ada Fiction");
    let second = Person::new(PersonId::random(), "Uma Fiction");
    save_people(&lib, &[&first, &second]);
    let app = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    cx.update(|cx| {
        let keys =
            crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::Windows, cx);
        cx.bind_keys(keys);
    });
    let (people, window) = mounted(&app, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.update(|window, cx| people.read(cx).focus_handle.clone().focus(window, cx));
    draw(&mut visual);
    visual.simulate_keystrokes("end menu");
    draw(&mut visual);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        for label in [
            "Edit",
            "Merge with another person…",
            "Forget voice",
            "Forget person",
        ] {
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.role == "MenuItem" && node.name == label)
            );
        }
    });
    visual.simulate_keystrokes("down down down enter");
    visual.run_until_parked();
    draw(&mut visual);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.role == "AlertDialog" && node.name.contains(&second.name)),
            "{tree:?}"
        );
        assert_eq!(people.read(cx).selected.as_ref(), Some(&second.id));
    });
    assert!(lib.load_person(&second.id).is_ok());
    assert!(lib.load_person(&first.id).is_ok());
}

#[gpui::test]
fn add_person_uses_the_shared_editor_even_with_an_empty_library(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let state = state_with_fake_cli(
        dir.path(),
        lib,
        |_, _| Err(CliError::answered("schema", "/synthetic/private/profile")),
        cx,
    );
    let (people, window) = mounted(&state, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1040.)));
    click(&mut visual, "people-add", Role::Button);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-editor")),
            ("Form", "Add person")
        );
        tree.find("person-aliases-label");
        tree.find("person-company-label");
        tree.find("person-role-label");
        tree.find("person-emails-label");
        tree.find("person-notes-label");
    });
    click(&mut visual, "person-save", Role::Button);
    visual.update(|window, cx| {
        draw_and_read(window, cx).find("person-name-error");
    });
    people.read_with(&visual, |view, cx| {
        assert_eq!(
            view.editor.as_ref().unwrap().form(cx),
            PersonForm::default()
        )
    });
    visual.simulate_keystrokes("escape");
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(tree.all("person-editor").is_empty());
        tree.find("people-add");
    });

    click(&mut visual, "people-add", Role::Button);
    visual.simulate_input("Mira Fiction");
    click(&mut visual, "person-save", Role::Button);
    visual.run_until_parked();
    for locale in i18n::Locale::ALL {
        visual.update(|window, cx| {
            i18n::apply_locale(locale, cx);
            let tree = draw_and_read(window, cx);
            let failure = failure_text(
                i18n::t(Key::PeopleEditAddFailed, cx),
                i18n::t(Key::FeedbackCauseLibrary, cx),
                "",
            );
            assert!(
                tree.read(tree.find("person-edit-error")) == ("Alert", failure.as_str()),
                "{}",
                locale.tag()
            );
            assert!(people.read(cx).editor.as_ref().unwrap().form(cx).name == "Mira Fiction");
        });
    }
}

#[gpui::test]
fn self_profile_voice_dialog_cancels_and_returns_keyboard_focus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut me = Person::new(PersonId::random(), "Erin Fiction");
    me.is_self = true;
    let other = Person::new(PersonId::random(), "Robin Fiction");
    save_people(&lib, &[&me, &other]);
    let app = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&app, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1120.), gpui::px(860.)));
    select(&people, &other, &mut visual);
    visual.update(|window, cx| {
        assert!(
            draw_and_read(window, cx)
                .all("person-use-own-voice")
                .is_empty()
        );
    });
    select(&people, &me, &mut visual);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("person-use-own-voice")),
            ("Button", "Use my voice from a meeting…")
        );
        people.read(cx).own_voice_focus.clone().focus(window, cx);
    });
    draw(&mut visual);
    let keystroke = gpui::Keystroke::parse("space").unwrap();
    visual.simulate_event(gpui::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(gpui::KeyUpEvent { keystroke });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("own-voice-title")).1,
            "Use my voice from a meeting"
        );
        assert_eq!(
            tree.read(tree.find("own-voice-no-meetings")).1,
            "No saved meetings are available."
        );
    });
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert!(draw_and_read(window, cx).all("own-voice-title").is_empty());
        assert!(people.read(cx).own_voice_focus.is_focused(window));
    });
}

/// The final processing carries a name given in a draft over to the meeting.
#[gpui::test]
fn own_voice_comes_from_a_draft_or_a_finished_meeting(cx: &mut TestAppContext) {
    use broscribe_core::schema::{Centroid, Speaker, Track, TrackRole};
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut me = Person::new(PersonId::random(), "Erin Fiction");
    me.is_self = true;
    save_people(&lib, &[&me]);
    let kinds = [
        ("Synthetic draft", ProcessingStatus::Provisional, 1),
        ("Synthetic planning", ProcessingStatus::Done, 2),
    ];
    for (title, status, voice) in kinds {
        let mut meeting = Meeting::new(
            MeetingId::random(),
            Source::Recording,
            broscribe_core::schema::now(),
        );
        meeting.title = Some(title.into());
        meeting.setup = Some("in_person".into());
        meeting.processing.status = status;
        meeting.tracks.push(Track {
            id: "mic".into(),
            role: TrackRole::Mic,
        });
        let mut speaker = Speaker::new(broscribe_core::SpeakerId::new(voice).unwrap(), "mic");
        speaker.centroid = Some(Centroid::new("synthetic-model", &[1., 0.], 2));
        meeting.speakers.push(speaker);
        ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
    }
    let app = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&app, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1120.), gpui::px(860.)));
    select(&people, &me, &mut visual);
    people.update_in(&mut visual, |view, window, cx| {
        view.open_own_voice(window, cx)
    });
    visual.run_until_parked();
    for (title, _, voice) in kinds {
        click(&mut visual, "own-voice-meeting", Role::ComboBox);
        visual.simulate_input(title);
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        let choice = tree.read(tree.find("own-voice-choose-0"));
        assert_eq!(choice, ("RadioButton", format!("Voice {voice}").as_str()));
    }
}

#[gpui::test]
fn own_voice_undo_retries_after_busy_lock_and_interrupted_replay(cx: &mut TestAppContext) {
    use crate::views::retention_fixtures::{due_recording, retention_args, retention_cli};
    use broscribe_core::lock::LibraryLock;
    use broscribe_core::queue::{CONFIRM_KIND, Queue};
    use broscribe_core::schema::{Centroid, Speaker};

    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library"))
        .unwrap()
        .with_lock_wait(Duration::ZERO);
    let mut me = Person::new(PersonId::random(), "Erin Fiction");
    me.is_self = true;
    save_people(&lib, &[&me]);
    let mut meeting = meeting_for(&lib, &me, 1);
    let id = broscribe_core::SpeakerId::new(1).unwrap();
    let model = broscribe_core::config::Config::default()
        .profile
        .speaker_embedding;
    let mut speaker = Speaker::new(id, "mixed");
    speaker.centroid = Some(Centroid::new(&model, &[1., 0.], 2));
    meeting.segments.push(broscribe_core::schema::Segment {
        id: 1,
        track: "mixed".into(),
        speaker: Some(id),
        start: 0.,
        end: 3.,
        text: "Synthetic words".into(),
        original_text: None,
        words: Vec::new(),
        speech_overlap: Vec::new(),
    });
    let revision = ops::speaker_revision(&meeting, &speaker);
    meeting.speakers.push(speaker);
    lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
    let other = MeetingId::random();
    let audio = [&meeting.id, &other].map(|id| due_recording(&lib, id));
    let app = state_with_fake_cli(dir.path(), lib, retention_cli(dir.path()), cx);
    let lib = app.read_with(cx, |state, _| state.library().clone());
    let (_, edit) = crate::views::meeting::name_own_voice(
        &lib,
        &meeting.id,
        id,
        &me.id,
        &model,
        &ops::SpeakerFence::of(&meeting),
        &revision,
    )
    .unwrap();
    let named = || {
        lib.load_meeting(&meeting.id).unwrap().speakers[0]
            .named_person()
            .cloned()
    };
    assert_eq!(named(), Some(me.id.clone()));
    let jobs = Queue::open(lib.root()).unwrap().list(CONFIRM_KIND).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].input["meeting_id"], meeting.id.as_str());

    let (people, window) = mounted(&app, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1120.), gpui::px(860.)));
    select(&people, &me, &mut visual);
    people.update(&mut visual, |view, cx| {
        view.identity_undo = Some(IdentityUndo::Ready {
            person: me.id.clone(),
            label: Key::PeopleListUndoVoice,
            undone_message: Key::PeopleSectionUndone,
            fail_prefix: Key::PeopleSectionUndoFailed,
            edit: Box::new(edit.unwrap()),
        });
        view.message = Some(PeopleMessage::Identified(id, meeting.title.clone()));
        view.message_kind = StatusKind::Done;
        cx.notify();
    });

    let lock = LibraryLock::acquire(lib.root(), Duration::ZERO).unwrap();
    click(&mut visual, "person-undo-identity-action", Role::Button);
    assert_eq!(named(), Some(me.id.clone()));
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(
            tree.read(tree.find("people-message"))
                .1
                .contains("still working")
        );
        tree.find("person-undo-identity-action");
    });
    drop(lock);

    // Put a file where the templates directory should be. The save checks
    // every output before its first write, so the undo fails with the
    // assignment unchanged on disk and stays retryable.
    let obstruction = lib
        .meeting_dir(&meeting.id)
        .unwrap()
        .join(broscribe_core::paths::MEETING_TEMPLATES_DIR);
    std::fs::write(&obstruction, b"synthetic").unwrap();
    click(&mut visual, "person-undo-identity-action", Role::Button);
    assert_eq!(named(), Some(me.id.clone()));
    assert!(retention_args(dir.path()).is_empty());
    assert!(audio.iter().all(|path| path.is_file()));
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(
            tree.read(tree.find("people-message"))
                .1
                .starts_with("Couldn't undo")
        );
        tree.find("person-undo-identity-action");
    });
    std::fs::remove_file(obstruction).unwrap();

    visual.update(|window, cx| people.read(cx).detail_focus.clone().focus(window, cx));
    draw(&mut visual);
    visual.simulate_keystrokes("secondary-z");
    visual.run_until_parked();
    assert_eq!(named(), None);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("people-message")).1,
            "Voice identification undone."
        );
        assert!(tree.all("person-undo-identity-action").is_empty());
    });
}

#[gpui::test]
fn person_more_compares_an_existing_profile_and_escape_returns_focus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let a = Person::new(PersonId::random(), "Adria Fiction");
    let b = Person::new(PersonId::random(), "Bera Fiction");
    save_people(&lib, &[&a, &b]);
    let app = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&app, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1120.), gpui::px(860.)));
    select(&people, &a, &mut visual);
    click(&mut visual, "person-more", Role::Button);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.role == "Dialog" && node.name == "Person actions")
        );
    });
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    visual.update(|window, cx| {
        assert!(people.read(cx).more_focus.is_focused(window));
        assert!(!people.read(cx).more.is_open(cx));
    });
    click(&mut visual, "person-more", Role::Button);
    click(&mut visual, "person-merge", Role::Button);
    visual.update(|window, cx| {
        let picker = people.read(cx).merge_picker.as_ref().unwrap().0.read(cx);
        assert!(picker.search_focus(cx).is_focused(window));
        assert_eq!(
            picker.candidates().map(|p| &p.id).collect::<Vec<_>>(),
            [&b.id]
        );
    });
    visual.simulate_keystrokes("b e r a enter");
    visual.run_until_parked();
    assert_eq!(
        app.read_with(&visual, |app, _| app.route().clone()),
        Route::Review
    );
}

#[gpui::test]
fn r18_own_voice_confirmation_paints_one_primary_action(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut me = Person::new(PersonId::random(), "Synthetic person");
    me.is_self = true;
    save_people(&lib, &[&me]);
    let app = state(dir.path(), lib, dir.path().join("unused"), cx);
    let (people, window) = mounted(&app, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    select(&people, &me, &mut visual);
    people.update_in(&mut visual, |view, window, cx| {
        view.open_own_voice(window, cx)
    });
    visual.run_until_parked();
    people.update(&mut visual, |view, cx| {
        view.fill_own_voice_for_test(1);
        cx.notify();
    });
    crate::ui::kit::dialog_gate::click(&mut visual, "own-voice-choose-0", Role::RadioButton);
    let primary = visual.update(crate::ui::kit::painted_primary_actions);
    assert!(primary.iter().any(|id| id == "own-voice-use"));
    assert!(!primary.iter().any(|id| id == "own-voice-cancel"));
}

/// Fable r13 #1: the "Use my voice from a meeting" dialog scrolled its voices
/// in a bare scroll box, so Tab focused Play buttons below its visible part
/// (at Largest with 3 and 5 voices; at Standard with 8). Each count at both
/// sizes, through the dialog's own scrolling body.
#[gpui::test]
fn r13_own_voice_dialog_tab_reveals_every_voice(cx: &mut TestAppContext) {
    for voices in [3_u32, 5, 8] {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let mut me = Person::new(PersonId::random(), "Erin Fiction");
        me.is_self = true;
        save_people(&lib, &[&me]);
        let app = state(dir.path(), lib, dir.path().join("unused"), cx);
        let (people, window) = mounted(&app, cx);
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        crate::ui::kit::resize(&mut visual, 1440., 900.);
        select(&people, &me, &mut visual);
        people.update_in(&mut visual, |view, window, cx| {
            view.open_own_voice(window, cx)
        });
        visual.run_until_parked();
        people.update(&mut visual, |view, cx| {
            view.fill_own_voice_for_test(voices);
            cx.notify();
        });
        visual.update(|window, cx| {
            let dialog_tree = draw_and_read(window, cx);
            assert!(
                dialog_tree
                    .nodes
                    .iter()
                    .any(|node| node.name == "Use my voice from a meeting")
            );
            let popover = gpui::component::ActiveTheme::theme(cx).popover;
            let scale = window.scale_factor();
            assert!(
                window.painted_quads().iter().any(|quad| {
                    quad.background.as_solid() == Some(popover)
                        && (quad.bounds.size.width.0 - f32::from(window.rem_size() * 32.) * scale)
                            .abs()
                            < 1.
                }),
                "the dialog paints on the popover surface"
            );
        });
        let plays = (1..=voices)
            .map(|n| format!("Play Voice {n}"))
            .collect::<Vec<_>>();
        let mut required = plays.iter().map(String::as_str).collect::<Vec<_>>();
        required.push("Cancel");
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            crate::ui::kit::use_text_size(&mut visual, size);
            crate::ui::kit::assert_tab_regions(
                &mut visual,
                &format!("Own voice, {voices} voices"),
                &["own-voice-dialog-scroll", "own-voice-dialog-body"],
                &required,
            );
        }
    }
}

/// Round 13: People's other scroll areas at both sizes in a short window:
/// the Add person pane, the person's More popover and the work directory
/// popover reveal every control; the list's rows (arrow keys) never take
/// Tab focus.
#[gpui::test]
fn r13_people_panes_and_popovers_tab_reveal_their_controls(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let people = (0..30)
        .map(|i| Person::new(PersonId::random(), format!("Synthetic Person {i:02}")))
        .collect::<Vec<_>>();
    let app = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let (view, window) = mounted(&app, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    crate::ui::kit::resize(&mut visual, 880., 480.);
    visual.run_until_parked();
    crate::ui::kit::assert_tab_region_at_both_sizes(
        &mut visual,
        "Empty People page",
        "people-empty",
        &["New person", "Import contacts…"],
    );
    save_people(&lib, &people.iter().collect::<Vec<_>>());
    view.update(&mut visual, |view, cx| view.reload(cx));
    visual.run_until_parked();
    crate::ui::kit::resize(&mut visual, 1280., 560.);
    for size in [ReadingSize::Standard, ReadingSize::Largest] {
        crate::ui::kit::use_text_size(&mut visual, size);
        // The rows move with the arrow keys from the list box.
        crate::ui::kit::assert_owned_region(
            &mut visual,
            "People rows",
            "people-rows",
            "People",
            &["end"],
            &["home"],
        );
    }
    select(&view, &people[0], &mut visual);
    view.update_in(&mut visual, |view, window, cx| {
        view.toggle_person_more(window, cx)
    });
    crate::ui::kit::assert_tab_region_at_both_sizes(
        &mut visual,
        "Person actions",
        "person-more-popover",
        &["Merge with another person…"],
    );
    view.update_in(&mut visual, |view, window, cx| {
        view.toggle_person_more(window, cx)
    });
    view.update(&mut visual, |view, cx| {
        view.directory.open = true;
        cx.notify();
    });
    crate::ui::kit::assert_tab_region_at_both_sizes(
        &mut visual,
        "Work directory",
        "person-directory-content",
        &[],
    );
    view.update(&mut visual, |view, cx| {
        view.directory.open = false;
        cx.notify();
    });
    view.update_in(&mut visual, |view, window, cx| view.start_add(window, cx));
    crate::ui::kit::assert_tab_region_at_both_sizes(
        &mut visual,
        "Add person",
        "person-detail",
        &["Name"],
    );
}

/// Round 16, self-attack (context menus on rows): a person's menu is the
/// same named menu from Shift+F10 (the Menu key) and from a right click on
/// the row, counted from 0, its line a separator, and Escape returns to
/// the list.
#[gpui::test]
fn r16_people_row_menu_is_one_named_menu_by_keyboard_and_right_click(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let first = Person::new(PersonId::random(), "Ada Fiction");
    let second = Person::new(PersonId::random(), "Uma Fiction");
    save_people(&lib, &[&first, &second]);
    let app = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    cx.update(|cx| {
        let keys =
            crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::Windows, cx);
        cx.bind_keys(keys);
    });
    let (people, window) = mounted(&app, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.update(|window, cx| people.read(cx).focus_handle.clone().focus(window, cx));
    draw(&mut visual);
    let assert_open = |visual: &mut VisualTestContext, name: &str, how: &str| {
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.assert_menu(name),
                [
                    "Edit",
                    "Merge with another person…",
                    "Forget voice",
                    "Forget person"
                ],
                "{how}"
            );
            assert_eq!(
                tree.nodes
                    .iter()
                    .filter(|node| node.role == "Splitter")
                    .count(),
                1,
                "{how}"
            );
        });
    };
    visual.simulate_keystrokes("end menu");
    draw(&mut visual);
    assert_open(&mut visual, "Actions for Uma Fiction", "the Menu key");
    visual.simulate_keystrokes("escape");
    visual.update(|window, cx| {
        assert!(people.read(cx).focus_handle.is_focused(window));
    });
    draw(&mut visual);
    let row = visual.debug_bounds("people-row-0").expect("the first row");
    visual.simulate_mouse_down(
        row.center(),
        gpui::MouseButton::Right,
        gpui::Modifiers::none(),
    );
    visual.run_until_parked();
    assert_open(&mut visual, "Actions for Ada Fiction", "a right click");
}

#[cfg(test)]
#[gpui::test]
fn r76_people_draft_blocks_main_window_close_paths(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Aster Example");
    save_people(&lib, &[&person]);
    let app = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let main = cx.update(|cx| {
        crate::ui::theme::init(cx);
        crate::menu::install_app_menu(Some(&app), |_, _| {}, cx);
        app.update(cx, |state, cx| {
            state.navigate(
                crate::state::Route::People {
                    person: Some(person.id.clone()),
                },
                cx,
            );
        });
        crate::ui::open_main_window(&app, &setup_deps(), cx).unwrap()
    });
    let mut visual = VisualTestContext::from_window(main.into(), cx);
    visual.simulate_resize(crate::ui::windows::px_size((1250., 900.)));
    visual.run_until_parked();
    draw(&mut visual);

    click(&mut visual, "person-edit", Role::Button);
    visual.simulate_input(" Draft");
    draw(&mut visual);

    let has_prompt = |visual: &mut VisualTestContext| {
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            !tree.all("person-discard").is_empty()
                && !tree.all("person-keep-editing").is_empty()
                && !tree.all("person-discard-changes").is_empty()
        })
    };
    let window_open =
        |cx: &mut TestAppContext| cx.update(|cx| main.update(cx, |_, _, _| ()).is_ok());

    // 1. Native window close button (`on_window_should_close`).
    assert!(
        !visual.simulate_close(),
        "window close button must block on an unsaved People draft"
    );
    visual.run_until_parked();
    assert!(window_open(cx));
    assert!(has_prompt(&mut visual));
    click(&mut visual, "person-keep-editing", Role::Button);
    assert!(!has_prompt(&mut visual));

    // 2. File › Close (`select_file_close` -> `close_window_checked`).
    visual.update(|window, _| window.activate_window());
    cx.update(crate::menu::select_file_close);
    visual.run_until_parked();
    assert!(window_open(cx));
    assert!(has_prompt(&mut visual));
    click(&mut visual, "person-keep-editing", Role::Button);

    // 3. Close shortcut even after navigating away to Today.
    cx.update(|cx| {
        app.update(cx, |state, cx| {
            state.navigate(crate::state::Route::Today, cx)
        });
    });
    visual.run_until_parked();
    visual.update(|window, _| window.activate_window());
    visual.simulate_keystrokes("secondary-w");
    visual.run_until_parked();
    assert!(window_open(cx));
    assert_eq!(
        cx.update(|cx| app.read(cx).route().clone()),
        crate::state::Route::People {
            person: Some(person.id.clone()),
        }
    );
    assert!(has_prompt(&mut visual));

    let discard = visual.update(|window, _| {
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.label() == Some("Discard changes"))
            .unwrap()
            .bounds()
            .center()
    });
    visual.simulate_click(discard, gpui::Modifiers::none());
    visual.run_until_parked();
    assert!(
        !window_open(cx),
        "Discard changes must close the main window"
    );
    assert_eq!(lib.load_person(&person.id).unwrap().name, "Aster Example");
}

#[cfg(test)]
#[gpui::test]
fn r76_people_quit_explains_save_and_open_dialog(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Beryl Example");
    save_people(&lib, &[&person]);
    let app = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&app, ReadingSize::Standard, cx);
    app.update(visual, |state, cx| {
        state.navigate(
            crate::state::Route::People {
                person: Some(person.id.clone()),
            },
            cx,
        );
    });
    visual.run_until_parked();
    draw(visual);
    click(visual, "person-edit", Role::Button);
    visual.simulate_input(" Draft");
    draw(visual);

    let assert_blocked = |visual: &mut VisualTestContext, words| {
        assert!(!visual.update(|_, cx| prepare_to_quit(|_| panic!("Quit resumed"), cx)));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("people-exit-blocked")),
                ("Alert", words)
            );
        });
    };
    visual.update(|window, cx| {
        window.open_dialog(cx, |dialog, _, _| dialog.title("Synthetic import dialog"));
    });
    visual.run_until_parked();
    assert_blocked(
        visual,
        "Finish or dismiss the open dialog, then try quitting again.",
    );
    visual.update(|window, cx| {
        assert!(window.has_active_dialog(cx));
        window.close_dialog(cx);
        let people = cx.global::<OpenPeople>().1.upgrade().unwrap();
        people.update(cx, |view, cx| {
            view.editor.as_mut().unwrap().saving = true;
            cx.notify();
        });
    });
    assert_blocked(
        visual,
        "Wait for the People save to finish, then try quitting again.",
    );
    visual.update(|window, cx| {
        i18n::apply_locale(i18n::Locale::FrFr, cx);
        let tree = draw_and_read(window, cx);
        assert!(
            tree.read(tree.find("people-exit-blocked")).1 == i18n::t(Key::PeopleStateWaitQuit, cx)
        );
    });
}

#[cfg(test)]
#[gpui::test]
fn r77_people_editor_keeps_its_width_while_saving_and_confirming(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let person = Person::new(PersonId::random(), "Synthetic person");
    save_people(&lib, &[&person]);
    let app = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&app, ReadingSize::Standard, cx);
    app.update(visual, |state, cx| {
        state.navigate(
            crate::state::Route::People {
                person: Some(person.id.clone()),
            },
            cx,
        );
    });
    visual.run_until_parked();
    draw(visual);
    click(visual, "person-edit", Role::Button);
    visual.simulate_input(" Draft");
    draw(visual);
    let limit = visual.update(|window, _| window.rem_size() * 45.);
    let width = visual.debug_bounds("person-editor").unwrap().size.width;
    assert!(width <= limit && width > limit * 0.8);

    let set_saving = |visual: &mut VisualTestContext, saving| {
        visual.update(|_, cx| {
            let people = cx.global::<OpenPeople>().1.upgrade().unwrap();
            people.update(cx, |view, cx| {
                view.editor.as_mut().unwrap().saving = saving;
                cx.notify();
            });
        });
        draw(visual);
    };
    set_saving(visual, true);
    assert_eq!(
        visual.debug_bounds("person-editor").unwrap().size.width,
        width
    );
    set_saving(visual, false);
    assert!(!visual.update(|_, cx| prepare_to_quit(|_| {}, cx)));
    draw(visual);
    assert_eq!(
        visual.debug_bounds("person-editor").unwrap().size.width,
        width
    );

    app.update(visual, |state, cx| {
        let (config, ()) = broscribe_core::config::Config::update(&state.paths().data_dir, |cfg| {
            cfg.appearance.reading_size = ReadingSize::Largest;
            Ok(())
        })
        .unwrap();
        state.set_config(config, cx);
    });
    crate::ui::kit::resize(visual, 600., 800.);
    draw(visual);
    let largest = visual.update(|window, _| window.rem_size() * 45.);
    assert_eq!(largest, limit * 2.);
    let pane = visual.debug_bounds("person-detail-viewport").unwrap();
    let form = visual.debug_bounds("person-editor").unwrap();
    assert!(form.left() >= pane.left() && form.right() <= pane.right());
    assert!(form.size.width < largest);
}

#[cfg(test)]
#[gpui::test]
fn r76_people_discard_question_is_not_clipped_at_largest(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let mut person = Person::new(PersonId::random(), "Cleo Ferreira");
    person.emails = vec!["cleo@example.invalid".into()];
    save_people(&lib, &[&person]);
    let app = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&app, ReadingSize::Largest, cx);
    visual.update(|_, cx| {
        app.update(cx, |state, cx| {
            state.navigate(
                crate::state::Route::People {
                    person: Some(person.id.clone()),
                },
                cx,
            );
        });
    });
    visual.simulate_resize(crate::ui::windows::px_size((1280., 800.)));
    visual.run_until_parked();
    draw(visual);

    click(visual, "person-edit", Role::Button);
    visual.simulate_input(" Draft");
    draw(visual);

    assert!(!visual.update(|_, cx| prepare_to_quit(|_| {}, cx)));
    visual.run_until_parked();
    draw(visual);
    draw(visual);

    let viewport = visual
        .debug_bounds("person-detail-viewport")
        .expect("person-detail-viewport bounds");
    let discard = visual
        .debug_bounds("person-discard")
        .expect("person-discard bounds");
    assert!(
        discard.top() >= viewport.top() && discard.bottom() <= viewport.bottom(),
        "person-discard ({discard:?}) must fit completely inside person-detail-viewport ({viewport:?}) at Largest"
    );
}

#[cfg(test)]
#[gpui::test]
fn people_flags_outlier_sample_removes_with_undo_and_reopens_kept_check(cx: &mut TestAppContext) {
    use broscribe_core::schema::{
        Centroid, ProcessingStatus, Speaker, Voiceprint, encode_vector, now,
    };

    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library")).unwrap();
    let config = broscribe_core::config::Config::default();
    let model = config.profile.speaker_embedding.clone();
    let person = Person::new(PersonId::parse("p-000010").unwrap(), "Synthetic Lee");
    save_people(&lib, &[&person]);

    let sid1 = broscribe_core::SpeakerId::new(1).unwrap();
    for (n, voice) in [
        (1, [0.0f32, 1.0]),
        (2, [0.0, 1.0]),
        (3, [0.0, 1.0]),
        (4, [1.0, 0.0]),
    ] {
        let id = MeetingId::parse(&format!("m-00020{n}")).unwrap();
        let mut m = Meeting::new(
            id.clone(),
            Source::Import,
            chrono::DateTime::parse_from_rfc3339("2026-11-01T10:00:00Z").unwrap(),
        );
        m.title = Some(format!("Synthetic check {n}"));
        m.processing.status = ProcessingStatus::Done;
        let mut sp = Speaker::new(sid1, "t0");
        sp.talk_s = 6.0;
        sp.centroid = Some(Centroid::new(&model, &voice, 2));
        m.speakers.push(sp);
        ops::with_index(&lib, |tx, index| {
            tx.create_meeting_dir(&m)?;
            tx.save_meeting(&m)?;
            ops::name_speaker(tx, index, &id, sid1, person.id.as_str(), vec![], &model)?;
            Ok(())
        })
        .unwrap();
    }
    // Add a standalone outlier enrollment sample before keeping m-000204 so
    // the kept decision's evidence revision matches the current voiceprints.
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &person.id,
            vec![Voiceprint {
                id: "vp-people-outlier".into(),
                model: model.clone(),
                dim: 2,
                vector_b64: encode_vector(&[1.0, 0.0]),
                source: VoiceprintSource {
                    kind: VoiceprintKind::Enrollment,
                    meeting_id: None,
                    sha256: Some("bb".repeat(32)),
                    start: 0.0,
                    end: 4.0,
                    ranges: Vec::new(),
                    speaker_id: None,
                    speaker_track: None,
                    speaker_namespace: String::new(),
                    line: None,
                },
                device: None,
                strength: Strength::Confirmed,
                created_at: now(),
            }],
        )
    })
    .unwrap();

    // Keep the mismatch on m-000204 so it appears in kept identifications.
    let initial_checks = ops::identity_checks(&lib, Some(&person.id), &config).unwrap();
    assert_eq!(initial_checks.alerts.len(), 1);
    lib.write(|tx| ops::keep_identification(tx, &initial_checks.alerts[0].decision, &config))
        .unwrap();

    let app = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let (people, window) = mounted(&app, cx);
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    // Each sample here says that it cannot be checked, which takes a line.
    visual.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(1800.)));
    select(&people, &person, &mut visual);

    // Outlier sample surfaces at row 0 with "Sounds different", Keep sample, Remove sample, and status banner.
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        tree.find("person-voice-outliers");
        assert!(
            tree.read(tree.find("sample-row-0"))
                .1
                .contains("Sounds different")
        );
        tree.assert_button_label("sample-keep-0", "Keep sample");
        tree.assert_button_label("sample-remove-0", "Remove sample");
        tree.find("person-kept-identifications-toggle");
    });

    // Keep the flagged sample from People › Voice, verify it moves to kept checks, and undo it.
    click(&mut visual, "sample-keep-0", Role::Button);
    visual.run_until_parked();
    let after_keep_sample = ops::identity_checks(&lib, Some(&person.id), &config).unwrap();
    assert_eq!(after_keep_sample.kept_sample_outliers.len(), 1);
    click(&mut visual, "person-undo-identity-action", Role::Button);
    visual.run_until_parked();
    let after_undo_keep_sample = ops::identity_checks(&lib, Some(&person.id), &config).unwrap();
    assert!(after_undo_keep_sample.kept_sample_outliers.is_empty());

    // Kept in another window meanwhile: the old Remove is refused.
    let outlier = after_undo_keep_sample.sample_outliers[0].decision();
    lib.write(|tx| ops::keep_sample_outlier(tx, &outlier, &config))
        .unwrap();
    click(&mut visual, "sample-remove-0", Role::Button);
    people.read_with(&visual, |view, _| {
        assert_eq!(view.message_kind, StatusKind::Failed)
    });
    lib.write(|tx| ops::reopen_sample_outlier(tx, &person.id, &outlier.sample_id, &model))
        .unwrap();
    people.update(&mut visual, |view, cx| view.reload(cx));
    visual.run_until_parked();

    // Keep it again and reopen it in the list of kept decisions, where it comes
    // after the kept identification, which stays.
    click(&mut visual, "sample-keep-0", Role::Button);
    visual.run_until_parked();
    let scroll = people.read_with(&visual, |v, _| v.detail_scroll.clone());
    for id in [
        "person-kept-identifications-toggle",
        "person-kept-reopen-1",
        "person-kept-identifications-toggle",
    ] {
        scroll.set_offset(-scroll.max_offset());
        click(&mut visual, id, Role::Button);
        visual.run_until_parked();
    }
    scroll.set_offset(Default::default());
    let after_reopen_sample = ops::identity_checks(&lib, Some(&person.id), &config).unwrap();
    assert!(after_reopen_sample.kept_sample_outliers.is_empty());
    assert_eq!(after_reopen_sample.kept.len(), 1);

    // Simulate an active profile-edit undo AND then remove a sample; keyboard Cmd-Z
    // must undo the newer sample removal (not the older profile edit).
    let sample_id_0 = people.read_with(&visual, |view, _| {
        let detail = view.detail.as_ref().unwrap();
        detail
            .samples
            .iter()
            .find(|s| s.outlier.is_some())
            .unwrap()
            .id
            .clone()
    });
    people.update(&mut visual, |view, cx| {
        view.undo = Some(PeopleView::offer_undo(
            person.id.clone(),
            "stale-profile-undo".into(),
            cx,
        ));
        cx.notify();
    });
    click(&mut visual, "sample-remove-0", Role::Button);
    visual.run_until_parked();
    assert!(
        !lib.load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == sample_id_0)
    );
    assert!(
        people.read_with(&visual, |view, _| view.undo.is_none()),
        "installing identity_undo must clear older profile-edit undo"
    );
    // Focus detail pane and dispatch keyboard Undo action.
    people.update_in(&mut visual, |view, window, cx| {
        view.detail_focus.focus(window, cx);
    });
    visual.dispatch_action(gpui::component::input::Undo);
    visual.run_until_parked();
    assert!(
        lib.load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == sample_id_0),
        "keyboard Undo must restore the removed voice sample"
    );

    // Live unconfirmed auto sample hides Remove sample in People › Voice.
    let auto_mid = MeetingId::parse("m-000209").unwrap();
    let mut auto_m = Meeting::new(
        auto_mid.clone(),
        Source::Import,
        DateTime::parse_from_rfc3339("2026-11-05T10:00:00Z").unwrap(),
    );
    auto_m.processing.status = ProcessingStatus::Done;
    let mut auto_sp = Speaker::new(sid1, "t0");
    auto_sp.talk_s = 5.0;
    auto_sp.assignment = broscribe_core::schema::Assignment::Auto;
    auto_sp.person_id = Some(person.id.clone());
    auto_sp.centroid = Some(Centroid::new(&model, &[0.0, 1.0], 1));
    auto_m.speakers.push(auto_sp);
    ops::with_index(&lib, |tx, index| {
        tx.create_meeting_dir(&auto_m)?;
        tx.save_meeting(&auto_m)?;
        index.upsert_meeting(tx, &auto_m)?;
        let weak = ops::weak_sample(&auto_m, sid1, &person.id)?.unwrap();
        tx.upsert_voiceprints(&person.id, vec![weak])?;
        Ok(())
    })
    .unwrap();
    let detail_with_auto = load_detail(&lib, &person.id, crate::i18n::Locale::EnUs).unwrap();
    let auto_sample = detail_with_auto
        .samples
        .iter()
        .find(|s| s.kind == VoiceprintKind::Auto && s.strength == Strength::Weak)
        .expect("live auto sample loaded");
    assert!(!auto_sample.removable);

    // Expand kept identifications, reopen the kept check, and undo reopening.
    let scroll = people.read_with(&visual, |v, _| v.detail_scroll.clone());
    scroll.set_offset(-scroll.max_offset());
    click(
        &mut visual,
        "person-kept-identifications-toggle",
        Role::Button,
    );
    visual.run_until_parked();
    scroll.set_offset(-scroll.max_offset());
    click(&mut visual, "person-kept-reopen-0", Role::Button);
    visual.run_until_parked();
    let after_reopen = ops::identity_checks(&lib, Some(&person.id), &config).unwrap();
    assert_eq!(after_reopen.alerts.len(), 1);
    assert!(after_reopen.kept.is_empty());
    scroll.set_offset(Default::default());

    click(&mut visual, "person-undo-identity-action", Role::Button);
    visual.run_until_parked();
    let after_undo_reopen = ops::identity_checks(&lib, Some(&person.id), &config).unwrap();
    assert!(after_undo_reopen.alerts.is_empty());
    assert_eq!(after_undo_reopen.kept.len(), 1);

    // Removing a sample installs identity_undo. While another identity write is
    // busy (`identity_action_busy == true`), both Undo button and keyboard Undo
    // must be blocked without consuming or starting replay of `identity_undo`.
    click(&mut visual, "sample-remove-0", Role::Button);
    visual.run_until_parked();
    assert!(people.read_with(&visual, |view, _| matches!(
        view.identity_undo,
        Some(IdentityUndo::Ready { .. })
    )));
    people.update(&mut visual, |view, cx| {
        view.identity_action_busy = true;
        // Also install an earlier profile-edit Undo offer: while an identity
        // action is in flight, BOTH profile-edit Undo and identity Undo (button,
        // keyboard shortcut, and menu `can_undo_for_focus`) must be blocked.
        view.undo = Some(PersonUndo {
            person: person.id.clone(),
            undo_id: "synthetic-undo-id".into(),
            running: false,
            expiry: Task::ready(()),
        });
        view.message = Some(PeopleMessage::Saved(person_label(&person)));
        cx.notify();
    });
    visual.run_until_parked();
    people.update_in(&mut visual, |view, window, cx| {
        view.detail_focus.focus(window, cx);
        assert!(
            !view.can_undo_for_focus(window, cx),
            "Edit → Undo menu state must be disabled while identity_action_busy is true"
        );
    });
    click(&mut visual, "person-undo-edit", Role::Button);
    click(&mut visual, "person-undo-identity-action", Role::Button);
    visual.dispatch_action(gpui::component::input::Undo);
    people.update(&mut visual, |view, cx| {
        view.undo_edit(cx);
        view.undo_identity_action(cx);
    });
    visual.run_until_parked();
    assert!(
        people.read_with(&visual, |view, _| {
            matches!(view.identity_undo, Some(IdentityUndo::Ready { .. }))
                && view.undo.as_ref().is_some_and(|u| !u.running)
        }),
        "both profile-edit Undo and identity Undo must stay untouched while identity_action_busy is true"
    );
    people.update_in(&mut visual, |view, window, cx| {
        view.identity_action_busy = false;
        assert!(
            view.can_undo_for_focus(window, cx),
            "Edit → Undo menu state must re-enable once identity_action_busy clears"
        );
        view.undo = None;
        cx.notify();
    });

    // A no-op reopen (check already open) must display "Check was already open."
    // while preserving the existing identity_undo receipt.
    let unrelated_meeting = MeetingId::parse("m-000299").unwrap();
    people.update_in(&mut visual, |view, window, cx| {
        view.reopen_kept_check(
            person.id.clone(),
            Some(unrelated_meeting.clone()),
            Some(sid1),
            window,
            cx,
        );
    });
    visual.run_until_parked();
    assert!(people.read_with(&visual, |view, _| {
        matches!(view.identity_undo, Some(IdentityUndo::Ready { .. }))
    }));

    visual.update(|window, cx| {
        i18n::apply_locale(i18n::Locale::PtBr, cx);
        let tree = draw_and_read(window, cx);
        assert!(
            tree.read(tree.find("people-message")).1 == i18n::t(Key::PeopleStateAlreadyOpen, cx)
        );
        i18n::apply_locale(i18n::Locale::EnUs, cx);
    });

    // Undo still restores the removed sample after the no-op reopen.
    click(&mut visual, "person-undo-identity-action", Role::Button);
    visual.run_until_parked();
    assert!(
        lib.load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == sample_id_0)
    );

    // An action completed after a voice change is the newest one: keyboard
    // Undo reopens it and never brings the removed sample back.
    let action = ops::with_index(&lib, |tx, index| {
        let fields = broscribe_core::manual_actions::Create {
            text: "Send the plan".into(),
            owner: Some(person.id.clone()),
            ..Default::default()
        };
        broscribe_core::manual_actions::create(tx, index, fields)
    })
    .unwrap();
    click(&mut visual, "sample-remove-0", Role::Button);
    visual.run_until_parked();
    people.update(&mut visual, |view, cx| view.load_detail(cx));
    visual.run_until_parked();
    click(&mut visual, "person-action-done-0", Role::CheckBox);
    visual.run_until_parked();
    let status = || {
        broscribe_core::manual_actions::get(&lib, &action.id)
            .unwrap()
            .status
    };
    assert_eq!(status(), broscribe_core::schema::ActionStatus::Done);
    people.update_in(&mut visual, |view, window, cx| {
        assert!(view.identity_undo.is_none());
        view.detail_focus.focus(window, cx);
        assert!(view.can_undo_for_focus(window, cx));
    });
    visual.dispatch_action(gpui::component::input::Undo);
    visual.run_until_parked();
    assert_eq!(status(), broscribe_core::schema::ActionStatus::Open);
    assert!(
        !lib.load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == sample_id_0)
    );

    // Unreadable unrelated profile surfaces in People Identifications.
    let corrupt_id = lib.new_person_id();
    let corrupt_person = Person::new(corrupt_id.clone(), "Synthetic Corrupt");
    lib.write(|tx| tx.save_person(&corrupt_person)).unwrap();
    std::fs::write(
        lib.person_dir(&corrupt_id)
            .join(broscribe_core::paths::VOICEPRINTS_JSON),
        "{corrupt",
    )
    .unwrap();
    people.update(&mut visual, |view, cx| view.load_detail(cx));
    visual.run_until_parked();
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    let notice = tree.find("person-identity-checks-incomplete-profiles");
    assert_eq!(tree.nodes[notice].name, "1 profile could not be checked");
}

#[gpui::test]
fn an_action_receipt_keeps_its_undo_and_ends_with_the_visit(cx: &mut TestAppContext) {
    use broscribe_core::manual_actions;
    let dir = tempfile::tempdir().unwrap();
    let lib = Library::open(dir.path().join("library"))
        .unwrap()
        .with_lock_wait(Duration::ZERO);
    let person = Person::new(PersonId::random(), "Jo Fiction");
    save_people(&lib, &[&person]);
    ops::with_index(&lib, |tx, index| {
        for n in 1..=3 {
            let fields = manual_actions::Create {
                text: format!("Check gallery {n}"),
                owner: Some(person.id.clone()),
                ..Default::default()
            };
            manual_actions::create(tx, index, fields)?;
        }
        Ok(())
    })
    .unwrap();
    let state = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    let profile = Route::People {
        person: Some(person.id.clone()),
    };
    state.update(cx, |state, cx| state.navigate(profile.clone(), cx));
    let (people, window) = mounted(&state, cx);
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1150.), gpui::px(1040.)));
    people.update(&mut visual, |view, _| view.embedded = true);
    select(&people, &person, &mut visual);
    let open = || {
        manual_actions::load(&lib)
            .unwrap()
            .iter()
            .filter(|a| a.status == broscribe_core::schema::ActionStatus::Open)
            .count()
    };
    let undo = |visual: &VisualTestContext| {
        people.read_with(visual, |view, _| {
            view.action_undo().map(|edit| edit.text.clone())
        })
    };

    // Completing ends the Undo of a contact edit, not the time of its "Saved".
    people.update(&mut visual, |view, cx| {
        view.undo = Some(PeopleView::offer_undo(
            person.id.clone(),
            "pu-older".into(),
            cx,
        ));
        view.message = Some(PeopleMessage::Saved(person_label(&person)));
    });
    click(&mut visual, "person-action-done-0", Role::CheckBox);
    visual.run_until_parked();
    let first = undo(&visual).unwrap();
    people.read_with(&visual, |view, _| {
        assert!(view.undo.is_none() && view.message.is_some())
    });
    visual.executor().advance_clock(UNDO_WINDOW);
    visual.run_until_parked();
    people.read_with(&visual, |view, _| assert!(view.message.is_none()));
    // A refused completion leaves the one before it undoable.
    let lock = broscribe_core::lock::LibraryLock::acquire(lib.root(), Duration::ZERO).unwrap();
    click(&mut visual, "person-action-done-0", Role::CheckBox);
    visual.run_until_parked();
    drop(lock);
    assert_eq!(open(), 2);
    assert_eq!(undo(&visual), Some(first));

    // The last row has no next one to take the focus: Undo takes it.
    assert!(kit::tab_to(&mut visual, "Done: "));
    assert!(kit::tab_to(&mut visual, "Done: "));
    // Controls act when the key is released.
    let keystroke = gpui::Keystroke::parse("space").unwrap();
    visual.simulate_event(gpui::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(gpui::KeyUpEvent { keystroke });
    visual.run_until_parked();
    assert_eq!(open(), 1);
    visual.update(|window, cx| {
        draw_and_read(window, cx);
        assert!(people.read(cx).action_undo_focus.is_focused(window));
    });

    // Leaving People ends the receipt.
    state.update(&mut visual, |state, cx| state.navigate(Route::Today, cx));
    visual.run_until_parked();
    assert_eq!(undo(&visual), None);
    state.update(&mut visual, |state, cx| state.navigate(profile, cx));
    visual.run_until_parked();
    visual.update(|window, cx| {
        people.update(cx, |view, cx| {
            let detail = view.detail.as_ref().unwrap();
            let edit = ActionEdit::toggle(&detail.open_actions.as_ref().unwrap()[0]);
            view.save_action(edit, false, true, window, cx);
            // Back to People keeps the person selected: the write that ends
            // afterwards must not bring its receipt back.
            assert!(view.show_single_detail(false, window, cx));
        });
    });
    visual.run_until_parked();
    assert_eq!(open(), 0);
    people.read_with(&visual, |view, _| {
        assert_eq!(view.selected_person(), Some(&person.id));
        assert!(view.action_outcome.is_none());
    });
}

/// Zoe's last sample holds a line given to Ana. One of Ana's samples comes
/// from a meeting that is gone.
fn saved_voices_fixture(dir: &Path) -> (Library, Person, Person) {
    use broscribe_core::schema::{self, Handling, ProcessingStatus, Recording, Speaker};
    let lib = Library::open(dir.join("library")).unwrap();
    let [ana, zoe] = [("p-000001", "Ana Example"), ("p-000002", "Zoe Example")]
        .map(|(id, name)| Person::new(PersonId::parse(id).unwrap(), name));
    save_people(&lib, &[&ana, &zoe]);
    let mut meeting = meeting_for(&lib, &zoe, 1);
    let audio = dir.join("call.wav");
    std::fs::write(&audio, b"synthetic").unwrap();
    meeting.recording = Some(Recording {
        state: RecordingState::Available,
        handling: Handling::Reference,
        path: audio,
        original_path: None,
        sha256: "a".repeat(64),
        bytes: 9,
        source_sha256: None,
        sources: Vec::new(),
        retention_override: None,
        delete_after: None,
    });
    meeting.processing.status = ProcessingStatus::Done;
    let speaker_id = broscribe_core::SpeakerId::new(1).unwrap();
    let mut speaker = Speaker::new(speaker_id, "t0");
    speaker.person_id = Some(zoe.id.clone());
    speaker.assignment = schema::Assignment::Confirmed;
    meeting.speakers.push(speaker);
    meeting.segments = [(0., 64.), (64., 66.)]
        .into_iter()
        .enumerate()
        .map(|(id, (start, end))| {
            serde_json::from_value(serde_json::json!({
                "id": id, "track": "t0", "speaker": "S1", "start": start, "end": end,
                "text": format!("Line {id}"),
            }))
            .unwrap()
        })
        .collect();
    let model = broscribe_core::config::Config::default()
        .profile
        .speaker_embedding;
    let print = |id: &str, meeting_id: &str, start: f64, end: f64| {
        let mut print: schema::Voiceprint = serde_json::from_value(serde_json::json!({
            "id": id, "model": model, "dim": 2, "strength": "confirmed",
            "vector_b64": schema::encode_vector(&[1.0, 0.0]),
            "source": {
                "kind": "confirmation", "meeting_id": meeting_id, "start": start, "end": end,
            },
            "created_at": meeting.started_at,
        }))
        .unwrap();
        print.source.set_speaker(&meeting, speaker_id);
        print
    };
    let here = meeting.id.as_str();
    let mut samples: Vec<_> = (0..6)
        .map(|n| {
            print(
                &format!("vp-{n}"),
                here,
                f64::from(n) * 10.,
                f64::from(n) * 10. + 9.,
            )
        })
        .collect();
    samples.push(print("vp-doubt", here, 0., 66.));
    let gone = print("vp-gone", "m-0000ff", 0., 9.);
    ops::with_index(&lib, |tx, index| {
        tx.save_meeting(&meeting)?;
        tx.upsert_voiceprints(&zoe.id, samples)?;
        tx.upsert_voiceprints(&ana.id, vec![gone])?;
        let line = [ops::segment_fingerprint(&meeting.segments[1])];
        ops::set_utterance_people(tx, index, &meeting.id, &line, Some("Ana Example"), &model)
    })
    .unwrap();
    (lib, ana, zoe)
}

/// Leaves Zoe only the sample to check.
fn keep_only_the_doubt(lib: &Library, zoe: &Person) {
    lib.write(|tx| {
        let mut prints = tx.library().load_voiceprints(&zoe.id)?;
        prints.embeddings.retain(|p| p.id == "vp-doubt");
        tx.save_voiceprints(&prints)
    })
    .unwrap();
}

fn voices_page(
    dir: &Path,
    lib: &Library,
    cx: &mut TestAppContext,
) -> (Entity<AppState>, Entity<PeopleView>, VisualTestContext) {
    let app = state(dir, lib.clone(), dir.join("unused"), cx);
    app.update(cx, |app, _| {
        app.set_player(Box::new(FakeAudioPlayer::new(420.)))
    });
    let (people, window) = mounted(&app, cx);
    cx.run_until_parked();
    let visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(1400.)));
    visual.run_until_parked();
    (app, people, visual)
}

/// Presses a button with the mouse and lets no background work run yet.
fn press(id: &str, window: &mut Window, cx: &mut App) {
    let nodes = gpui::base::test_support::snapshots(window);
    let node = nodes.into_iter().find(|node| {
        let last = node.path().last().map(ToString::to_string);
        last.as_deref() == Some(id)
    });
    let position = node.unwrap().bounds().center();
    let down = gpui::MouseDownEvent {
        position,
        click_count: 1,
        ..Default::default()
    };
    let up = gpui::MouseUpEvent {
        position,
        click_count: 1,
        ..Default::default()
    };
    window.dispatch_event(gpui::PlatformInput::MouseDown(down), cx);
    window.dispatch_event(gpui::PlatformInput::MouseUp(up), cx);
}

/// Tabs to the control whose name starts with `name` and presses Enter.
fn enter_on(visual: &mut VisualTestContext, name: &str) {
    visual.update(|window, _| window.activate_a11y_for_tests());
    let found = (0..80).any(|_| {
        visual.simulate_keystrokes("tab");
        draw(visual);
        let label = visual.update(|window, _| crate::ui::kit::focused_node(window).1);
        label.starts_with(name)
    });
    assert!(found, "Tab never reached {name}");
    visual.simulate_keystrokes("enter");
    // A button is pressed when the key goes up.
    let keystroke = gpui::Keystroke::parse("enter").unwrap();
    visual.simulate_event(gpui::KeyUpEvent { keystroke });
    visual.run_until_parked();
    draw(visual);
}

fn samples_to_check(people: &Entity<PeopleView>, cx: &VisualTestContext) -> usize {
    people.read_with(cx, |view, _| {
        let found = view.saved_voices.as_ref().unwrap().as_ref().unwrap();
        let open = found.samples.iter().filter(|s| sections::is_open(s));
        open.count()
    })
}

#[gpui::test]
fn saved_voices_are_checked_on_request_and_decided_on_the_person(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (lib, ana, zoe) = saved_voices_fixture(dir.path());
    let (app, people, mut visual) = voices_page(dir.path(), &lib, cx);
    let row = |visual: &mut VisualTestContext, ix: usize| {
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            tree.read(tree.find(&format!("person-row-{ix}")))
                .1
                .to_owned()
        })
    };
    // Nothing is checked, or said about it, until the user asks.
    visual.run_until_parked();
    assert!(row(&mut visual, 0).starts_with("Ana Example"));
    people.read_with(&visual, |view, _| assert!(view.saved_voices.is_none()));

    enter_on(&mut visual, "Check saved voices");
    people.read_with(&visual, |view, _| assert!(view.saved_voices.is_some()));
    people.update(&mut visual, |view, _| view.saved_voices = None);
    // While it runs the page says so, and the same button stops it.
    people.update(&mut visual, |view, cx| view.check_saved_voices(None, cx));
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("people-voices-checked")),
            ("Status", "Checking saved voices…")
        );
        tree.assert_button_label("people-check-voices", "Stop checking voices");
        press("people-check-voices", window, cx);
    });
    visual.run_until_parked();
    people.read_with(&visual, |view, _| assert!(view.saved_voices.is_none()));
    click(&mut visual, "people-check-voices", Role::Button);
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("people-voices-checked")),
            (
                "Status",
                "Checked 7 saved voice samples. 1 may hold someone else’s speech or a long pause. \
                 1 couldn’t be checked."
            )
        );
    });
    assert!(row(&mut visual, 0).contains("Zoe Example"));
    assert!(row(&mut visual, 0).contains("1 sample to check"));
    assert!(row(&mut visual, 1).contains("1 sample not checked"));
    // The user's own entry stays first all the same.
    let me = Person {
        is_self: true,
        ..ana.clone()
    };
    save_people(&lib, &[&me]);
    people.update(&mut visual, |view, cx| view.reload(cx));
    visual.run_until_parked();
    assert!(row(&mut visual, 0).contains("1 sample not checked"));

    // A sample that cannot be checked says so.
    select(&people, &ana, &mut visual);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        let label = tree.read(tree.find("sample-row-0")).1;
        assert!(label.contains("couldn’t be checked"), "{label}");
        assert!(tree.all("sample-keep-0").is_empty());
        // The row says it. There is nothing to act on, so nothing warns.
        assert!(tree.all("person-voices-checked").is_empty());
    });

    // The doubtful sample is past the five shown, and joins them.
    select(&people, &zoe, &mut visual);
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        assert!(tree.all("sample-row-5").is_empty());
        let label = tree.read(tree.find("sample-row-6")).1;
        let reason = "Someone else may speak from 1 minute 4 seconds to 1 minute 6 seconds.";
        assert!(label.contains(reason), "{label}");
        assert!(label.contains(", 2 seconds, "), "{label}");
        assert!(
            tree.read(tree.find("sample-play-6"))
                .1
                .starts_with("Play part: ")
        );
        assert!(
            tree.read(tree.find("sample-play-0"))
                .1
                .starts_with("Play sample: ")
        );
    });
    click(&mut visual, "sample-play-6", Role::Button);
    visual.run_until_parked();
    people.read_with(&visual, |view, _| {
        assert!(view.playback.is_playing("sample-vp-doubt"));
        assert_eq!(view.playback.end_s, 66.);
    });
    let at = app.update(&mut visual, |app, _| {
        app.player_mut().and_then(|p| p.position_s())
    });
    assert_eq!(at, Some(64.));

    // Keep, and Undo of it, also change the list.
    click(&mut visual, "sample-keep-6", Role::Button);
    visual.run_until_parked();
    assert_eq!(samples_to_check(&people, &visual), 0);
    click(&mut visual, "person-undo-identity-action", Role::Button);
    visual.run_until_parked();
    assert_eq!(samples_to_check(&people, &visual), 1);

    click(&mut visual, "sample-remove-6", Role::Button);
    visual.run_until_parked();
    assert_eq!(samples_to_check(&people, &visual), 0);
    // One that could not be checked is left, and that is no warning.
    people.read_with(&visual, |view, cx| {
        let (kind, words) = sections::voices_checked(view.saved_voices.as_ref().unwrap(), cx);
        assert_eq!(kind, StatusKind::Done, "{words}");
        assert!(words.contains("1 couldn’t be checked."), "{words}");
    });
    let message = people.read_with(&visual, |view, cx| view.message.as_ref().unwrap().text(cx));
    assert!(
        message.contains("Nothing else in the meeting changes."),
        "{message}"
    );
    assert_eq!(lib.load_voiceprints(&zoe.id).unwrap().embeddings.len(), 6);

    // A meeting that is there but cannot be read is something to look at.
    let dirs = lib.list_meeting_dirs().unwrap();
    std::fs::write(dirs[0].join("meeting.json"), "{").unwrap();
    people.update(&mut visual, |view, cx| view.check_saved_voices(None, cx));
    visual.run_until_parked();
    people.read_with(&visual, |view, cx| {
        for found in [
            &view.saved_voices,
            &view.detail.as_ref().unwrap().saved_voices,
        ] {
            let (kind, words) = sections::voices_checked(found.as_ref().unwrap(), cx);
            assert_eq!(kind, StatusKind::Attention, "{words}");
            assert!(words.contains("1 meeting could not be checked."), "{words}");
        }
    });
}

/// The check goes on while another page is open, and its result waits.
#[gpui::test]
fn a_check_of_saved_voices_outlives_leaving_the_page(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (lib, _, _) = saved_voices_fixture(dir.path());
    let app = state(dir.path(), lib, dir.path().join("unused"), cx);
    let visual = people_window(&app, ReadingSize::Standard, cx);
    draw(visual);
    // Press the button and leave before any background work can run.
    visual.update(|window, cx| {
        press("people-check-voices", window, cx);
        app.update(cx, |app, cx| app.navigate(crate::state::Route::Today, cx));
    });
    visual.run_until_parked();
    app.update(visual, |app, cx| {
        app.navigate(crate::state::Route::People { person: None }, cx)
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = draw_and_read(window, cx);
        let status = tree.read(tree.find("people-voices-checked")).1;
        assert!(
            status.starts_with("Checked 7 saved voice samples."),
            "{status}"
        );
    });
}

/// Whatever takes a person's samples away takes their count and name out of
/// the list, and an older answer does not bring them back.
#[gpui::test]
fn no_count_of_saved_voices_outlives_its_samples(cx: &mut TestAppContext) {
    for way in [
        "remove",
        "forget voice",
        "forget person",
        "forget clean profile",
        "merge",
        "another model",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (lib, ana, zoe) = saved_voices_fixture(dir.path());
        let clean = way == "forget clean profile";
        if clean {
            lib.write(|tx| {
                let mut prints = tx.library().load_voiceprints(&zoe.id)?;
                prints.embeddings.retain(|p| p.id == "vp-0");
                tx.save_voiceprints(&prints)
            })
            .unwrap();
        } else {
            keep_only_the_doubt(&lib, &zoe);
        }
        let second = Person::new(PersonId::parse("p-000003").unwrap(), "Zoe Second");
        save_people(&lib, &[&second]);
        let (app, people, mut visual) = voices_page(dir.path(), &lib, cx);
        click(&mut visual, "people-check-voices", Role::Button);
        assert_eq!(samples_to_check(&people, &visual), usize::from(!clean));
        let old = people.update(&mut visual, |view, _| {
            let found = view.saved_voices.as_ref().unwrap().as_ref().unwrap();
            if clean {
                assert_eq!(found.checked, 1);
                assert!(
                    found
                        .samples
                        .iter()
                        .all(|sample| sample.person_id != zoe.id)
                );
            }
            found.clone()
        });
        select(&people, &zoe, &mut visual);
        match way {
            "remove" => click(&mut visual, "sample-remove-0", Role::Button),
            "another model" => app.update(&mut visual, |app, cx| {
                app.navigate(crate::state::Route::People { person: None }, cx);
                let data_dir = &app.paths().data_dir;
                std::fs::create_dir_all(data_dir).unwrap();
                let (config, ()) = broscribe_core::config::Config::update(data_dir, |config| {
                    config.profile.speaker_embedding = "wespeaker-resnet34-lm".into();
                    Ok(())
                })
                .unwrap();
                app.set_config(config, cx);
            }),
            "merge" => {
                let model = broscribe_core::config::Config::default();
                let model = model.profile.speaker_embedding;
                let pair = ops::PersonPair::new(second.id.clone(), zoe.id.clone());
                let request = ops::MergePeople {
                    keep: second.id.clone(),
                    source: zoe.id.clone(),
                    revision: ops::preview_person_merge(&lib, &pair, &model)
                        .unwrap()
                        .revision,
                };
                ops::with_index(&lib, |tx, index| {
                    ops::merge_people(tx, index, &request, &model, None)
                })
                .unwrap();
                people.update(&mut visual, |view, cx| view.reload(cx));
            }
            _ => {
                let kind = if way == "forget voice" {
                    ForgetKind::Voice
                } else {
                    ForgetKind::Person
                };
                forget(&lib, dir.path(), &zoe.id, kind).unwrap();
                people.update(&mut visual, |view, cx| view.reload(cx));
            }
        }
        visual.run_until_parked();
        // Who is no longer listed may have left samples to someone else, and a
        // total without them would be wrong.
        let cleared = !matches!(way, "remove" | "forget voice");
        people.read_with(&visual, |view, _| {
            assert_eq!(view.saved_voices.is_none(), cleared, "{way}");
            let mine = view.detail.iter().filter(|d| d.person.id == zoe.id);
            let shown = mine.flat_map(|d| &d.saved_voices).flatten();
            assert!(
                !shown.flat_map(|v| &v.samples).any(sections::is_open),
                "{way}"
            );
        });
        select(&people, &ana, &mut visual);
        people.update(&mut visual, |view, cx| {
            view.saved_voices = Some(Ok(old));
            view.match_saved_voices(cx);
            let left = view.saved_voices.iter().flatten().flat_map(|v| &v.samples);
            assert!(!left.into_iter().any(|s| s.person_id == zoe.id), "{way}");
        });
    }
}

/// After Undo the profile can answer before the list is read again.
#[gpui::test]
fn the_answer_for_one_person_is_newer_than_the_list(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (lib, _, zoe) = saved_voices_fixture(dir.path());
    keep_only_the_doubt(&lib, &zoe);
    let (_, people, mut visual) = voices_page(dir.path(), &lib, cx);
    click(&mut visual, "people-check-voices", Role::Button);
    select(&people, &zoe, &mut visual);
    let prints = lib.load_voiceprints(&zoe.id).unwrap();
    click(&mut visual, "sample-remove-0", Role::Button);
    assert_eq!(samples_to_check(&people, &visual), 0);

    lib.write(|tx| tx.save_voiceprints(&prints)).unwrap();
    people.update(&mut visual, |view, cx| {
        view.check_saved_voices(Some(zoe.id.clone()), cx)
    });
    visual.run_until_parked();
    assert_eq!(samples_to_check(&people, &visual), 1);
    people.update(&mut visual, |view, cx| view.reload(cx));
    visual.run_until_parked();
    assert_eq!(samples_to_check(&people, &visual), 1);
}

/// Enter on Keep or Remove takes the button away. Undo from the keyboard
/// still finds the profile.
#[gpui::test]
fn undo_works_after_a_keyboard_decision_on_a_saved_voice(cx: &mut TestAppContext) {
    for button in ["Keep sample: ", "Remove sample: "] {
        let dir = tempfile::tempdir().unwrap();
        let (lib, _, zoe) = saved_voices_fixture(dir.path());
        // The doubtful sample first, so that Tab meets it first.
        lib.write(|tx| {
            let mut prints = tx.library().load_voiceprints(&zoe.id)?;
            prints.embeddings.reverse();
            tx.save_voiceprints(&prints)
        })
        .unwrap();
        let (_, people, mut visual) = voices_page(dir.path(), &lib, cx);
        click(&mut visual, "people-check-voices", Role::Button);
        select(&people, &zoe, &mut visual);
        people.update_in(&mut visual, |view, window, cx| {
            view.detail_focus.focus(window, cx)
        });
        enter_on(&mut visual, button);
        assert_eq!(samples_to_check(&people, &visual), 0, "{button}");
        visual.simulate_keystrokes("secondary-z");
        visual.run_until_parked();
        assert_eq!(samples_to_check(&people, &visual), 1, "{button}");
    }
}

/// Remove acts on the doubt that was shown, not on a sample that is fine now
/// or that was kept in another window.
#[gpui::test]
fn a_saved_voice_whose_doubt_is_gone_is_not_removed(cx: &mut TestAppContext) {
    for way in ["corrected", "kept"] {
        let dir = tempfile::tempdir().unwrap();
        let (lib, _, zoe) = saved_voices_fixture(dir.path());
        let (_, people, mut visual) = voices_page(dir.path(), &lib, cx);
        select(&people, &zoe, &mut visual);
        let samples = || lib.load_voiceprints(&zoe.id).unwrap().embeddings.len();
        let config = broscribe_core::config::Config::default();
        let model = &config.profile.speaker_embedding;
        if way == "corrected" {
            let dirs = lib.list_meeting_dirs().unwrap();
            let meeting = lib.load_meeting_at(&dirs[0]).unwrap();
            ops::with_index(&lib, |tx, index| {
                let line = [ops::segment_fingerprint(&meeting.segments[1])];
                ops::set_utterance_people(tx, index, &meeting.id, &line, None, model)
            })
            .unwrap();
        } else {
            let found = ops::check_saved_voices(&lib, Some(&zoe.id), model).unwrap();
            let decision = ops::SampleOutlierDecision {
                person_id: zoe.id.clone(),
                sample_id: found.samples[0].sample_id.clone(),
                revision: found.samples[0].revision.clone().unwrap(),
            };
            lib.write(|tx| ops::keep_sample(tx, &[decision], &config))
                .unwrap();
        }
        click(&mut visual, "sample-remove-6", Role::Button);
        assert_eq!(samples(), 7, "{way}");
        people.read_with(&visual, |view, _| {
            assert_eq!(view.message_kind, StatusKind::Failed);
            assert!(view.detail.as_ref().unwrap().doubt("vp-doubt").is_none());
        });
        // The row shows no doubt any more. Now it is an ordinary removal.
        click(&mut visual, "person-more-samples", Role::Button);
        click(&mut visual, "sample-remove-6", Role::Button);
        assert_eq!(samples(), 6, "{way}");
    }
}

/// The long Play label goes above the text instead of squeezing it.
#[gpui::test]
fn a_saved_voice_to_check_fits_a_narrow_window_at_the_largest_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (lib, _, zoe) = saved_voices_fixture(dir.path());
    lib.write(|tx| {
        let mut prints = tx.library().load_voiceprints(&zoe.id)?;
        prints.embeddings.retain(|print| print.id != "vp-5");
        tx.save_voiceprints(&prints)
    })
    .unwrap();
    let (_, people, mut visual) = voices_page(dir.path(), &lib, cx);
    select(&people, &zoe, &mut visual);
    for (size, width) in [(ReadingSize::Standard, 480.), (ReadingSize::Largest, 640.)] {
        for locale in [i18n::Locale::EnUs, i18n::Locale::FrFr, i18n::Locale::PtBr] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            crate::ui::kit::resize(&mut visual, width, 1800.);
            crate::ui::kit::use_text_size(&mut visual, size);
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                tree.find("sample-row-5");
                // All six rows are shown already, so nothing offers more.
                assert!(tree.all("person-more-samples").is_empty());
            });
            let [row, play, why] = [
                "person-sample-row-5",
                "person-sample-play-5",
                "person-sample-doubt-5",
            ]
            .map(|id| visual.debug_bounds(id).unwrap());
            let rem = visual.update(|window, _| window.rem_size());
            assert!(play.right() <= row.right(), "{locale:?} {size:?} {play:?}");
            assert!(why.right() <= row.right(), "{locale:?} {size:?} {why:?}");
            assert!(why.size.width >= rem * 11., "{locale:?} {size:?} {why:?}");
        }
    }
}

#[gpui::test]
fn leaving_people_preserves_in_flight_identity_undo_on_success_and_failure(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (lib, ana, zoe) = saved_voices_fixture(dir.path());
    let lib = lib.with_lock_wait(Duration::ZERO);
    let app = state(dir.path(), lib.clone(), dir.path().join("unused"), cx);
    app.update(cx, |app, cx| app.navigate(Route::people(), cx));
    let mut people = None;
    let window = cx.add_window(|window, cx| {
        let entity = cx.new(|cx| PeopleView::new(app.clone(), window, cx).embedded(setup_deps()));
        people = Some(entity.clone());
        Root::new(entity, window, cx)
    });
    let people = people.unwrap();
    cx.run_until_parked();
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(1400.)));
    select(&people, &zoe, &mut visual);
    let sample_count = || lib.load_voiceprints(&zoe.id).unwrap().embeddings.len();
    let initial_samples = sample_count();

    // 1. An unclicked Ready offer still expires when leaving People.
    click(&mut visual, "sample-remove-0", Role::Button);
    visual.run_until_parked();
    assert_eq!(sample_count(), initial_samples - 1);
    assert!(people.read_with(&visual, |view, _| matches!(
        view.identity_undo,
        Some(IdentityUndo::Ready { .. })
    )));
    app.update(&mut visual, |app, cx| app.navigate(Route::Meetings, cx));
    visual.run_until_parked();
    assert!(
        people.read_with(&visual, |view, _| view.identity_undo.is_none()),
        "leaving People must drop an unclicked Ready undo offer"
    );

    // 2. Leaving People while an Undo is in flight (Replaying) keeps the
    // request alive so its success replaces "Undoing…" instead of sticking.
    app.update(&mut visual, |app, cx| app.navigate(Route::people(), cx));
    visual.run_until_parked();
    click(&mut visual, "sample-remove-0", Role::Button);
    visual.run_until_parked();
    let after_second_remove = sample_count();
    people.update(&mut visual, |view, cx| view.undo_identity_action(cx));
    assert!(people.read_with(&visual, |view, _| matches!(
        view.identity_undo,
        Some(IdentityUndo::Replaying(_))
    )));
    app.update(&mut visual, |app, cx| app.navigate(Route::Meetings, cx));
    visual.run_until_parked();
    app.update(&mut visual, |app, cx| app.navigate(Route::people(), cx));
    visual.run_until_parked();
    assert_eq!(sample_count(), after_second_remove + 1);
    people.read_with(&visual, |view, _| {
        assert!(view.identity_undo.is_none());
        assert_eq!(
            view.message_kind,
            StatusKind::Done,
            "returning to People must show the completed undo status, not stuck Pending"
        );
    });

    // 3. Leaving People while an Undo fails (LibraryBusy) keeps the error and
    // retry offer intact across further state notifications until returning.
    click(&mut visual, "sample-remove-0", Role::Button);
    visual.run_until_parked();
    let after_third_remove = sample_count();
    lib.write(|_| {
        people.update(&mut visual, |view, cx| view.undo_identity_action(cx));
        app.update(&mut visual, |app, cx| app.navigate(Route::Meetings, cx));
        visual.run_until_parked();
        Ok(())
    })
    .unwrap();
    // Another state notification while still away must not wipe the restored retry offer.
    app.update(&mut visual, |app, cx| app.navigate(Route::Today, cx));
    visual.run_until_parked();
    app.update(&mut visual, |app, cx| app.navigate(Route::people(), cx));
    visual.run_until_parked();
    assert_eq!(sample_count(), after_third_remove);
    people.read_with(&visual, |view, _| {
        assert_eq!(
            view.message_kind,
            StatusKind::Failed,
            "returning to People must show the failed undo error"
        );
        assert!(
            matches!(view.identity_undo, Some(IdentityUndo::Ready { .. })),
            "failed in-flight undo must restore the retry offer"
        );
    });
    // Retrying now succeeds.
    people.update(&mut visual, |view, cx| view.undo_identity_action(cx));
    visual.run_until_parked();
    assert_eq!(sample_count(), after_third_remove + 1);

    // 4. Selecting another person while an Undo is in flight does not attach
    // completion feedback or a retry offer to the new selection.
    click(&mut visual, "sample-remove-0", Role::Button);
    visual.run_until_parked();
    lib.write(|_| {
        people.update(&mut visual, |view, cx| view.undo_identity_action(cx));
        people.update(&mut visual, |view, cx| view.select(ana.id.clone(), cx));
        visual.run_until_parked();
        Ok(())
    })
    .unwrap();
    people.read_with(&visual, |view, _| {
        assert_eq!(view.selected.as_ref(), Some(&ana.id));
        assert!(view.identity_undo.is_none());
        assert!(view.message.is_none());
    });
}
