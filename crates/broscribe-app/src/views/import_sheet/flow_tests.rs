//! Exercise the real controls and CLI boundary with synthetic, private files.
use super::*;
use crate::views::person_picker::fixtures;
use broscribe_core::SpeakerId;
use broscribe_core::schema::{Meeting, Segment, Source, Speaker, now};
use gpui::{TestAppContext, VisualTestContext};
use serde_json::{Value, json};
use std::sync::Mutex;

fn click(visual: &mut VisualTestContext, id: &str) {
    let point = visual.update(|window, cx| {
        ui::a11y_tree::draw_and_read(window, cx);
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| {
                node.path()
                    .last()
                    .is_some_and(|part| part.to_string() == id)
            })
            .unwrap_or_else(|| panic!("missing {id}"))
            .bounds()
            .center()
    });
    visual.simulate_click(point, Default::default());
    visual.run_until_parked();
}

fn prepare(spec: &Value, kind: ImportKind) -> Value {
    prepare_with(spec, kind, |_| {})
}

fn prepare_with(spec: &Value, kind: ImportKind, edit: impl FnOnce(&mut Meeting)) -> Value {
    let mut m = Meeting::new(MeetingId::random(), Source::Import, now());
    m.import_kind = kind;
    for i in 0..28 {
        m.segments.push(Segment {
            id: i,
            track: "track".into(),
            speaker: None,
            start: i as f64,
            end: i as f64 + 1.,
            text: format!("Synthetic line {i}"),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        });
    }
    if kind.is_meeting() {
        let voice = SpeakerId::new(1).unwrap();
        let mic = SpeakerId::new(2).unwrap();
        m.speakers = vec![Speaker::new(voice, "track"), Speaker::new(mic, "mic")];
        m.segments.truncate(4);
        m.segments[0].speaker = Some(voice);
        m.segments[0].text = "Voice 2: {name}".into();
        m.segments[2].speech_overlap.push([2., 3.]);
        m.segments[3].track = "mic".into();
        m.segments[3].speaker = Some(mic);
    }
    edit(&mut m);
    let file = json!({"meeting":m,"sha256":"abc","bytes":42});
    std::fs::write(spec["out"].as_str().unwrap(), file.to_string()).unwrap();
    json!({"out":spec["out"],"sha256":"abc","bytes":42})
}

#[gpui::test]
fn import_page_uses_one_private_result_for_copy_all_exports_and_save(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("private-source.wav");
    std::fs::write(&recording, []).unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
        let args = req.joined();
        if !args.starts_with("import ") {
            return Ok(json!({}));
        }
        assert!(!args.contains("private-"));
        let spec: Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
        let mut calls = log.lock().unwrap();
        calls.push((args.clone(), spec.clone()));
        if args.contains("--transcribe-only") {
            assert!(args.contains("--kind other-audio"));
            assert!(!args.contains("--handling"));
            assert_eq!(spec["participants"], json!([]));
            return Ok(prepare(&spec, ImportKind::OtherAudio));
        }
        assert_eq!(spec["transcript"], calls[0].1["out"]);
        assert!(Path::new(spec["transcript"].as_str().unwrap()).is_file());
        if args.contains("save-transcript") {
            assert!(args.contains("--handling move"));
            assert!(
                spec["path"]
                    .as_str()
                    .unwrap()
                    .ends_with("private-source.wav")
            );
            if calls.len() == 6 {
                return Err(CliError::answered("invalid_input", "Source changed."));
            }
            return Ok(json!({"meeting_id":"m-00000a"}));
        }
        assert!(args.contains("export-transcript"));
        assert_eq!(spec["timestamps"], true);
        Ok(json!({"out":spec["out"]}))
    });
    let (sheet, visual) = kit::root_window(cx, 1280., 1100., |window, cx| {
        cx.new(|cx| ImportSheet::page(state, window, cx))
    });
    sheet.update_in(visual, |sheet, window, cx| {
        sheet.append_paths(vec![recording], window, cx)
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("import-kind")),
            ("RadioGroup", "What is this file?")
        );
        assert_eq!(
            tree.read(tree.find("import-destination")),
            ("RadioGroup", "After transcribing")
        );
        assert!(sheet.read(cx).kind.is_meeting() && !sheet.read(cx).temporary);
    });
    click(visual, "import-other");
    click(visual, "import-temporary");
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert!(tree.all("import-participants-label").is_empty());
        assert!(tree.all("import-handling").is_empty());
    });
    click(visual, "import-submit");
    sheet.read_with(visual, |sheet, cx| {
        assert!(matches!(sheet.flow, Flow::Result { .. }));
        assert!(sheet.runs.read(cx).runs().is_empty());
    });
    let path = PathBuf::from(calls.lock().unwrap()[0].1["out"].as_str().unwrap());
    assert!(path.exists());
    assert!(kit::assert_text_region(
        visual,
        "Temporary transcript",
        "import-text",
        "Transcript"
    ));
    click(visual, "import-next");
    click(visual, "import-copy");
    let text = visual.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap());
    assert!(text.contains("Synthetic line 0") && text.contains("Synthetic line 27"));
    assert!(!text.contains("Speaker"));
    click(visual, "import-export");
    for (i, ext) in ["txt", "md", "json", "srt"].into_iter().enumerate() {
        click(visual, &format!("import-format-{i}"));
        let output = dir.path().join(format!("private-export.{ext}"));
        visual.simulate_new_path_selection(move |_| Some(output));
        visual.run_until_parked();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.last().unwrap().1["format"], ext);
    }
    click(visual, "import-save");
    click(visual, "handling-move");
    click(visual, "import-save-confirm");
    sheet.read_with(visual, |s, cx| {
        assert!(matches!(
            s.flow,
            Flow::Result {
                action: ResultAction::Handling,
                ..
            }
        ));
        assert!(matches!(s.notice, Some((kit::StatusKind::Failed, _))));
        assert!(!s.runs.read(cx).runs()[0].can_retry());
    });
    assert!(path.exists());
    click(visual, "import-save-confirm");
    sheet.read_with(visual, |s, _| assert!(matches!(s.flow, Flow::Submitted(_))));
    assert_eq!(calls.lock().unwrap().len(), 7);
    assert!(!path.parent().unwrap().exists());
}

#[gpui::test]
fn import_cancel_late_receipt_and_dismissal_cannot_repopulate_the_page(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("draft.wav");
    std::fs::write(&recording, []).unwrap();
    let outputs = Arc::new(Mutex::new(Vec::new()));
    let paths = outputs.clone();
    let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
        if !req.joined().contains("--transcribe-only") {
            return Ok(json!({}));
        }
        let spec: Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
        paths
            .lock()
            .unwrap()
            .push(PathBuf::from(spec["out"].as_str().unwrap()));
        Ok(prepare(&spec, ImportKind::Meeting))
    });
    let (sheet, visual) = kit::root_window(cx, 880., 800., |w, cx| {
        cx.new(|cx| ImportSheet::page(state, w, cx))
    });
    sheet.update_in(visual, |s, w, cx| s.append_paths(vec![recording], w, cx));
    visual.run_until_parked();
    sheet.update_in(visual, |s, w, cx| {
        s.temporary = true;
        assert!(s.submit(cx));
        let Flow::Transcribing(flag) = &s.flow else {
            panic!()
        };
        let flag = flag.clone();
        s.cancel(w, cx);
        assert!(flag.load(std::sync::atomic::Ordering::SeqCst));
        assert!(s.submit(cx));
    });
    visual.run_until_parked();
    let path = outputs.lock().unwrap().last().unwrap().clone();
    assert!(path.exists());
    // Only the generated labels change. Even text that looks like a
    // speaker prefix, and the complete plain-text copy, stay literal.
    for locale in Locale::ALL {
        visual.update(|_, cx| i18n::apply_locale(locale, cx));
        visual.update(|window, cx| {
            let tree = ui::a11y_tree::draw_and_read(window, cx);
            let voice = |number| ui::format::voice_number_in(locale, number);
            let mic = i18n::fmt_in(locale, Key::MeetingVoiceMic, &[("voice", &voice(2))]);
            for (name, words) in [
                (voice(1).as_str(), "Voice 2: {name}"),
                (
                    i18n::t_in(locale, Key::MeetingVoiceUnknown),
                    "Synthetic line 1",
                ),
                (
                    i18n::t_in(locale, Key::MeetingVoiceOverlap),
                    "Synthetic line 2",
                ),
                (&mic, "Synthetic line 3"),
            ] {
                let expected = i18n::fmt_in(
                    locale,
                    Key::RetentionItem,
                    &[("name", name), ("words", words)],
                );
                assert!(tree.nodes.iter().any(|node| node.name == expected));
            }
        });
    }
    sheet.update(visual, |s, cx| {
        s.copy_result(cx);
        let copied = cx.read_from_clipboard().unwrap().text().unwrap();
        assert!(
            copied
                == concat!(
                    "[00:00:00] Voice 1: Voice 2: {name}\n",
                    "[00:00:01] Unknown: Synthetic line 1\n",
                    "[00:00:02] Overlapping speech: Synthetic line 2\n",
                    "[00:00:03] Voice 2 (mic): Synthetic line 3",
                )
        );
    });
    for option in [
        ResultAction::Formats,
        ResultAction::Handling,
        ResultAction::Idle,
    ] {
        sheet.update_in(visual, |s, w, cx| {
            if option != ResultAction::Idle {
                s.result_options(option, cx);
            }
            s.focus.focus(w, cx);
        });
        visual.refresh().unwrap();
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        sheet.read_with(visual, |s, _| {
            assert!(matches!(
                s.flow,
                Flow::Result {
                    action: ResultAction::Idle,
                    ..
                }
            ))
        });
        assert!(path.exists());
    }
    sheet.update_in(visual, |s, w, cx| {
        assert!(matches!(s.flow, Flow::Result { .. }));
        s.append_paths(vec![dir.path().into()], w, cx);
        assert_eq!(s.paths.len(), 1);
        s.result_options(ResultAction::Formats, cx);
        s.export_result(broscribe_core::export::ExportFormat::Text, cx);
        s.cancel(w, cx);
        assert!(s.paths.is_empty() && matches!(s.flow, Flow::Draft));
    });
    visual.simulate_new_path_selection(move |_| Some(dir.path().join("late.txt")));
    visual.run_until_parked();
    assert!(!path.parent().unwrap().exists());
    sheet.read_with(visual, |s, cx| {
        assert!(s.notice.is_none());
        assert!(s.runs.read(cx).runs.is_empty());
    });
}

#[gpui::test]
fn import_append_never_silently_changes_temporary_to_save(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("draft.wav");
    std::fs::write(&recording, []).unwrap();
    let (state, _, _) = fixtures::state(cx, dir.path());
    let (sheet, visual) = kit::root_window(cx, 880., 800., |w, cx| {
        cx.new(|cx| ImportSheet::new(state, vec![recording.clone()], w, cx))
    });
    visual.run_until_parked();
    sheet.update_in(visual, |s, w, cx| {
        s.temporary = true;
        s.append_paths(vec![recording, dir.path().into()], w, cx);
    });
    visual.run_until_parked();
    sheet.update(visual, |s, cx| {
        assert_eq!(s.paths.len(), 2);
        assert!(!s.submit(cx));
        assert!(s.temporary && s.runs.read(cx).runs.is_empty());
    });
}

#[gpui::test]
fn import_page_uses_platform_picker_and_guards_late_selections(cx: &mut TestAppContext) {
    use broscribe_platform::HostPlatform;
    use gpui::{OperatingSystem, PlatformInfo, PlatformTarget};
    cx.set_platform_info(PlatformInfo {
        os: OperatingSystem::Linux,
        target: PlatformTarget::Native,
    });
    cx.update(|cx| cx.bind_keys(ui::keymap::key_bindings_for(HostPlatform::Linux, cx)));
    for mixed in [true, false] {
        cx.set_can_select_mixed_files_and_dirs(mixed);
        let dir = tempfile::tempdir().unwrap();
        let recording = dir.path().join("draft.wav");
        let extra = dir.path().join("extra.wav");
        for path in [&recording, &extra] {
            std::fs::write(path, []).unwrap();
        }
        let (state, _, _) = fixtures::state(cx, dir.path());
        let (sheet, visual) = kit::root_window(cx, 880., 800., |w, cx| {
            cx.new(|cx| ImportSheet::page(state, w, cx))
        });
        click(visual, "import-choose-files");
        let selected = recording.clone();
        visual.simulate_path_prompt_response(move |opts| {
            assert!(opts.files && opts.multiple);
            assert_eq!(opts.directories, mixed);
            Some(vec![selected])
        });
        visual.run_until_parked();
        visual.update(|w, cx| {
            assert!(sheet.read(cx).kind_focus[0].is_focused(w));
        });
        visual.simulate_keystrokes("right");
        visual.run_until_parked();
        sheet.read_with(visual, |s, _| assert_eq!(s.kind, ImportKind::OtherAudio));
        click(visual, "import-add-files");
        sheet.update_in(visual, |s, w, cx| {
            s.append_paths(vec![dir.path().to_owned()], w, cx)
        });
        visual.simulate_path_prompt_response(move |opts| {
            assert!(opts.files && !opts.directories && opts.multiple);
            Some(vec![recording, extra])
        });
        visual.run_until_parked();
        sheet.update_in(visual, |s, w, cx| {
            assert_eq!(s.paths.len(), 3);
            s.pick(true, w, cx);
            s.focus.focus(w, cx);
        });
        visual.refresh().unwrap();
        visual.simulate_keystrokes(if mixed { "ctrl-." } else { "escape" });
        let stale = dir.path().to_owned();
        visual.simulate_path_prompt_response(move |opts| {
            assert!(!opts.files && opts.directories && opts.multiple);
            Some(vec![stale])
        });
        visual.run_until_parked();
        sheet.read_with(visual, |s, _| assert!(s.paths.is_empty()));
    }
}

#[gpui::test]
fn import_drop_and_navigation_release_private_files_and_restore_meeting_defaults(
    cx: &mut TestAppContext,
) {
    use crate::state::Route;
    use gpui::{FileDropEvent, point, px};
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("draft.wav");
    std::fs::write(&recording, []).unwrap();
    let output = Arc::new(Mutex::new(None));
    let report = output.clone();
    let (state, _, _) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
        if req.joined().contains("--transcribe-only") {
            let spec: Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
            *report.lock().unwrap() = Some(PathBuf::from(spec["out"].as_str().unwrap()));
            return Ok(prepare(&spec, ImportKind::Meeting));
        }
        Ok(json!({}))
    });
    let (main, visual) = ui::u56_tests::root_shell(&state, cx);
    kit::resize(visual, 1280., 800.);
    for settings in [false, true] {
        state.update(visual, |s, cx| s.navigate(Route::Import, cx));
        visual.run_until_parked();
        visual.refresh().unwrap();
        let position = point(px(680.), px(205.));
        visual.simulate_event(FileDropEvent::Entered {
            position,
            paths: gpui::ExternalPaths([recording.clone()].into_iter().collect()),
        });
        visual.simulate_event(FileDropEvent::Submit { position });
        visual.run_until_parked();
        let sheet = main.read_with(visual, |m, _| m.open_import_for_test().unwrap());
        visual.update(|w, cx| {
            let tree = ui::a11y_tree::draw_and_read(w, cx);
            assert!(tree.all("drop-hint-title").is_empty());
            assert!(!w.has_active_dialog(cx));
        });
        sheet.update(visual, |s, cx| {
            assert!(s.page && !s.temporary && s.kind.is_meeting());
            assert_eq!(s.paths.len(), 1);
            s.temporary = true;
            assert!(s.submit(cx));
        });
        visual.run_until_parked();
        let path = output.lock().unwrap().take().unwrap();
        assert!(path.exists());
        drop(sheet);
        if settings {
            main.update_in(visual, |m, w, cx| {
                m.open_settings_with_follow_up(
                    None,
                    true,
                    crate::views::settings::SettingsPageFollowUp::None,
                    w,
                    cx,
                )
            });
        } else {
            state.update(visual, |s, cx| s.navigate(Route::Meetings, cx));
        }
        visual.run_until_parked();
        visual.refresh().unwrap();
        assert!(!path.exists());
        if settings {
            main.update_in(visual, |m, w, cx| m.complete_leave_settings(w, cx));
            visual.run_until_parked();
            main.read_with(visual, |m, cx| {
                assert!(m.open_import_for_test().unwrap().read(cx).paths.is_empty())
            });
        }
    }
}

#[test]
fn import_kind_and_move_apply_only_to_raw_media_in_mixed_batches() {
    let form = ImportForm {
        paths: vec!["album".into(), "batch.json".into()],
        info: Some(vec![
            PathInfo::Folder {
                recordings: Some(3),
            },
            PathInfo::Manifest { meetings: Some(2) },
        ]),
        title: "Ignored".into(),
        prefilled_title: None,
        date: "Ignored".into(),
        language: "pt-BR".into(),
        participants: vec!["Invalid <!!>".into()],
        handling: Handling::Move,
    };
    let requests = form
        .validate_in(ImportKind::OtherAudio, Locale::PtBr)
        .unwrap();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].handling, Handling::Move);
    assert_eq!(requests[0].language.as_deref(), Some("pt-BR"));
    assert!(requests[0].args().contains(&"other-audio".into()));
    assert_eq!(requests[1].handling, Handling::Copy);
    assert!(
        requests[1].manifest && requests[1].kind.is_meeting() && requests[1].language.is_none()
    );
    assert!(!requests[1].args().contains(&"other-audio".into()));
    assert!(
        requests
            .iter()
            .all(|r| r.title.is_none() && r.date.is_none() && r.participants.is_empty())
    );
}

#[gpui::test]
fn import_finishing_after_reset_updates_the_list_without_replacing_the_draft(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (state, library, _) = fixtures::state_with_fake_cli(cx, dir.path(), |_, _| Ok(json!({})));
    let (sheet, visual) = kit::root_window(cx, 880., 800., |w, cx| {
        cx.new(|cx| ImportSheet::page(state, w, cx))
    });
    let first = dir.path().join("batch");
    let next = dir.path().join("next.wav");
    std::fs::create_dir(&first).unwrap();
    std::fs::write(first.join("broken.wav"), []).unwrap();
    std::fs::write(&next, []).unwrap();
    sheet.update_in(visual, |s, w, cx| s.append_paths(vec![first], w, cx));
    visual.run_until_parked();
    let (runs, id) = sheet.update_in(visual, |s, w, cx| {
        let request = s.form(cx).validate().unwrap().remove(0);
        let id = s.runs.update(cx, |runs, cx| {
            runs.add(request, cx);
            runs.start_next(cx).unwrap().0
        });
        s.reset(w, cx);
        s.append_paths(vec![next.clone()], w, cx);
        (s.runs.clone(), id)
    });
    visual.run_until_parked();
    let mut meeting = Meeting::new(MeetingId::random(), Source::Import, now());
    meeting.processing.status = broscribe_core::schema::ProcessingStatus::Done;
    library
        .write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            broscribe_core::index::Index::rebuild(tx)?;
            Ok(())
        })
        .unwrap();
    runs.update(visual, |runs, cx| {
        // The folder failed, but the same command recovered an earlier Move.
        let outcome = ImportOutcome(json!({
            "imported": [],
            "failed": [{"path":"broken.wav", "code":"decode"}],
            "completed_moves": [{"meeting_id": meeting.id}]
        }));
        runs.finish(id, ImportRunStatus::Done(outcome), cx);
        assert_eq!(runs.runs()[0].activity_state(), ActivityState::Failed);
    });
    visual.run_until_parked();
    sheet.read_with(visual, |s, _| {
        assert_eq!(s.paths, [next]);
        assert!(matches!(s.flow, Flow::Draft));
        assert!(s.recent.iter().any(|hit| hit.meeting_id == meeting.id));
    });
}

#[gpui::test]
fn import_empty_page_uses_current_defaults_only_for_the_first_selection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let (state, _, _) = fixtures::state(cx, dir.path());
    let defaults = |state: &mut AppState, handling, lang: &str, cx: &mut Context<AppState>| {
        let mut next = state.config().clone();
        next.import_handling = handling;
        next.default_language = Some(lang.into());
        state.set_config(next, cx);
    };
    state.update(cx, |s, cx| defaults(s, Handling::Move, "fr", cx));
    let (sheet, visual) = kit::root_window(cx, 880., 800., |w, cx| {
        cx.new(|cx| ImportSheet::page(state.clone(), w, cx))
    });
    state.update(visual, |s, cx| defaults(s, Handling::Copy, "pt-BR", cx));
    let recording = dir.path().join("draft.wav");
    std::fs::write(&recording, []).unwrap();
    sheet.update_in(visual, |s, w, cx| s.append_paths(vec![recording], w, cx));
    visual.run_until_parked();
    sheet.update(visual, |s, cx| {
        let request = &s.form(cx).validate().unwrap()[0];
        assert_eq!(request.handling, Handling::Copy);
        assert_eq!(request.language.as_deref(), Some("pt-BR"));
        s.set_handling(Handling::Reference, cx);
    });
    state.update(visual, |s, cx| defaults(s, Handling::Move, "fr", cx));
    sheet.update_in(visual, |s, w, cx| {
        s.append_paths(vec![dir.path().to_owned()], w, cx)
    });
    visual.run_until_parked();
    sheet.read_with(visual, |s, cx| {
        assert_eq!(s.handling, Handling::Reference);
        assert_eq!(s.language.read(cx).value(), "pt-BR");
    });
}

#[gpui::test]
fn import_global_file_command_rejects_a_response_after_the_draft_is_replaced(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let (state, _, _) = fixtures::state(cx, dir.path());
    let (main, visual) = ui::u56_tests::root_shell(&state, cx);
    state.update(visual, |s, cx| s.navigate(crate::state::Route::Import, cx));
    visual.run_until_parked();
    let sheet = main.read_with(visual, |m, _| m.open_import_for_test().unwrap());
    for folder in [false, true] {
        visual.update(|w, cx| {
            let root = w.window_handle().downcast::<Root>().unwrap();
            ui::main_window_command(root, crate::menu::AppCommand::Import { folder }, cx);
        });
        visual.run_until_parked();
        sheet.update_in(visual, |s, w, cx| s.reset(w, cx));
        let path = dir.path().join("late.wav");
        visual.simulate_path_prompt_response(move |options| {
            assert_eq!((options.files, options.directories), (!folder, folder));
            Some(vec![path])
        });
        visual.run_until_parked();
        sheet.read_with(visual, |s, _| assert!(s.paths.is_empty()));
    }
}

#[gpui::test]
fn temporary_result_find_matches_folded_text_across_pages_and_clears_on_reset(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let recording = dir.path().join("private-long.wav");
    std::fs::write(&recording, []).unwrap();
    let (state, lib, _) = fixtures::state_with_fake_cli(cx, dir.path(), move |req, _| {
        let args = req.joined();
        if !args.starts_with("import ") {
            return Ok(json!({}));
        }
        let spec: Value = serde_json::from_slice(req.stdin.unwrap()).unwrap();
        Ok(prepare_with(&spec, ImportKind::OtherAudio, |m| {
            m.segments[2].text = "Opening café briefing".into();
            m.segments[26].text = "Follow-up CAFE budget".into();
            m.segments[27].text = "Final Café sign-off".into();
        }))
    });
    let before_ids = lib.list_meeting_ids().unwrap();
    let (sheet, visual) = kit::root_window(cx, 1280., 1100., |window, cx| {
        cx.new(|cx| ImportSheet::page(state.clone(), window, cx))
    });
    sheet.update_in(visual, |sheet, window, cx| {
        sheet.append_paths(vec![recording], window, cx)
    });
    visual.run_until_parked();
    click(visual, "import-other");
    click(visual, "import-temporary");
    click(visual, "import-submit");

    // Copy before Find so we can verify copy output stays untouched.
    click(visual, "import-copy");
    let copied_before = visual.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap());

    // Focus Find input and type a query with accent folding.
    let find_input = sheet.read_with(visual, |s, _| s.result_find.clone());
    find_input.update_in(visual, |input, window, cx| input.focus(window, cx));
    visual.simulate_input("cafe");
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("import-find-status")).1, "1 of 3");
        assert_eq!(
            tree.read(tree.find("import-line-2")).1,
            "Match: Opening café briefing"
        );
    });

    // Enter advances to match 2 on the final partial page (25–28 -> index 2 is line 26).
    visual.simulate_keystrokes("enter");
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("import-find-status")).1, "2 of 3");
        assert_eq!(
            tree.read(tree.find("import-line-2")).1,
            "Match: Follow-up CAFE budget"
        );
        assert_eq!(tree.read(tree.find("import-range")).1, "Lines 25–28 of 28");
    });

    // Next button moves to match 3 (last line on partial page), Shift+Enter steps back.
    click(visual, "import-find-step-1");
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("import-find-status")).1, "3 of 3");
        assert_eq!(
            tree.read(tree.find("import-line-3")).1,
            "Match: Final Café sign-off"
        );
    });
    find_input.update_in(visual, |input, window, cx| input.focus(window, cx));
    visual.simulate_keystrokes("shift-enter");
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("import-find-status")).1, "2 of 3");
    });

    // Leading/trailing spaces trim like MeetingView::update_find; whitespace-only produces no status.
    find_input.update_in(visual, |input, window, cx| {
        input.replace_all("  cafe  ", window, cx);
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("import-find-status")).1, "2 of 3");
    });
    find_input.update_in(visual, |input, window, cx| {
        input.replace_all("budget ", window, cx);
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("import-find-status")).1, "1 of 1");
    });
    for blank in [" ", "   "] {
        find_input.update_in(visual, |input, window, cx| {
            input.replace_all(blank, window, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = ui::a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("import-find-status").is_empty(),
                "blank query {blank:?} must not match or show No matches"
            );
        });
    }

    // No-match query shows status and disables step buttons.
    find_input.update_in(visual, |input, window, cx| {
        input.replace_all("nomatchterm", window, cx);
    });
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("import-find-status")).1, "No matches");
    });

    // Escape in Find clears the query without discarding the temporary result.
    find_input.update_in(visual, |input, window, cx| input.focus(window, cx));
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    sheet.read_with(visual, |s, cx| {
        assert!(matches!(s.flow, Flow::Result { .. }));
        assert!(s.result_find.read(cx).value().is_empty());
    });

    // Copy output is identical to before Find, and nothing was written to the library or search.
    click(visual, "import-copy");
    let copied_after = visual.update(|_, cx| cx.read_from_clipboard().unwrap().text().unwrap());
    assert_eq!(copied_after, copied_before);
    assert_eq!(lib.list_meeting_ids().unwrap(), before_ids);
    assert!(state.read_with(visual, |s, _| s.search().query().text.is_none()));

    // Discarding the result via reset clears all Find state.
    find_input.update_in(visual, |input, window, cx| {
        input.replace_all("cafe", window, cx);
    });
    visual.run_until_parked();
    sheet.update_in(visual, |s, window, cx| s.reset(window, cx));
    visual.run_until_parked();
    sheet.read_with(visual, |s, cx| {
        assert!(matches!(s.flow, Flow::Draft));
        assert!(s.result_find.read(cx).value().is_empty());
    });
}
