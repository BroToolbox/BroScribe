use super::tests::{dismissed_at, named, open_review, open_review_with, with_audio};
use super::*;
use crate::views::person_picker::fixtures::{self, sid};
use broscribe_core::index::Index;
use broscribe_core::live_identity::{LiveOutcome, LiveReviewItem};
use broscribe_platform::PlayerState;
use gpui::{TestAppContext, WindowHandle};

fn rendered(
    window: WindowHandle<ReviewView>,
    cx: &mut TestAppContext,
) -> crate::ui::a11y_tree::Tree {
    cx.update_window(window.into(), |_, window, cx| {
        crate::ui::a11y_tree::draw_and_read(window, cx)
    })
    .unwrap()
}

fn focus_list(window: WindowHandle<ReviewView>, cx: &mut TestAppContext) {
    window
        .update(cx, |view, window, cx| view.focus_handle.focus(window, cx))
        .unwrap();
    rendered(window, cx);
}

#[gpui::test]
fn r21_neon_review_paints_one_primary_action(cx: &mut TestAppContext) {
    let (window, _app, _lib, _fixture, _dir) = open_review(cx);
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(1440.0.into(), 900.0.into()));
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.find("review-name-0");
        assert_eq!(
            kit::painted_primary_actions(window, cx),
            ["review-start-identifying"]
        );
    });
}

#[gpui::test]
fn duplicate_review_and_undo_redo_work_across_tabs(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    let (window, app, lib, seed, _dir) = open_review_with(cx, |lib, seed| {
        for person in [&seed.ana, &seed.jose] {
            fixtures::enroll(lib, person, &fixtures::voice(1.));
        }
    });
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(px(880.), px(800.)));
    let check = |visual: &mut gpui::VisualTestContext, expected: ReviewTab, pairs: usize| {
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        assert_eq!(tree.read(tree.find("tab-0")), ("Tab", "Identify (3)"));
        assert_eq!(tree.read(tree.find("tab-1")), ("Tab", "Dismissed (0)"));
        assert_eq!(
            tree.read(tree.find("tab-2")).1,
            format!("Possible duplicates ({pairs})")
        );
        assert_eq!(
            tree.all("review-list").is_empty(),
            expected != ReviewTab::Identify
        );
        assert_eq!(
            tree.all("review-dismissed-list").is_empty(),
            expected != ReviewTab::Dismissed
        );
        assert_eq!(
            tree.all("review-duplicates-heading").is_empty(),
            expected != ReviewTab::Duplicates
        );
        window
            .update(visual, |view, _, _| {
                assert_eq!(view.tab, expected);
                assert_eq!(view.decision_count, 3 + pairs);
            })
            .unwrap();
    };
    check(&mut visual, ReviewTab::Identify, 1);
    click(&mut visual, "tab-2", Role::Tab);
    check(&mut visual, ReviewTab::Duplicates, 1);
    click(&mut visual, "duplicate-review-1", Role::Button);
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.find("duplicate-confirm-1");
    });
    click(&mut visual, "duplicate-cancel-1", Role::Button);
    click(&mut visual, "duplicate-separate-1", Role::Button);
    check(&mut visual, ReviewTab::Duplicates, 0);
    visual.update(|window, cx| {
        crate::ui::a11y_tree::draw_and_read(window, cx).find("review-no-duplicates");
    });
    click(&mut visual, "tab-1", Role::Tab);
    click(&mut visual, "review-identity-undo", Role::Button);
    check(&mut visual, ReviewTab::Dismissed, 1);
    click(&mut visual, "review-identity-redo", Role::Button);
    check(&mut visual, ReviewTab::Dismissed, 0);
    app.update(&mut visual, |state, cx| state.open_review(cx));
    visual.run_until_parked();
    check(&mut visual, ReviewTab::Identify, 0);

    // The visible dismissal offer takes priority over the earlier separation.
    for tab in ["tab-1", "tab-2"] {
        visual.simulate_keystrokes("d");
        visual.run_until_parked();
        assert!(dismissed_at(&lib, &seed, 1));
        click(&mut visual, tab, Role::Tab);
        visual.simulate_keystrokes("secondary-z");
        visual.run_until_parked();
        assert!(!dismissed_at(&lib, &seed, 1));
        check(&mut visual, ReviewTab::Identify, 0);
    }

    // The header explicitly replays identity history. Its status must not
    // offer to undo the unrelated dismissal.
    visual.simulate_keystrokes("d");
    visual.run_until_parked();
    click(&mut visual, "review-identity-undo", Role::Button);
    assert!(dismissed_at(&lib, &seed, 1));
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    assert_eq!(tree.read(tree.find("tab-2")).1, "Possible duplicates (1)");
    assert!(tree.all("review-undo").is_empty());
}

#[cfg(test)]
#[gpui::test]
fn localized_review_keeps_the_same_tabs_and_score_at_both_widths(cx: &mut TestAppContext) {
    let (window, _, _lib, seed, _dir) = open_review_with(cx, with_audio);
    let key = playback_key(&(seed.meeting, sid(1)));
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    for (locale, title, voice, score, spoken_score) in [
        (
            Locale::EnUs,
            "Identify",
            "Voice 2",
            "voice 0.70",
            "Voice similarity 0.70",
        ),
        (
            Locale::PtBr,
            "Identificar",
            "Voz 2",
            "voz 0,70",
            "Semelhança de voz 0,70",
        ),
        (
            Locale::FrFr,
            "Identifier",
            "Voix 2",
            "voix 0,70",
            "Similarité vocale 0,70",
        ),
    ] {
        for width in [880., 1280.] {
            visual.simulate_resize(gpui::size(px(width), px(800.)));
            for size in [
                broscribe_core::config::ReadingSize::Standard,
                broscribe_core::config::ReadingSize::Largest,
            ] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    crate::ui::apply_reading_size(size, cx);
                    window.set_rem_size(cx.theme().font_size);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert_eq!(tree.read(tree.find("tab-0")).1, format!("{title} (3)"));
                    assert_eq!(
                        tree.read(tree.find("review-voice-disc-1")),
                        ("Image", voice)
                    );
                    assert!(tree.read(tree.find("review-row-1")).1.starts_with(voice));
                    let spoken = tree.read(tree.find("review-voice-score-1")).1;
                    assert_eq!(spoken, spoken_score);
                    let previous = review_control_bounds(window, &format!("sample-previous-{key}"));
                    let next = review_control_bounds(window, &format!("sample-next-{key}"));
                    assert_eq!(previous.top(), next.top(), "{locale:?} {size:?} {width}");
                    assert!(previous.right() < next.left() && next.right() <= px(width));
                    let nodes = gpui::base::test_support::snapshots(window);
                    let controls: Vec<_> = nodes
                        .iter()
                        .filter(|n| {
                            n.role() == Some(Role::Tab)
                                || n.label() == Some(i18n::t(Key::ReviewStart, cx))
                        })
                        .collect();
                    assert_eq!(controls.len(), 4);
                    for node in controls {
                        assert!(
                            node.bounds().left() >= px(0.) && node.bounds().right() <= px(width),
                            "{locale:?} {size:?} {width}"
                        );
                    }
                    assert!(
                        gpui::base::test_support::texts(window)
                            .iter()
                            .any(|text| text.text().starts_with(score)),
                        "{locale:?} {size:?}"
                    );
                });
                let excerpt = visual.debug_bounds("review-excerpt-0").unwrap();
                assert!(
                    excerpt.size.width >= px(120.) && excerpt.right() <= px(width),
                    "{locale:?} {size:?} {width} {excerpt:?}"
                );
            }
        }
    }
}

#[gpui::test]
fn review_failure_and_retry_follow_locale_without_rereading_the_queue(cx: &mut TestAppContext) {
    let (window, _app, _lib, _fixture, _dir) = open_review(cx);
    window
        .update(cx, |view, _, cx| {
            view.identity.snapshot.apply_groups(
                Err(broscribe_core::Error::io(
                    "/private/synthetic/meeting.json",
                    std::io::ErrorKind::PermissionDenied.into(),
                )),
                &mut view.rows,
            );
            cx.notify();
        })
        .unwrap();
    for locale in Locale::ALL {
        cx.update(|cx| i18n::apply_locale(locale, cx));
        let tree = rendered(window, cx);
        let message = format!(
            "{} {}",
            i18n::t_in(locale, Key::ReviewGroupError),
            i18n::t_in(locale, Key::FeedbackCausePermission),
        );
        assert_eq!(tree.read(tree.find("review-status")).1, message);
        let (role, retry) = tree.read(tree.find("review-status-retry"));
        assert_eq!(role, "Button");
        assert!(retry.contains(&message), "{retry}");
    }
}

#[gpui::test]
fn today_duplicate_request_reveals_the_section_after_loading(cx: &mut TestAppContext) {
    let (window, app, _lib, _synthetic, _dir) = open_review(cx);
    window
        .update(cx, |view, _, cx| {
            view.loading = true;
            cx.notify();
        })
        .unwrap();
    app.update(cx, |state, cx| state.open_review_duplicates(cx));
    rendered(window, cx);
    window
        .update(cx, |view, _, cx| {
            assert_eq!(view.tab, ReviewTab::Duplicates);
            let example = view.rows[0].clone();
            view.rows.extend((4..=12).map(|number| {
                let mut row = example.clone();
                row.entry.item.speaker_id = sid(number);
                row
            }));
            view.primary_len = view.rows.len();
            let keep = PersonId::random();
            view.identity
                .snapshot
                .duplicates
                .push(ops::PersonDuplicate {
                    pair: ops::PersonPair::new(keep.clone(), PersonId::random()),
                    names: ["Taylor Example".into(), "T. Example".into()],
                    companies: [None, None],
                    roles: [None, None],
                    samples: [None, None],
                    sample_clips: [None, None],
                    score: 0.95,
                    meeting_count: 1,
                    keep,
                    keep_locked: false,
                    revision: "synthetic".into(),
                });
            view.loading = false;
            cx.notify();
        })
        .unwrap();
    rendered(window, cx).find("review-duplicates-heading");
    window
        .update(cx, |view, window, cx| {
            window.simulate_next_frame(cx);
            assert!(view.duplicates_focus.is_focused(window));
            assert_eq!(view.tab, ReviewTab::Duplicates);
            assert_eq!(view.scroll.offset().y, px(0.));
        })
        .unwrap();
}

#[cfg(test)]
#[gpui::test]
fn waiting_rows_keep_shortcuts_and_promote_the_selected_suggestion(cx: &mut TestAppContext) {
    use gpui::base::test_support::{snapshots, texts};
    let (window, _app, _lib, _synthetic, _dir) = open_review_with(cx, with_audio);
    window
        .update(cx, |view, _, cx| {
            let mut duplicate = view.rows[1].clone();
            duplicate.entry.item.speaker_id = sid(4);
            view.rows.push(duplicate);
            view.primary_len += 1;
            cx.notify();
        })
        .unwrap();
    focus_list(window, cx);
    cx.simulate_keystrokes(window.into(), "down");
    cx.update_window(window.into(), |_, window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.find("review-keyboard-help");
        assert_eq!(
            tree.read(tree.find("review-speaker-1")),
            ("Label", "José Pereira?")
        );
        assert_eq!(
            tree.read(tree.find("review-voice-disc-1")),
            ("Image", "Voice 2")
        );
        let open = tree.find("review-open-1");
        assert_eq!(tree.read(open), ("Link", "Open meeting · Synthetic sync"));
        assert_eq!(tree.nodes[open].description, "Synthetic sync");
        let row = &tree.nodes[tree.find("review-row-1")];
        assert!(
            row.name.starts_with("Voice 2 in “Synthetic sync”,"),
            "{row:?}"
        );
        assert!(
            row.name
                .contains("Suggested José Pereira, voice similarity 0.70"),
            "{row:?}"
        );

        assert_eq!(
            tree.read(tree.find("review-voice-score-1")),
            ("Label", "Voice similarity 0.70")
        );
        assert_eq!(
            tree.read(tree.find("review-no-suggestion-0")),
            ("Label", "No suggestion")
        );
        let confirm = tree.assert_button_label("review-accept-1", "Accept José Pereira");
        assert_eq!(
            confirm.description,
            "Accept José Pereira as Voice 2 in “Synthetic sync”. BroScribe learns this voice from the speaker’s samples."
        );
        tree.assert_button_label("review-reject-1", "Reject");
        assert_eq!(
            tree.assert_button_label("review-name-0", "Name…").name,
            "Name… Voice 1 in “Synthetic sync”"
        );
        tree.assert_button_label("review-dismiss-1", "Can't tell");
        let controls = snapshots(window);
        let bounds = |id: &str| {
            controls
                .iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == id)
                })
                .unwrap_or_else(|| panic!("missing {id}"))
                .bounds()
        };
        let play_id = controls
            .iter()
            .find(|node| {
                node.role() == Some(Role::Button)
                    && node
                        .path()
                        .iter()
                        .any(|part| part.to_string() == "review-row-1")
                    && node.label().is_some_and(|name| name.starts_with("Play "))
            })
            .unwrap()
            .bounds();
        let ids = [
            "review-accept-1",
            "review-reject-1",
            "review-name-1",
            "review-dismiss-1",
        ];
        let actions = ids.map(bounds);
        assert!(bounds("review-proposal-1").bottom() <= actions[0].top());
        assert!(play_id.bottom() <= actions[0].top());
        assert!(
            actions
                .windows(2)
                .all(|pair| pair[0].left() < pair[1].left())
        );
        let painted = texts(window);
        let inside = |id: &str, text: &str| {
            painted.iter().any(|label| {
                label.text() == text && label.path().iter().any(|part| part.to_string() == id)
            })
        };
        assert!(inside("review-voice-score-1", "voice 0.70"));
        let hint = Kbd::format(&Keystroke::parse("r").unwrap());
        assert!(!inside("review-reject-1", &hint));
        assert!(!inside("review-reject-3", &hint));
        assert!(
            tree.nodes[tree.find("review-reject-1")]
                .description
                .contains("won’t suggest")
        );
        let scale = window.scale_factor();
        let row_bounds = actions[0];
        assert!(
            window.painted_quads().iter().any(|quad| {
                quad.border_widths.bottom == px(1.).scale(scale)
                    && quad.border_widths.top == px(1.).scale(scale)
                    && quad.bounds.size.width > (row_bounds.size.width * 2.).scale(scale)
            }),
            "expected a bordered voice card"
        );
        assert_eq!(
            kit::painted_primary_actions(window, cx),
            ["review-accept-1"]
        );
    })
    .unwrap();
}

#[cfg(test)]
fn largest_review_window(
    cx: &mut TestAppContext,
) -> (
    gpui::AnyWindowHandle,
    Entity<AppState>,
    fixtures::Synthetic,
    tempfile::TempDir,
) {
    use broscribe_core::config::ReadingSize;
    use broscribe_core::learning::{self, LearningReport, ReidentifyInput};
    use broscribe_core::queue::{JOB_JSON, Job};
    use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};

    let dir = tempfile::tempdir().unwrap();
    let (state, lib, synthetic) = fixtures::state(cx, dir.path());
    with_audio(&lib, &synthetic);
    let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
    let (config, ()) = Config::update(&data_dir, |config| {
        config.appearance.reading_size = ReadingSize::Largest;
        config
            .setup
            .completed_steps
            .push(crate::views::setup::ASSISTANT_DONE.into());
        Ok(())
    })
    .unwrap();
    let request = lib
        .write(|tx| learning::request(tx, &config.profile.speaker_embedding, None))
        .unwrap();
    let job_file = lib
        .root()
        .join(broscribe_core::paths::QUEUE_DIR)
        .join(request.job_id.as_str())
        .join(JOB_JSON);
    let mut job: Job = serde_json::from_slice(&std::fs::read(&job_file).unwrap()).unwrap();
    let mut input = ReidentifyInput::of(&job).unwrap();
    input.processed = input.requested;
    input.report = Some(LearningReport {
        generation: input.requested,
        ..Default::default()
    });
    job.input = input.to_value().unwrap();
    job.state = JobState::Done;
    std::fs::write(&job_file, serde_json::to_vec(&job).unwrap()).unwrap();
    state.update(cx, |state, cx| {
        state.set_config(config, cx);
        state.refresh_recheck(cx);
    });
    let main = cx.update(|cx| {
        crate::ui::theme::init(cx);
        crate::menu::install_app_menu(Some(&state), |_, _| {}, cx);
        crate::ui::open_main_window(
            &state,
            &crate::views::setup::SetupDeps {
                mic: Arc::new(FakeMicCapture::new(16_000)),
                system: Arc::new(FakeSystemInfo::default()),
            },
            cx,
        )
        .unwrap()
    });
    state.update(cx, |state, cx| state.open_review(cx));
    cx.run_until_parked();
    let mut visual = gpui::VisualTestContext::from_window(main.into(), cx);
    visual.update(|window, cx| {
        window.activate_window();
        crate::ui::apply_reading_size(ReadingSize::Largest, cx);
        window.set_rem_size(cx.theme().font_size);
    });
    let size = gpui::size(px(1440.), px(900.));
    visual.simulate_resize(size);
    crate::ui::kit::dialog_gate::draw(&mut visual);
    visual.update(|window, cx| {
        assert_eq!(
            (window.viewport_size(), window.rem_size()),
            (size, gpui::Pixels::from(32.)),
            "capture dimensions and 200% reading size"
        );
        assert_eq!(
            state.read(cx).config().appearance.reading_size,
            ReadingSize::Largest
        );
    });
    (main.into(), state, synthetic, dir)
}

#[cfg(test)]
fn review_control_bounds(window: &Window, id: &str) -> gpui::Bounds<gpui::Pixels> {
    gpui::base::test_support::snapshots(window)
        .iter()
        .find(|node| {
            node.path()
                .last()
                .is_some_and(|part| part.to_string() == id)
        })
        .unwrap_or_else(|| panic!("missing {id}"))
        .bounds()
}

#[cfg(test)]
#[track_caller]
fn assert_inside(control: gpui::Bounds<gpui::Pixels>, container: gpui::Bounds<gpui::Pixels>) {
    assert!(
        container.contains(&control.origin),
        "{control:?} in {container:?}"
    );
    assert!(
        control.right() <= container.right() && control.bottom() <= container.bottom(),
        "{control:?} in {container:?}"
    );
}

#[cfg(test)]
#[gpui::test]
fn identify_finishes_recheck_with_an_inline_summary(cx: &mut TestAppContext) {
    let (window, app, _, _dir) = largest_review_window(cx);
    app.update(cx, |app, cx| app.open_identify(None, cx));
    cx.run_until_parked();
    let mut visual = gpui::VisualTestContext::from_window(window, cx);
    crate::ui::kit::dialog_gate::draw(&mut visual);
    let status = visual
        .debug_bounds("review-recheck")
        .expect("inline status");
    let dismiss = visual.update(|window, _| review_control_bounds(window, "review-recheck-hide"));
    assert_inside(dismiss, status);
    assert!(status.size.height <= status.size.width / 4., "{status:?}");
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    assert!(
        tree.subtree(tree.find("review-recheck"))
            .contains(&tree.find("review-recheck-line-0"))
    );
}

#[cfg(test)]
#[gpui::test]
fn largest_review_shows_the_first_voice_controls_above_the_fold(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::{click, draw};
    let (window, _app, synthetic, _dir) = largest_review_window(cx);
    let mut visual = gpui::VisualTestContext::from_window(window, cx);
    draw(&mut visual);
    let viewport = visual.debug_bounds("review-scroll").unwrap();
    let row = visual.debug_bounds("review-row-0").unwrap();
    let recheck = visual.debug_bounds("review-recheck").unwrap();
    assert_inside(recheck, viewport);
    assert!(recheck.bottom() <= row.top(), "{recheck:?}, {row:?}");
    let disc = visual.debug_bounds("review-voice-disc-0").unwrap();
    let play = format!("sample-play-{}", playback_key(&(synthetic.meeting, sid(1))));
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert!(
            tree.subtree(tree.find("review-scroll"))
                .contains(&tree.find("review-recheck-line-0")),
            "completed recheck scrolls with the decisions"
        );
        for id in [
            play.as_str(),
            "review-name-0",
            "review-dismiss-0",
            "review-more-0",
        ] {
            assert_inside(review_control_bounds(window, id), viewport);
        }
        let name = review_control_bounds(window, "review-name-0");
        assert_inside(disc, row);
        assert!(disc.bottom() <= name.top());
        let texts = gpui::base::test_support::texts(window);
        for (id, label) in [(play.as_str(), "Play sample"), ("review-name-0", "Name…")] {
            let text = texts
                .iter()
                .find(|text| {
                    text.text() == label && text.path().iter().any(|part| part.to_string() == id)
                })
                .unwrap_or_else(|| panic!("missing complete label {label}"));
            assert_inside(text.bounds(), review_control_bounds(window, id));
        }
    });
    let more = visual.update(|window, _| review_control_bounds(window, "review-more-0"));
    visual.simulate_mouse_move(more.center(), None, gpui::Modifiers::none());
    click(&mut visual, "review-more-0", Role::Button);
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert!(
            tree.nodes.iter().any(|node| node.name == "Open meeting"),
            "{tree:?}"
        );
        assert!(tree.nodes.iter().any(|node| node.name == "Name…"));
    });
}

#[gpui::test]
fn review_and_identify_tab_reveal_scroll_controls(cx: &mut TestAppContext) {
    use broscribe_core::config::ReadingSize;
    for size in [ReadingSize::Standard, ReadingSize::Largest] {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) = fixtures::state(cx, dir.path());
        with_audio(&lib, &s);
        app.update(cx, |st, cx| st.open_review(cx));
        let (_, visual) = crate::ui::kit::root_window(cx, 1440., 900., |window, cx| {
            let app = app.clone();
            cx.new(|cx| ReviewView::new(app, window, cx))
        });
        crate::ui::kit::use_text_size(visual, size);
        crate::ui::kit::assert_tab_region(visual, "Review", "review-scroll", &["Name…"]);
        app.update(visual, |state, cx| {
            state.navigate(Route::Identify { meeting: None }, cx)
        });
        crate::ui::kit::assert_tab_region(visual, "Identify", "identify-card", &["Can't tell"]);
    }
}

#[cfg(test)]
/// A review queue of `extra` more voices than the fixture's, long enough to
/// be a virtual list, in a 1280 × 720 window under the app's root.
fn long_review_queue(
    cx: &mut TestAppContext,
    extra: u32,
) -> (
    Entity<ReviewView>,
    &mut gpui::VisualTestContext,
    fixtures::Synthetic,
    tempfile::TempDir,
) {
    let dir = tempfile::tempdir().unwrap();
    let (app, lib, s) = fixtures::state(cx, dir.path());
    lib.write(|tx| {
        let mut m = tx.library().load_meeting(&s.meeting)?;
        let template = m.speaker(fixtures::sid(1)).unwrap().clone();
        for n in 4..4 + extra {
            let mut speaker = template.clone();
            speaker.id = fixtures::sid(n);
            m.speakers.push(speaker);
            let mut line = m.segments[0].clone();
            line.id = 100 + n;
            line.speaker = Some(fixtures::sid(n));
            line.start = f64::from(n) * 10.0;
            line.end = line.start + 4.0;
            m.segments.push(line);
        }
        tx.save_meeting(&m)?;
        broscribe_core::index::Index::rebuild(tx)?;
        Ok(())
    })
    .unwrap();
    app.update(cx, |st, cx| st.open_review(cx));
    let (view, visual) = crate::ui::kit::root_window(cx, 1280., 720., |window, cx| {
        let app = app.clone();
        cx.new(|cx| ReviewView::new(app, window, cx))
    });
    assert!(view.read_with(visual, |view, _| view.primary_len
        >= super::render::VIRTUAL_QUEUE_MIN));
    (view, visual, s, dir)
}

/// Round 13: a long review queue renders as a virtual list in a share of
/// the window; at both sizes, Tab and Shift+Tab reveal each row's controls.
#[cfg(test)]
#[gpui::test]
fn r13_long_review_queue_tab_reveals_row_controls(cx: &mut TestAppContext) {
    let (_view, visual, _s, _dir) = long_review_queue(cx, 11);
    crate::ui::kit::assert_tab_region_at_both_sizes(visual, "Review rows", "review-rows", &[]);
}

#[cfg(test)]
/// Scroll the review page so `list` sits at the top of its viewport, as a
/// person does before turning the wheel over it.
fn show_list(
    visual: &mut gpui::VisualTestContext,
    page: &gpui::ScrollHandle,
    list: &gpui::ListState,
) {
    let mut offset = page.offset();
    offset.y = (offset.y + page.bounds().top() - list.viewport_bounds().top())
        .clamp(-page.max_offset().y, gpui::Pixels::ZERO);
    page.set_offset(offset);
    visual.update(|window, cx| {
        window.refresh();
        window.draw(cx).clear(cx);
    });
    visual.run_until_parked();
}

#[cfg(test)]
/// The selected row's first and last Tab stops, as labels.
fn selected_row_stops(
    view: &Entity<ReviewView>,
    visual: &mut gpui::VisualTestContext,
) -> [String; 2] {
    view.read_with(visual, |view, _| {
        let item = &view.rows[view.selected].entry.item;
        [
            format!("Name… {}", speaker_label(item)),
            format!("More for {}", speaker_name(item.speaker_id)),
        ]
    })
}

/// Round 14: past its list box, a long queue is one Tab stop, the selected
/// row. After the person scrolls that row away with the wheel, Tab from
/// before the list and Shift+Tab from after it still enter the list at the
/// selected row, shown whole; at Standard (wide rows) and Largest (compact
/// rows), with the selection at the start and in the middle of the queue.
#[cfg(test)]
#[gpui::test]
fn r14_review_queue_tab_enters_the_selected_row_after_the_wheel_moved_it_away(
    cx: &mut TestAppContext,
) {
    use broscribe_core::config::ReadingSize;
    let (view, visual, _s, _dir) = long_review_queue(cx, 11);
    for size in [ReadingSize::Standard, ReadingSize::Largest] {
        crate::ui::kit::use_text_size(visual, size);
        for selected in [0, 6] {
            view.update(visual, |view, cx| view.select(selected, cx));
            let stops = selected_row_stops(&view, visual);
            let required: Vec<&str> = stops.iter().map(String::as_str).collect();
            let list = view.read_with(visual, |view, _| view.queue_list.clone());
            // Away from the selection: to the end, then (for a selection in
            // the middle) back to the start.
            let page = view.read_with(visual, |view, _| view.scroll.clone());
            let away = move |visual: &mut gpui::VisualTestContext| {
                show_list(visual, &page, &list);
                crate::ui::kit::wheel_to_edge(visual, &list, true);
                if selected > 0 {
                    crate::ui::kit::wheel_to_edge(visual, &list, false);
                }
                assert!(
                    list.item_is_above_viewport(selected) == Some(true)
                        || list.item_is_below_viewport(selected) == Some(true),
                    "the wheel moved row {selected} out of view"
                );
            };
            crate::ui::kit::assert_tab_region_after(
                visual,
                &format!("Review queue, row {selected} scrolled away, at {size:?}"),
                "review-rows",
                &required,
                away,
            );
        }
    }
}

/// Round 14 (council R14C-3, Fable #3): from eight voices the queue is a
/// virtual list, which laid each row out at its content's width: at Largest
/// the selected row was 1,132 px in a 1,336 px list, its selection and
/// click target ending short. Every drawn row spans the list, at both
/// sizes.
#[cfg(test)]
#[gpui::test]
fn r14_virtual_review_rows_span_the_list(cx: &mut TestAppContext) {
    use broscribe_core::config::ReadingSize;
    let (view, visual, _s, _dir) = long_review_queue(cx, 11);
    for size in [ReadingSize::Standard, ReadingSize::Largest] {
        crate::ui::kit::use_text_size(visual, size);
        let list = view.read_with(visual, |view, _| view.queue_list.clone());
        let viewport = list.viewport_bounds();
        // The list keeps a ring's width free at each side.
        let inner = viewport.size.width - crate::ui::kit::RING_OUTSET * 2.;
        const ROWS: [&str; 8] = [
            "review-row-0",
            "review-row-1",
            "review-row-2",
            "review-row-3",
            "review-row-4",
            "review-row-5",
            "review-row-6",
            "review-row-7",
        ];
        let rows: Vec<_> = ROWS
            .into_iter()
            .filter_map(|row| visual.debug_bounds(row).map(|bounds| (row, bounds)))
            .filter(|(_, bounds)| bounds.intersects(&viewport))
            .collect();
        assert!(
            rows.len() > 1,
            "{size:?}: the list draws its rows: {rows:?}"
        );
        for (name, row) in rows {
            assert!(
                row.size.width >= inner - gpui::px(0.5),
                "{size:?}: row {name:?} is {:?} wide in a {:?} list",
                row.size.width,
                viewport.size.width
            );
        }
    }
}

/// Round 14, council (R14C-1): the queue as a virtual list hands
/// AccessKit its rows' places from 0 (Linux read the first as "2") and the
/// list box its size; the rows drawn from the top are 0, 1, ….
#[cfg(test)]
#[gpui::test]
fn r14_virtual_review_rows_count_from_zero(cx: &mut TestAppContext) {
    let (view, visual, _s, _dir) = long_review_queue(cx, 11);
    let (count, drawn) = view.read_with(visual, |view, _| {
        let list = &view.queue_list;
        let drawn = (0..list.item_count())
            .filter(|ix| list.item_is_below_viewport(*ix) == Some(false))
            .count();
        (view.primary_len as u64, drawn as u64)
    });
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    tree.assert_set("review-list", count, Some(0..drawn.min(count)));
}

/// Round 14: a list box whose selected row the wheel moved out of view
/// shows that row again when Tab brings focus to it, so its keys never act
/// on a row the person cannot see; the selection itself stays.
#[cfg(test)]
#[gpui::test]
fn r14_review_list_box_shows_its_selection_when_it_takes_focus(cx: &mut TestAppContext) {
    use broscribe_core::config::ReadingSize;
    let (view, visual, _s, _dir) = long_review_queue(cx, 11);
    for size in [ReadingSize::Standard, ReadingSize::Largest] {
        crate::ui::kit::use_text_size(visual, size);
        view.update(visual, |view, cx| view.select(4, cx));
        let (page, list) = view.read_with(visual, |view, _| {
            (view.scroll.clone(), view.queue_list.clone())
        });
        // Focus elsewhere, then the wheel.
        assert!(crate::ui::kit::tab_to(visual, "Start identifying"));
        show_list(visual, &page, &list);
        crate::ui::kit::wheel_to_edge(visual, &list, true);
        assert_eq!(list.item_is_above_viewport(4), Some(true), "{size:?}");
        assert!(
            crate::ui::kit::tab_to(visual, "Speakers waiting for review"),
            "{size:?}"
        );
        assert_eq!(
            (
                list.item_is_above_viewport(4),
                list.item_is_below_viewport(4)
            ),
            (Some(false), Some(false)),
            "{size:?}: the focused list box shows its selected row"
        );
        assert_eq!(view.read_with(visual, |view, _| view.selected), 4);
    }
}

#[cfg(test)]
/// Round 14: the naming popover a long queue's selected row opens is drawn
/// after everything else; Tab from the page's last control must not fall
/// into it and back to the controls after the list. The Tab cycle closes
/// through the whole page, the popover right after its row, at both sizes.
#[cfg(test)]
#[gpui::test]
fn r14_review_naming_popover_keeps_the_tab_cycle_whole(cx: &mut TestAppContext) {
    use broscribe_core::config::ReadingSize;
    let (view, visual, _s, _dir) = long_review_queue(cx, 11);
    let name = view.read_with(visual, |view, _| {
        format!("Name… {}", speaker_label(&view.rows[2].entry.item))
    });
    for size in [ReadingSize::Standard, ReadingSize::Largest] {
        crate::ui::kit::use_text_size(visual, size);
        // Each direction starts from a naming popover just opened (leaving
        // it may end the session).
        let reopen = {
            let view = view.clone();
            move |visual: &mut gpui::VisualTestContext| {
                view.update_in(visual, |view, window, cx| {
                    if view.naming.is_none() {
                        view.select(2, cx);
                        view.start_naming(window, cx);
                    }
                });
            }
        };
        crate::ui::kit::assert_tab_region_after(
            visual,
            &format!("Review naming popover at {size:?}"),
            "review-rows",
            &["Start identifying", "Name for", &name],
            reopen,
        );
    }
}

/// Round 14: the person types in the naming popover of a long queue's
/// selected row, then turns the wheel until the row is out of view. Focus
/// stays in the popover's field and the keyboard goes on working: Tab
/// moves on through the page, at both sizes.
#[cfg(test)]
#[gpui::test]
fn r14_review_naming_keeps_focus_when_the_wheel_moves_its_row_away(cx: &mut TestAppContext) {
    use broscribe_core::config::ReadingSize;
    let (view, visual, _s, _dir) = long_review_queue(cx, 11);
    let (page, list) = view.read_with(visual, |view, _| {
        (view.scroll.clone(), view.queue_list.clone())
    });
    for size in [ReadingSize::Standard, ReadingSize::Largest] {
        crate::ui::kit::use_text_size(visual, size);
        view.update_in(visual, |view, window, cx| {
            view.end_naming(cx);
            view.select(2, cx);
            view.start_naming(window, cx);
        });
        assert!(crate::ui::kit::tab_to(visual, "Name for"), "{size:?}");
        let field = visual.update(|window, cx| window.focused(cx));
        show_list(visual, &page, &list);
        crate::ui::kit::wheel_to_edge(visual, &list, true);
        assert_eq!(list.item_is_above_viewport(2), Some(true), "{size:?}");
        assert_eq!(
            visual.update(|window, cx| window.focused(cx)),
            field,
            "{size:?}"
        );
        visual.simulate_keystrokes("tab");
        visual.run_until_parked();
        let moved = visual.update(|window, cx| window.focused(cx));
        assert!(
            moved.is_some() && moved != field,
            "{size:?}: Tab moved on from the field: {moved:?} {field:?}"
        );
    }
}

fn live_review_item(i: u32) -> LiveReviewItem {
    LiveReviewItem {
        turn_id: format!("synthetic-{i}"),
        decision: u64::from(i) + 1,
        outcome: LiveOutcome::Unmapped,
        person_id: None,
        track: "t0".into(),
        from_s: 0.,
        to_s: 1.,
        mapped: false,
        supported: Vec::new(),
        lines: Vec::new(),
        review_key: format!("synthetic-review-{i}"),
    }
}

/// Fill the dismissed, short, live and coverage lists with `n` entries
/// each, copies of the queue's first row, so each is a virtual list; select
/// the sixth dismissed and the sixth short voice. Returns the labels Tab must
/// reach: the selected rows' last stops and the first and last rows' stops
/// of the lists whose every row holds one.
fn fill_secondary_lists(view: &mut ReviewView, n: u32) -> Vec<String> {
    let row = view.rows[0].clone();
    let item = &row.entry.item;
    let mut short = Vec::new();
    for i in 0..n {
        let mut voice = row.clone();
        voice.entry.item.speaker_id = sid(100 + i);
        voice.entry.too_short = true;
        short.push(voice);
    }
    view.rows.truncate(view.primary_len);
    view.rows.extend(short);
    view.short_limit = n as usize;
    view.dismissed = (0..n)
        .map(|i| DismissedEntry {
            row: DismissedRow {
                meeting_id: item.meeting_id.clone(),
                meeting_title: item.meeting_title.clone(),
                started_at: item.started_at,
                speaker_id: sid(200 + i),
                talk_s: item.talk_s,
                assignment: item.assignment,
                person_id: None,
                dismissed_at: item.started_at,
                sample_text: Vec::new(),
            },
            fence: row.fence.clone(),
            revision: row.speaker_revision(),
            source: None,
            samples: Vec::new(),
        })
        .collect();
    view.dismissed_selection = 5;
    view.live = (0..n)
        .map(|i| LiveReviewMeeting {
            meeting_id: item.meeting_id.clone(),
            title: Some(format!("Synthetic sync {i}")),
            started_at: item.started_at,
            recording_sha256: None,
            items: vec![live_review_item(i)],
        })
        .collect();
    view.without_transcript = (0..n)
        .map(|i| {
            let mut entry = row.entry.clone();
            entry.item.speaker_id = sid(300 + i);
            entry
        })
        .collect();
    view.show_without_transcript = true;
    view.selected = view.primary_len + 5;
    let title = item.meeting_title.as_deref();
    vec![
        format!("More for {}", speaker_name(sid(105))),
        format!("Restore {}", label_of(sid(205), title)),
        "Review in meeting: Synthetic sync 0".into(),
        format!("Review in meeting: Synthetic sync {}", n - 1),
        format!("Open meeting for {}", label_of(sid(300), title)),
        format!("Open meeting for {}", label_of(sid(300 + n - 1), title)),
    ]
}

#[gpui::test]
fn live_keyboard_paging_stops_when_the_list_becomes_inline(cx: &mut TestAppContext) {
    let (view, visual, _, _dir) = long_review_queue(cx, 8);
    view.update(visual, |view, cx| {
        fill_secondary_lists(view, 8);
        cx.notify();
    });
    visual.update(crate::ui::a11y_tree::draw_and_read);
    view.update(visual, |view, cx| {
        assert_eq!(view.live_list.item_count(), 8);
        view.live.pop();
        cx.notify();
    });
    visual.update(crate::ui::a11y_tree::draw_and_read);
    assert_eq!(
        view.read_with(visual, |view, _| view.live_list.item_count()),
        7
    );
}

/// Round 14: the review page's other long lists, at Standard and Largest.
/// The dismissed and short lists, like the queue, are one Tab stop each, the
/// selected row; after the wheel moved it away, Tab and Shift+Tab still
/// enter the list there. The live-names and coverage lists, whose every row
/// has a button, take Tab through every row, drawn or not: forward from
/// their start to their last row, backward from their end to their first.
#[cfg(test)]
fn r14_review_secondary_lists_tab_reaches_their_rows_after_the_wheel(
    cx: &mut TestAppContext,
    size: broscribe_core::config::ReadingSize,
) {
    let (view, visual, _s, _dir) = long_review_queue(cx, 11);
    let required = view.update(visual, |view, cx| {
        let required = fill_secondary_lists(view, 10);
        cx.notify();
        required
    });
    for tab in [ReviewTab::Identify, ReviewTab::Dismissed] {
        let (page, lists) = view.update(visual, |view, cx| {
            view.select_tab(tab, cx);
            let lists = if tab == ReviewTab::Dismissed {
                vec![view.dismissed_list.clone()]
            } else {
                vec![
                    view.short_list.clone(),
                    view.live_list.clone(),
                    view.coverage_list.clone(),
                ]
            };
            (view.scroll.clone(), lists)
        });
        let required: Vec<_> = required
            .iter()
            .enumerate()
            .filter(|(ix, _)| (*ix == 1) == (tab == ReviewTab::Dismissed))
            .map(|(_, label)| label.as_str())
            .collect();
        kit::use_text_size(visual, size);
        let mut forward = true;
        kit::assert_tab_region_after(
            visual,
            &format!("Review {tab:?} at {size:?}"),
            "review-rows",
            &required,
            move |visual| {
                for (ix, list) in lists.iter().enumerate() {
                    assert!(list.item_count() >= 10, "list {ix} is virtual");
                    show_list(visual, &page, list);
                    kit::wheel_to_edge(visual, list, ix == 0 || !forward);
                    if ix == 0 {
                        assert_eq!(list.item_is_above_viewport(5), Some(true));
                    }
                }
                forward = false;
            },
        );
    }
}

#[gpui::test]
fn r14_review_secondary_lists_tab_reaches_their_rows_after_the_wheel_at_standard(
    cx: &mut TestAppContext,
) {
    r14_review_secondary_lists_tab_reaches_their_rows_after_the_wheel(
        cx,
        broscribe_core::config::ReadingSize::Standard,
    );
}

#[gpui::test]
fn r14_review_secondary_lists_tab_reaches_their_rows_after_the_wheel_at_largest(
    cx: &mut TestAppContext,
) {
    r14_review_secondary_lists_tab_reaches_their_rows_after_the_wheel(
        cx,
        broscribe_core::config::ReadingSize::Largest,
    );
}

#[cfg(test)]
#[gpui::test]
fn largest_identify_uses_the_window_and_fits_the_player_and_decisions(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::{click, draw};
    let (window, app, synthetic, _dir) = largest_review_window(cx);
    let mut visual = gpui::VisualTestContext::from_window(window, cx);
    draw(&mut visual);
    let start_bounds = visual.update(|window, _| {
        let start = gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.label() == Some("Start identifying"))
            .expect("Start identifying button");
        assert_ne!(start.disabled(), Some(true));
        assert!(start.visible(), "{start:?}");
        assert_inside(
            start.bounds(),
            gpui::Bounds::new(gpui::Point::default(), window.viewport_size()),
        );
        start.bounds()
    });
    visual.simulate_mouse_move(start_bounds.center(), None, gpui::Modifiers::none());
    click(&mut visual, "review-start-identifying", Role::Button);
    assert_eq!(
        app.read_with(&visual, |app, _| app.route().clone()),
        Route::Identify { meeting: None },
        "click on Start identifying at {start_bounds:?}"
    );
    assert!(visual.debug_bounds("main-toolbar").is_none());
    assert!(visual.debug_bounds("main-sidebar").is_none());
    let viewport = visual.debug_bounds("identify-card").unwrap();
    let question = visual.debug_bounds("identify-question").unwrap();
    let heading = visual.debug_bounds("identify-title").unwrap();
    let search = visual.debug_bounds("identify-search-label").unwrap();
    assert_inside(search, viewport);
    let play = format!("sample-play-{}", playback_key(&(synthetic.meeting, sid(1))));
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("identify-title")),
            ("Heading", "Identify voices · 1 of 3")
        );
        assert_eq!(
            tree.read(tree.find("identify-progress")),
            ("ProgressIndicator", "Voices answered")
        );
        assert!(tree.all("identify-heard-heading").is_empty());
        assert!(tree.all("person-picker-list").is_empty());
        let exit = tree.assert_button_label("identify-leave", "Done for now");
        assert_eq!(exit.description, "Back to the review queue (Esc)");
        let leave = review_control_bounds(window, "identify-leave");
        let player = review_control_bounds(window, play.as_str());
        assert!(leave.right() <= heading.left());
        assert!(question.bottom() <= player.top());
        for id in [play.as_str(), "identify-cant-tell"] {
            assert_inside(review_control_bounds(window, id), viewport);
        }
    });
    visual.simulate_keystrokes("n");
    draw(&mut visual);
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.find("person-picker-list");
    });
    visual.simulate_keystrokes("escape s");
    draw(&mut visual);
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("identify-title")).1,
            "Identify voices · 2 of 3"
        );
        let candidate = review_control_bounds(window, "identify-option-0");
        let confirm = review_control_bounds(window, "identify-confirm-single");
        assert_inside(candidate, viewport);
        assert_inside(confirm, viewport);
        assert!(candidate.bottom() <= confirm.top());
    });
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    draw(&mut visual);
    assert_eq!(
        app.read_with(&visual, |app, _| app.route().clone()),
        Route::Review
    );
    assert!(visual.debug_bounds("main-toolbar").is_some());

    app.update(&mut visual, |app, cx| app.open_identify(None, cx));
    draw(&mut visual);
    visual.update(|window, cx| {
        window.dispatch_action(Box::new(crate::menu::SearchMeetings), cx);
    });
    draw(&mut visual);
    assert!(visual.debug_bounds("main-toolbar").is_some());
}

#[cfg(test)]
#[gpui::test]
fn identify_key_legend_stays_on_one_line_when_shown(cx: &mut TestAppContext) {
    let (window, _app, _lib, _synthetic, _dir) = open_review_with(cx, with_audio);
    window
        .update(cx, |view, _, cx| view.enter_focus(None, cx))
        .unwrap();
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    for (width, rem, required) in [(1440., 16., false), (1440., 32., false), (2160., 16., true)] {
        let rem = gpui::Pixels::from(rem);
        visual.simulate_resize(gpui::size(width, 900.).map(gpui::Pixels::from));
        visual.update(|window, cx| {
            window.set_rem_size(rem);
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            tree.find("identify-title");
        });
        if let Some(bounds) = visual.debug_bounds("identify-key-legend") {
            assert!(
                bounds.size.height <= rem,
                "{width} at rem {rem}: {bounds:?}"
            );
        } else {
            assert!(!required, "wide Identify header has room for keyboard help");
        }
    }
}

#[cfg(test)]
#[gpui::test]
fn review_loading_and_secondary_sections_keep_the_waiting_list_independent(
    cx: &mut TestAppContext,
) {
    use crate::ui::kit::dialog_gate::click;

    let (window, _app, _lib, s, _dir) = open_review(cx);
    let mut initial = None;
    window
        .update(cx, |view, _, cx| {
            initial = Some(std::mem::take(&mut view.rows));
            view.primary_len = 0;
            view.decision_count = 0;
            view.loading = true;
            view.loaded = false;
            cx.notify();
        })
        .unwrap();
    let loading = rendered(window, cx);
    assert_eq!(
        loading.read(loading.find("review-status")),
        ("Status", "Reading the review queue…")
    );
    window
        .update(cx, |view, _, cx| {
            view.loading = false;
            view.loaded = true;
            cx.notify();
        })
        .unwrap();
    let empty = rendered(window, cx);
    assert!(empty.all("review-live-heading").is_empty());
    assert_eq!(
        empty.read(empty.find("review-empty-title")).1,
        "No speakers to review"
    );

    window
        .update(cx, |view, _, cx| {
            view.rows = initial.take().unwrap();
            view.primary_len = view.rows.len();
            view.decision_count = view.primary_len + 1;
            let mut quality = view.rows[0].entry.clone();
            quality.item.speaker_id = sid(9);
            quality.item.talk_s = 14.;
            view.without_transcript.push(quality);
            view.live.push(LiveReviewMeeting {
                meeting_id: s.meeting.clone(),
                title: Some("Synthetic sync".into()),
                started_at: view.rows[0].entry.item.started_at,
                recording_sha256: None,
                items: (0..3).map(live_review_item).collect(),
            });
            view.message = Some(ReviewText::new(|_| "A review update.".into()));
            cx.notify();
        })
        .unwrap();
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(px(1000.), px(1400.)));
    let closed = rendered(window, cx);
    assert!(closed.all("review-quality-list").is_empty());
    assert!(closed.all("review-coverage-hint").is_empty());
    let section_order = &closed.nodes[closed.find("review")].children;
    assert!(
        section_order
            .iter()
            .position(|node| *node == closed.find("review-header"))
            < section_order
                .iter()
                .position(|node| *node == closed.find("review-activity"))
    );
    assert!(closed.parent(closed.find("review-list")).is_some());
    assert!(closed.find("review-list") < closed.find("review-conflicts-heading"));
    assert!(closed.find("review-conflicts-heading") < closed.find("review-quality-heading"));
    assert_eq!(
        closed.read(closed.find("review-live-heading")),
        ("Heading", "Meetings with names to review (1)")
    );
    assert!(
        closed
            .read(closed.find("review-live-caption-0"))
            .1
            .starts_with("3 names you gave while recording need review")
    );
    assert_eq!(
        closed.read(closed.find("review-quality-heading")),
        ("Heading", "Without a transcript (1 · 14 s)")
    );
    click(&mut visual, "review-quality-toggle", Role::Button);
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        let waiting = tree.subtree(tree.find("review-list"));
        assert!(!waiting.contains(&tree.find("review-quality-speaker-0")));
        assert_eq!(tree.read(tree.find("review-quality-list")).0, "List");
        assert_eq!(
            tree.read(tree.find("review-quality-speaker-0")).0,
            "ListItem"
        );
        assert_eq!(tree.read(tree.find("review-live-open-0")).0, "Button");
    });
    window
        .update(cx, |view, _, cx| {
            view.rows.clear();
            view.live.clear();
            view.primary_len = 0;
            view.decision_count = 0;
            cx.notify();
        })
        .unwrap();
    let quality_only = rendered(window, cx);
    assert_eq!(
        quality_only.read(quality_only.find("review-status")).1,
        "No speakers to review · 1 voice without a transcript"
    );
}

#[cfg(test)]
#[gpui::test]
fn waiting_keyboard_moves_active_descendant_by_pages_and_enters_name(cx: &mut TestAppContext) {
    let (window, _app, lib, synthetic, _dir) = open_review(cx);
    window
        .update(cx, |view, _, cx| {
            let mut extra = view.rows[0].clone();
            for i in 4..=12 {
                extra.entry.item.speaker_id = sid(i);
                view.rows.push(extra.clone());
                view.primary_len += 1;
            }
            cx.notify();
        })
        .unwrap();
    cx.simulate_window_resize(window.into(), gpui::size(px(960.), px(640.)));
    focus_list(window, cx);
    for (key, ix) in [("pagedown", 5), ("end", 11), ("pageup", 6), ("home", 0)] {
        cx.simulate_keystrokes(window.into(), key);
        cx.run_until_parked();
        let tree = rendered(window, cx);
        assert_eq!(tree.read(tree.find("review-list")).0, "ListBox");
        assert_eq!(
            tree.read(tree.find(&format!("review-row-{ix}"))).0,
            "ListBoxOption"
        );
        window
            .update(cx, |view, window, _| {
                assert_eq!(view.selected, ix);
                assert!(view.focus_handle.is_focused(window));
                let raw: serde_json::Value =
                    serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
                let descendant = raw["active_descendant_focus"].as_str().unwrap();
                assert_eq!(
                    raw["nodes"][descendant]["element_id"],
                    format!("NamedInteger(\"review-row\", {ix})")
                );
                let row = view.row_layout_bounds(ix).unwrap();
                assert!(
                    row.intersects(&view.scroll.bounds()),
                    "{row:?} outside {:?}",
                    view.scroll.bounds()
                );
            })
            .unwrap();
    }
    cx.simulate_keystrokes(window.into(), "enter");
    cx.run_until_parked();
    let tree = rendered(window, cx);
    assert_eq!(
        tree.read(tree.find("review-naming-scope-0")).1,
        "All of Voice 1's lines · BroScribe learns this voice"
    );
    window
        .update(cx, |view, _, _| {
            assert_eq!(view.naming.as_ref().unwrap().key.1, sid(1));
        })
        .unwrap();
    assert_eq!(named(&lib, &synthetic, 1), (Assignment::None, None));
}

#[cfg(test)]
#[gpui::test]
fn review_write_feedback_stays_on_its_row_and_unreadable_decisions_retry(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    use gpui::base::test_support::snapshots;
    let (window, _app, lib, synthetic, _dir) = open_review(cx);
    focus_list(window, cx);
    window
        .update(cx, |view, _, cx| {
            view.saving = Some((view.rows[0].key(), Decision::Dismiss));
            cx.notify();
        })
        .unwrap();
    cx.simulate_keystrokes(window.into(), "n");
    cx.update_window(window.into(), |_, window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("review-status")).1,
            "3 speakers to review"
        );
        assert_eq!(
            tree.read(tree.find("review-saving-0")),
            ("Status", "Saving…")
        );
        assert!(tree.all("review-saving-1").is_empty());
        assert_eq!(
            tree.read(tree.find("review-message")).1,
            "Wait for the current change to finish."
        );
        assert!(
            tree.read(tree.find("review-dismiss-0"))
                .1
                .starts_with("Dismissing…")
        );
        let controls = snapshots(window);
        for id in [
            "review-name-0",
            "review-dismiss-0",
            "review-accept-1",
            "review-reject-1",
        ] {
            let node = controls
                .iter()
                .find(|node| {
                    node.path()
                        .last()
                        .is_some_and(|part| part.to_string() == id)
                })
                .unwrap();
            assert_eq!(node.disabled(), Some(true), "{id}");
        }
    })
    .unwrap();
    window
        .update(cx, |view, _, cx| {
            view.saving = None;
            view.rows[0].fence = None;
            cx.notify();
        })
        .unwrap();
    focus_list(window, cx);
    cx.simulate_keystrokes(window.into(), "enter d");
    assert!(!dismissed_at(&lib, &synthetic, 1));
    let tree = rendered(window, cx);
    assert_eq!(
        tree.read(tree.find("review-unreadable-0")),
        ("Alert", "Can’t read this meeting")
    );
    assert_eq!(
        tree.nodes[tree.find("review-name-0")].description,
        "Can’t read this meeting"
    );
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    click(&mut visual, "review-retry-0", Role::Button);
    window
        .update(&mut visual, |view, _, _| {
            assert!(view.rows[0].fence.is_some())
        })
        .unwrap();
}

#[cfg(test)]
#[gpui::test]
fn dismissed_section_plays_and_restores_with_focus_on_dismissed(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    let (window, app, lib, synthetic, _dir) = open_review_with(cx, with_audio);
    app.update(cx, |state, _| {
        state.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
            60.,
        )));
    });
    focus_list(window, cx);
    cx.simulate_keystrokes(window.into(), "d");
    cx.run_until_parked();
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    crate::ui::kit::dialog_gate::draw(&mut visual);
    visual.update(|window, cx| {
        window.blur(cx);
        window.focus_next(cx);
        window.draw(cx).clear(cx);
    });
    visual.simulate_keystrokes("right");
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert!(tree.all("review-dismissed-list").is_empty());
    });
    visual.simulate_keystrokes("enter");
    visual.simulate_event(gpui::KeyUpEvent {
        keystroke: Keystroke::parse("enter").unwrap(),
    });
    visual.run_until_parked();
    let dismissed = rendered(window, cx);
    assert_eq!(
        dismissed.read(dismissed.find("review-dismissed-list")).0,
        "ListBox"
    );
    let dismissed_nodes = dismissed.subtree(dismissed.find("review-dismissed-list"));
    assert!(
        dismissed_nodes
            .iter()
            .any(|ix| dismissed.read(*ix) == ("Link", "Open meeting · Synthetic sync"))
    );
    assert!(
        dismissed
            .read(dismissed.find("review-dismissed-date-0"))
            .1
            .starts_with("Dismissed ")
    );
    let play = dismissed_nodes
        .into_iter()
        .map(|ix| &dismissed.nodes[ix])
        .find(|node| node.name.starts_with("Play sample") && node.name.contains("Voice 1"))
        .and_then(|node| node.element_id.clone())
        .unwrap();
    click(&mut visual, &play, Role::Button);
    assert!(matches!(
        app.update(&mut visual, |state, _| state.player_mut().unwrap().poll()),
        PlayerState::Playing { .. }
    ));
    click(&mut visual, "review-start-identifying", Role::Button);
    assert!(!matches!(
        app.update(&mut visual, |state, _| state.player_mut().unwrap().poll()),
        PlayerState::Playing { .. }
    ));
    // The first keystroke must play the new voice without another click.
    visual.simulate_keystrokes("space");
    visual.run_until_parked();
    assert_eq!(
        app.update(&mut visual, |state, _| state.player_mut().unwrap().poll()),
        PlayerState::Playing { position_s: 10.0 }
    );
    app.update(&mut visual, |state, cx| {
        state.open_review_tab(ReviewTab::Dismissed, cx)
    });
    visual.run_until_parked();
    click(&mut visual, "review-restore-0", Role::Button);
    assert!(!dismissed_at(&lib, &synthetic, 1));
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("review-dismissed-empty")).1,
            "No dismissed speakers"
        );
        assert_eq!(
            tree.read(tree.find("review-message")).1,
            "Voice 1 in “Synthetic sync” is back in the review queue."
        );
        assert!(tree.all("review-undo").is_empty());
    });
}

#[cfg(test)]
#[gpui::test]
fn review_keyboard_undo_survives_ten_seconds_and_clears_on_leaving(cx: &mut TestAppContext) {
    let (window, app, lib, synthetic, _dir) = open_review(cx);
    focus_list(window, cx);
    cx.simulate_keystrokes(window.into(), "down d");
    cx.run_until_parked();
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(11));
    cx.run_until_parked();
    assert!(dismissed_at(&lib, &synthetic, 2));
    let tree = rendered(window, cx);
    assert!(tree.read(tree.find("review-undo")).1.contains("Voice 2"));
    cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
    let tree = rendered(window, cx);
    assert!(tree.read(tree.find("review-undo")).1.contains("Voix 2"));
    cx.simulate_keystrokes(window.into(), "secondary-z");
    cx.run_until_parked();
    assert!(!dismissed_at(&lib, &synthetic, 2));
    window
        .update(cx, |view, _, _| {
            assert_eq!(view.rows[view.selected].key().1, sid(2))
        })
        .unwrap();
    cx.simulate_keystrokes(window.into(), "d");
    cx.run_until_parked();
    app.update(cx, |state, cx| state.navigate(Route::people(), cx));
    cx.run_until_parked();
    assert!(rendered(window, cx).all("review-undo").is_empty());
}

#[cfg(test)]
#[gpui::test]
fn review_menus_share_visible_commands_and_keep_restore_fenced(cx: &mut TestAppContext) {
    let (window, _, lib, synthetic, _dir) = open_review_with(cx, with_audio);
    cx.update(|cx| {
        let keys = crate::ui::keymap::key_bindings_for(broscribe_platform::HostPlatform::Linux, cx);
        cx.bind_keys(keys);
    });
    focus_list(window, cx);
    cx.simulate_keystrokes(window.into(), "down shift-f10");
    cx.run_until_parked();
    let waiting = rendered(window, cx);
    let items = |tree: &crate::ui::a11y_tree::Tree| {
        tree.nodes
            .iter()
            .filter(|node| node.role == "MenuItem")
            .map(|node| node.name.clone())
            .collect::<Vec<_>>()
    };
    let names = items(&waiting);
    for label in [
        "Accept José Pereira",
        "Reject José Pereira",
        "Name…",
        "Can't tell",
        "Play sample",
        "Open meeting",
    ] {
        assert!(names.iter().any(|name| name == label), "{label}: {names:?}");
    }
    cx.simulate_keystrokes(window.into(), "escape");
    window
        .update(cx, |view, window, _| {
            assert!(view.focus_handle.is_focused(window))
        })
        .unwrap();
    cx.simulate_keystrokes(window.into(), "d");
    cx.run_until_parked();
    assert!(dismissed_at(&lib, &synthetic, 2));
    window
        .update(cx, |view, window, cx| {
            view.select_tab(ReviewTab::Dismissed, cx);
            view.dismissed_focus.focus(window, cx);
        })
        .unwrap();
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    crate::ui::kit::dialog_gate::draw(&mut visual);
    visual.run_until_parked();
    crate::ui::kit::dialog_gate::draw(&mut visual);
    let row = window
        .update(&mut visual, |view, _, _| {
            view.row_layout_bounds(0).expect("first dismissed row")
        })
        .unwrap();
    visual.simulate_mouse_down(
        row.origin + gpui::point(px(10.), px(10.)),
        gpui::MouseButton::Right,
        gpui::Modifiers::none(),
    );
    let names = items(&rendered(window, cx));
    assert_eq!(names.len(), 3, "{names:?}");
    assert!(names.iter().any(|name| name == "Play sample"));
    assert!(names.iter().any(|name| name == "Restore"));
    assert!(names.iter().any(|name| name == "Open meeting"));
    // A menu surviving a refresh must keep the original fingerprint.
    window
        .update(cx, |view, _, cx| {
            view.dismissed[0].fence = None;
            cx.notify();
        })
        .unwrap();
    cx.simulate_keystrokes(window.into(), "enter");
    cx.run_until_parked();
    assert!(dismissed_at(&lib, &synthetic, 2));
    let message = rendered(window, cx);
    assert!(
        message
            .read(message.find("review-message"))
            .1
            .contains("speaker changed")
    );
}

#[cfg(test)]
#[gpui::test]
fn shell_review_link_and_edit_undo_keep_the_row_and_history(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};

    let dir = tempfile::tempdir().unwrap();
    let (state, lib, synthetic) = fixtures::state(cx, dir.path());
    lib.write(|tx| {
        let mut meeting = tx.library().load_meeting(&synthetic.meeting)?;
        meeting.title = Some("Synthetic: sync".into());
        tx.save_meeting(&meeting)?;
        Index::rebuild(tx)?;
        Ok(())
    })
    .unwrap();
    let main = cx.update(|cx| {
        crate::ui::theme::init(cx);
        crate::menu::install_app_menu(Some(&state), |_, _| {}, cx);
        crate::ui::open_main_window(
            &state,
            &crate::views::setup::SetupDeps {
                mic: Arc::new(FakeMicCapture::new(16_000)),
                system: Arc::new(FakeSystemInfo::default()),
            },
            cx,
        )
        .unwrap()
    });
    state.update(cx, |state, cx| state.navigate(Route::Review, cx));
    cx.run_until_parked();
    let mut visual = gpui::VisualTestContext::from_window(main.into(), cx);
    visual.update(|window, _| window.activate_window());
    visual.simulate_resize(gpui::size(px(1100.), px(760.)));
    crate::ui::kit::dialog_gate::draw(&mut visual);
    visual.simulate_keystrokes("down d");
    visual.run_until_parked();
    assert!(dismissed_at(&lib, &synthetic, 2));
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(
            tree.read(tree.find("review-message")),
            ("Status", "Voice 2 in “Synthetic: sync”: dismissed.")
        );
        let menu = cx
            .get_menus()
            .unwrap()
            .into_iter()
            .find(|menu| menu.name == "Edit")
            .unwrap();
        let action = menu
            .items
            .into_iter()
            .find_map(|item| match item {
                gpui::OwnedMenuItem::Action {
                    name,
                    action,
                    disabled: false,
                    ..
                } if name == "Undo Can’t Tell" => Some(action),
                _ => None,
            })
            .expect("the active review publishes Edit › Undo Can’t Tell");
        window.dispatch_action(action, cx);
    });
    visual.run_until_parked();
    assert!(!dismissed_at(&lib, &synthetic, 2));
    click(&mut visual, "review-open-1", Role::Link);
    assert_eq!(
        state.read_with(&visual, |state, _| state.route().clone()),
        Route::meeting(synthetic.meeting.clone())
    );
    visual.update(|window, cx| window.dispatch_action(Box::new(crate::menu::NavigateBack), cx));
    visual.run_until_parked();
    assert!(state.read_with(&visual, |state, _| *state.route() == Route::Review));
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        let raw: serde_json::Value =
            serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
        let selected = raw["active_descendant_focus"].as_str().unwrap();
        assert_eq!(
            raw["nodes"][selected]["element_id"],
            "NamedInteger(\"review-row\", 1)"
        );
        assert_eq!(tree.read(tree.find("review-open-1")).0, "Link");
    });

    // Back from the source meeting must restore the Dismissed list and
    // selected speaker, even though the sidebar opens Identify by default.
    visual.simulate_keystrokes("d");
    visual.run_until_parked();
    click(&mut visual, "tab-1", Role::Tab);
    click(&mut visual, "review-open-0", Role::Link);
    assert!(state.read_with(&visual, |state, _| state.route()
        == &Route::meeting(synthetic.meeting.clone())));
    visual.update(|window, cx| window.dispatch_action(Box::new(crate::menu::NavigateBack), cx));
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.find("review-dismissed-list");
        assert!(
            tree.read(tree.find("review-dismissed-0"))
                .1
                .starts_with("Voice 2 ")
        );
        assert!(tree.all("review-list").is_empty());
    });
}

#[gpui::test]
fn review_identity_buttons_undo_and_redo_an_accepted_name(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;
    let (window, _app, lib, s, _dir) = open_review(cx);
    let before = named(&lib, &s, 2);
    window
        .update(cx, |view, window, cx| {
            view.select(1, cx);
            view.accept_selected(window, cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        named(&lib, &s, 2),
        (Assignment::Confirmed, Some(s.jose.clone()))
    );

    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    click(&mut visual, "review-identity-undo", Role::Button);
    assert_eq!(named(&lib, &s, 2), before);
    click(&mut visual, "review-identity-redo", Role::Button);
    assert_eq!(named(&lib, &s, 2), (Assignment::Confirmed, Some(s.jose)));
}

fn open_double_check_review(
    cx: &mut TestAppContext,
) -> (
    WindowHandle<ReviewView>,
    Library,
    fixtures::Synthetic,
    tempfile::TempDir,
) {
    use broscribe_core::schema::{
        Centroid, Meeting, ProcessingStatus, Source, Speaker, Strength, Voiceprint, VoiceprintKind,
        VoiceprintSource, encode_vector, now,
    };

    let model = broscribe_core::config::Config::default()
        .profile
        .speaker_embedding;
    let m_outlier_1 = MeetingId::parse("m-000101").unwrap();
    let m_outlier_2 = MeetingId::parse("m-000102").unwrap();
    let (window, _app, lib, s, dir) = open_review_with(cx, |lib, s| {
        let seed_confirmed = |id_str: &str, title: &str, person: &PersonId, voice: [f32; 2]| {
            let id = MeetingId::parse(id_str).unwrap();
            let mut m = Meeting::new(
                id.clone(),
                Source::Import,
                chrono::DateTime::parse_from_rfc3339("2026-11-01T10:00:00Z").unwrap(),
            );
            m.title = Some(title.into());
            m.processing.status = ProcessingStatus::Done;
            let mut sp = Speaker::new(sid(1), "t0");
            sp.talk_s = 6.0;
            sp.centroid = Some(Centroid::new(&model, &voice, 2));
            m.speakers.push(sp);
            ops::with_index(lib, |tx, index| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                ops::name_speaker(tx, index, &id, sid(1), person.as_str(), vec![], &model)?;
                Ok(())
            })
            .unwrap();
        };
        // Three consistent recordings of Ana ([0, 1]) and two of José ([1, 0]).
        seed_confirmed("m-000111", "Ana ref one", &s.ana, [0.0, 1.0]);
        seed_confirmed("m-000112", "Ana ref two", &s.ana, [0.0, 1.0]);
        seed_confirmed("m-000113", "Ana ref three", &s.ana, [0.0, 1.0]);
        seed_confirmed("m-000121", "Jose ref one", &s.jose, [1.0, 0.0]);
        seed_confirmed("m-000122", "Jose ref two", &s.jose, [1.0, 0.0]);
        // Two mis-confirmed meetings on Ana that sound exactly like José.
        seed_confirmed(m_outlier_1.as_str(), "Wrong sync one", &s.ana, [1.0, 0.0]);
        seed_confirmed(m_outlier_2.as_str(), "Wrong sync two", &s.ana, [1.0, 0.0]);
        // Plus one standalone outlier enrollment sample on Ana.
        lib.write(|tx| {
            tx.upsert_voiceprints(
                &s.ana,
                vec![Voiceprint {
                    id: "vp-bad-enroll".into(),
                    model: model.clone(),
                    dim: 2,
                    vector_b64: encode_vector(&[1.0, 0.0]),
                    source: VoiceprintSource {
                        kind: VoiceprintKind::Enrollment,
                        meeting_id: None,
                        sha256: Some("aa".repeat(32)),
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
    });
    (window, lib, s, dir)
}

#[gpui::test]
fn double_check_picker_relabels_the_target_without_losing_the_query(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;

    let (window, _lib, s, _dir) = open_double_check_review(cx);
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(px(1280.), px(1800.)));
    click(
        &mut visual,
        &format!("identity-check-toggle/{}", s.ana),
        Role::Button,
    );
    window
        .update(&mut visual, |view, _, cx| {
            let state = view.state.clone();
            view.playback.toggle(
                SharedString::from("identity-check/m-000101/S1/reference"),
                crate::views::people::Clip {
                    source: broscribe_core::ops::ClipSource::Meeting {
                        meeting_id: MeetingId::parse("m-000101").unwrap(),
                        sha256: None,
                    },
                    start_s: 0.0,
                    end_s: 2.0,
                },
                &state,
                cx,
                |this| &mut this.playback,
            );
        })
        .unwrap();
    visual.run_until_parked();
    assert!(
        window
            .read_with(&visual, |view, _| view.playback.active().is_some())
            .unwrap()
    );
    click(&mut visual, "identity-check/m-000101/S1/name", Role::Button);
    visual.run_until_parked();
    assert!(
        window
            .read_with(&visual, |view, _| view.playback.active().is_none())
            .unwrap(),
        "opening the name picker must stop the previous comparison"
    );
    let picker = window
        .read_with(&visual, |view, _| {
            view.check_naming.as_ref().unwrap().picker.clone()
        })
        .unwrap();
    visual.update(|window, cx| {
        picker.update(cx, |picker, cx| picker.set_query("Pereira", window, cx));
    });
    for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
        visual.update(|_, cx| i18n::apply_locale(locale, cx));
        visual.run_until_parked();
        let expected = visual.update(|_, cx| voice_in(sid(1), Some("Wrong sync one"), cx));
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        for id in ["identity-check-naming/m-000101/S1/voice", "person-picker"] {
            assert!(
                tree.nodes.iter().any(|node| {
                    node.element_id.as_deref() == Some(id) && node.name == expected
                })
            );
        }
        picker.read_with(&visual, |picker, _| {
            assert!(picker.query() == "Pereira");
            assert!(picker.candidates().any(|p| p.id == s.jose));
        });
    }

    // Both profiles have the same saved name. Keep the chosen person's
    // identifier when the picker closes and the history changes language.
    visual.update(|window, cx| {
        picker.update(cx, |picker, cx| {
            picker.set_query("Ana Silva", window, cx);
            let ix = picker
                .candidates()
                .position(|p| p.id == s.ana_other)
                .unwrap();
            picker.pick(ix, cx);
        });
    });
    visual.run_until_parked();
    visual.update(|_, cx| i18n::apply_locale(Locale::PtBr, cx));
    visual.run_until_parked();
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    let expected = profile_name_in(Locale::PtBr, &s.ana_other, "Ana Silva");
    for id in ["review-message", "review-history-decision-0"] {
        assert!(tree.read(tree.find(id)).1.contains(&expected), "{id}");
    }
}

#[gpui::test]
fn double_check_history_relabels_the_saved_name_and_undone_decision(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;

    let (window, _lib, s, _dir) = open_double_check_review(cx);
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(px(1280.), px(1800.)));
    click(
        &mut visual,
        &format!("identity-check-toggle/{}", s.ana),
        Role::Button,
    );
    click(
        &mut visual,
        "identity-check/m-000101/S1/change-closer",
        Role::Button,
    );
    for (locale, undone) in [(Locale::PtBr, false), (Locale::FrFr, true)] {
        if undone {
            click(&mut visual, "review-identity-undo", Role::Button);
        }
        visual.update(|_, cx| i18n::apply_locale(locale, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let label = voice_in(sid(1), Some("Wrong sync one"), cx);
            let outcome = i18n::fmt(
                Key::ReviewNewName,
                &[("label", &label), ("person", "José Pereira")],
                cx,
            );
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let expected = if undone {
                i18n::fmt(Key::ReviewUndone, &[("outcome", &outcome)], cx)
            } else {
                assert!(tree.nodes.iter().any(|node| {
                    node.element_id.as_deref() == Some("review-message") && node.name == outcome
                }));
                outcome
            };
            assert!(tree.nodes.iter().any(|node| {
                node.element_id.as_deref() == Some("review-history-decision-0")
                    && node.name == expected
            }));
        });
    }
}

#[gpui::test]
fn double_check_distinguishes_namesakes_in_headings_and_actions(cx: &mut TestAppContext) {
    let (window, _lib, s, _dir) = open_double_check_review(cx);
    let ids = [s.ana, s.ana_other];
    let name = "Synthetic contact";
    window
        .update(cx, |view, _, cx| {
            let checks = view.identity_checks.as_mut().unwrap().as_mut().unwrap();
            checks.groups = ids
                .iter()
                .map(|id| ops::IdentityCheckGroup {
                    person_id: id.clone(),
                    person_name: name.into(),
                    meeting_count: 1,
                    alert_indices: vec![],
                    sample_outlier_indices: vec![],
                })
                .collect();
            cx.notify();
        })
        .unwrap();
    let tree = rendered(window, cx);
    for id in ids {
        let label = profile_name_in(Locale::EnUs, &id, name);
        for part in ["toggle", "person"] {
            let node = tree.find(&format!("identity-check-{part}/{id}"));
            assert!(tree.read(node).1.contains(&label));
        }
    }
}

#[gpui::test]
fn double_check_distinguishes_a_contact_named_like_the_translated_self(cx: &mut TestAppContext) {
    let (window, _lib, s, _dir) = open_double_check_review(cx);
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(px(1280.), px(1800.)));
    window
        .update(&mut visual, |view, _, cx| {
            view.open_identity_check = Some(s.ana.clone());
            let checks = view.identity_checks.as_mut().unwrap().as_mut().unwrap();
            let group = checks
                .groups
                .iter_mut()
                .find(|g| g.person_id == s.ana)
                .unwrap();
            group.person_name = "Moi".into();
            checks.groups.push(ops::IdentityCheckGroup {
                person_id: s.me.clone(),
                person_name: "Me".into(),
                meeting_count: 1,
                alert_indices: vec![],
                sample_outlier_indices: vec![],
            });
            let check = checks
                .alerts
                .iter_mut()
                .find(|check| check.decision.meeting_id.as_str() == "m-000101")
                .unwrap();
            check.person_name = "Moi".into();
            let closer = check.closer_person.as_mut().unwrap();
            closer.person_id = s.me.clone();
            closer.person_name = "Me".into();
            cx.notify();
        })
        .unwrap();
    for locale in [Locale::FrFr, Locale::EnUs] {
        visual.update(|_, cx| i18n::apply_locale(locale, cx));
        visual.run_until_parked();
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        for (person, name, parts) in [
            (&s.ana, "Moi", &["not-person"][..]),
            (
                &s.me,
                i18n::t_in(locale, Key::PeopleListMe),
                &["change-closer", "closer"][..],
            ),
        ] {
            let expected = if locale == Locale::FrFr {
                profile_name_in(locale, person, name)
            } else {
                name.to_owned()
            };
            let check_label = |id: String| {
                assert!(
                    tree.nodes.iter().any(|node| {
                        node.element_id.as_deref() == Some(id.as_str())
                            && node.name.contains(&expected)
                    }),
                    "{id} ({})",
                    locale.tag()
                );
            };
            check_label(format!("identity-check-toggle/{person}"));
            for part in parts {
                check_label(format!("identity-check/m-000101/S1/{part}"));
            }
        }
    }
    crate::ui::kit::dialog_gate::click(
        &mut visual,
        "identity-check/m-000101/S1/change-closer",
        Role::Button,
    );
    for locale in [Locale::FrFr, Locale::EnUs] {
        visual.update(|_, cx| i18n::apply_locale(locale, cx));
        visual.run_until_parked();
        let person = if locale == Locale::FrFr {
            profile_name_in(locale, &s.me, "Moi")
        } else {
            "Me".to_owned()
        };
        let label = voice_label_in(sid(1), Some("Wrong sync one"), locale);
        let expected = i18n::fmt_in(
            locale,
            Key::ReviewNewName,
            &[("label", &label), ("person", &person)],
        );
        let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
        for id in ["review-message", "review-history-decision-0"] {
            assert!(
                tree.nodes.iter().any(|node| {
                    node.element_id.as_deref() == Some(id) && node.name == expected
                }),
                "{id} ({})",
                locale.tag()
            );
        }
    }
}

#[gpui::test]
fn to_double_check_supports_change_to_closer_unconfirm_keep_reopen_and_outlier_removal(
    cx: &mut TestAppContext,
) {
    use crate::ui::kit::dialog_gate::click;

    let (window, lib, s, _dir) = open_double_check_review(cx);
    let m_outlier_1 = MeetingId::parse("m-000101").unwrap();
    let m_outlier_2 = MeetingId::parse("m-000102").unwrap();

    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(1280.0.into(), 1200.0.into()));
    visual.run_until_parked();

    click(&mut visual, "review-dismiss-0", Role::Button);
    visual
        .update(crate::ui::a11y_tree::draw_and_read)
        .find("review-undo");
    let toggle_id = format!("identity-check-toggle/{}", s.ana);
    click(&mut visual, &toggle_id, Role::Button);
    visual.run_until_parked();

    // Closer person line renders for the mis-confirmed meeting.
    let closer_id = format!("identity-check/{m_outlier_1}/S1/closer");
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        let text = tree.read(tree.find(&closer_id)).1;
        assert!(
            text.contains("José Pereira") && text.contains("voice 1.00"),
            "{text}"
        );
    });

    // 1. One-click "Change to José Pereira" + Undo + Redo.
    let change_id = format!("identity-check/{m_outlier_1}/S1/change-closer");
    click(&mut visual, &change_id, Role::Button);
    visual.run_until_parked();
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    assert!(tree.all("review-undo").is_empty());
    assert_eq!(
        lib.load_meeting(&m_outlier_1)
            .unwrap()
            .speaker(sid(1))
            .unwrap()
            .person_id
            .as_ref(),
        Some(&s.jose)
    );
    click(&mut visual, "review-identity-undo", Role::Button);
    visual.run_until_parked();
    assert_eq!(
        lib.load_meeting(&m_outlier_1)
            .unwrap()
            .speaker(sid(1))
            .unwrap()
            .person_id
            .as_ref(),
        Some(&s.ana)
    );
    click(&mut visual, "review-identity-redo", Role::Button);
    visual.run_until_parked();
    assert_eq!(
        lib.load_meeting(&m_outlier_1)
            .unwrap()
            .speaker(sid(1))
            .unwrap()
            .person_id
            .as_ref(),
        Some(&s.jose)
    );

    // 2. Keep identification on m_outlier_2, Undo brings it back, Keep again, then Reopen from kept disclosure.
    let keep_id = format!("identity-check/{m_outlier_2}/S1/keep");
    click(&mut visual, &keep_id, Role::Button);
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert!(tree.all(&keep_id).is_empty());
        tree.find("identity-checks-kept-toggle");
    });
    click(&mut visual, "review-identity-undo", Role::Button);
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.find(&keep_id);
    });
    click(&mut visual, &keep_id, Role::Button);
    visual.run_until_parked();
    click(&mut visual, "identity-checks-kept-toggle", Role::Button);
    visual.run_until_parked();

    // Playing a kept clip and collapsing the kept disclosure must stop playback.
    let kept_ref_key = format!("identity-check/kept/{m_outlier_2}/S1/reference");
    window
        .update(&mut visual, |view, _, cx| {
            let state = view.state.clone();
            view.playback.toggle(
                SharedString::from(kept_ref_key.clone()),
                crate::views::people::Clip {
                    source: broscribe_core::ops::ClipSource::Meeting {
                        meeting_id: m_outlier_2.clone(),
                        sha256: None,
                    },
                    start_s: 0.0,
                    end_s: 2.0,
                },
                &state,
                cx,
                |this| &mut this.playback,
            );
        })
        .unwrap();
    visual.run_until_parked();
    assert!(
        window
            .read_with(&visual, |view, _| view.playback.active().is_some())
            .unwrap()
    );
    click(&mut visual, "identity-checks-kept-toggle", Role::Button);
    visual.run_until_parked();
    assert!(
        window
            .read_with(&visual, |view, _| view.playback.active().is_none())
            .unwrap(),
        "collapsing kept disclosure must stop kept sample playback"
    );

    // Reopen kept disclosure and reopen the kept check.
    click(&mut visual, "identity-checks-kept-toggle", Role::Button);
    visual.run_until_parked();
    let reopen_id = format!("identity-check/kept/{m_outlier_2}/S1/reopen");
    click(&mut visual, &reopen_id, Role::Button);
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.find(&keep_id);
    });

    // 3. "Not Ana" unconfirms m_outlier_2 S1, drops its sample, and records Ana in rejected_person_ids.
    let not_person_id = format!("identity-check/{m_outlier_2}/S1/not-person");
    click(&mut visual, &not_person_id, Role::Button);
    visual.run_until_parked();
    let unconfirmed = lib.load_meeting(&m_outlier_2).unwrap();
    let sp = unconfirmed.speaker(sid(1)).unwrap();
    assert_ne!(sp.assignment, Assignment::Confirmed);
    assert!(sp.rejected_person_ids.contains(&s.ana));

    // 4. Standalone outlier enrollment sample satisfies WCAG 2.5.3, can be kept
    // (with Undo and Reopen), and can be removed (with Undo).
    let keep_sample_id = format!("identity-check/sample/{}/vp-bad-enroll/keep", s.ana);
    let remove_sample_id = format!("identity-check/sample/{}/vp-bad-enroll/remove", s.ana);
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.assert_button_label(&keep_sample_id, "Keep sample");
        tree.assert_button_label(&remove_sample_id, "Remove sample");
    });
    click(&mut visual, &keep_sample_id, Role::Button);
    visual.run_until_parked();
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert!(tree.all(&keep_sample_id).is_empty());
        tree.find("identity-checks-kept-toggle");
    });
    // Kept disclosure lets the user reopen a kept sample outlier.
    let reopen_sample_id = format!("identity-check/kept-sample/{}/vp-bad-enroll/reopen", s.ana);
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        tree.assert_button_label(&reopen_sample_id, "Reopen check");
    });
    click(&mut visual, &reopen_sample_id, Role::Button);
    visual.run_until_parked();
    // Reopen group to access the restored sample outlier again.
    let toggle_group = format!("identity-check-toggle/{}", s.ana);
    if window
        .read_with(&visual, |view, _| {
            view.open_identity_check.as_ref() != Some(&s.ana)
        })
        .unwrap()
    {
        click(&mut visual, &toggle_group, Role::Button);
        visual.run_until_parked();
    }

    click(&mut visual, &remove_sample_id, Role::Button);
    visual.run_until_parked();
    assert!(
        !lib.load_voiceprints(&s.ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-bad-enroll")
    );
    click(&mut visual, "review-identity-undo", Role::Button);
    visual.run_until_parked();
    assert!(
        lib.load_voiceprints(&s.ana)
            .unwrap()
            .embeddings
            .iter()
            .any(|e| e.id == "vp-bad-enroll")
    );
}

#[gpui::test]
fn review_stale_double_check_refuses_newly_grouped_speaker(cx: &mut TestAppContext) {
    use broscribe_core::schema::{
        Centroid, GroupOrigin, Meeting, ProcessingStatus, Source, Speaker,
    };

    let model = broscribe_core::config::Config::default()
        .profile
        .speaker_embedding;
    let m_target = MeetingId::parse("m-009210").unwrap();
    let (window, app, lib, s, _dir) = open_review_with(cx, |lib, s| {
        for n in 1..=3 {
            let id = MeetingId::parse(&format!("m-00920{n}")).unwrap();
            let mut m = Meeting::new(
                id.clone(),
                Source::Import,
                chrono::DateTime::parse_from_rfc3339("2026-11-01T10:00:00Z").unwrap(),
            );
            m.title = Some(format!("Ref {n}"));
            m.processing.status = ProcessingStatus::Done;
            let mut sp = Speaker::new(sid(1), "t0");
            sp.talk_s = 6.0;
            sp.centroid = Some(Centroid::new(&model, &[1.0, 0.0], 2));
            m.speakers.push(sp);
            ops::with_index(lib, |tx, index| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)?;
                ops::name_speaker(tx, index, &id, sid(1), s.ana.as_str(), vec![], &model)?;
                Ok(())
            })
            .unwrap();
        }
        let mut target = Meeting::new(
            m_target.clone(),
            Source::Import,
            chrono::DateTime::parse_from_rfc3339("2026-11-02T10:00:00Z").unwrap(),
        );
        target.title = Some("Group Race".into());
        target.processing.status = ProcessingStatus::Done;
        let mut sp1 = Speaker::new(sid(1), "t0");
        sp1.talk_s = 5.0;
        sp1.centroid = Some(Centroid::new(&model, &[0.0, 1.0], 2));
        let mut sp2 = Speaker::new(sid(2), "t0");
        sp2.talk_s = 8.0;
        sp2.centroid = Some(Centroid::new(&model, &[1.0, 0.0], 2));
        target.speakers.push(sp1);
        target.speakers.push(sp2);
        ops::with_index(lib, |tx, index| {
            tx.create_meeting_dir(&target)?;
            tx.save_meeting(&target)?;
            ops::name_speaker(tx, index, &m_target, sid(1), s.ana.as_str(), vec![], &model)?;
            ops::name_speaker(tx, index, &m_target, sid(2), s.ana.as_str(), vec![], &model)?;
            Ok(())
        })
        .unwrap();
    });
    let visual = gpui::VisualTestContext::from_window(window.into(), cx);
    let cli = app.read_with(&visual, |state, _| state.cli().clone());

    let cfg = broscribe_core::config::Config::default();
    let alerts = ops::identity_checks(&lib, Some(&s.ana), &cfg)
        .unwrap()
        .alerts;
    let alert = alerts
        .into_iter()
        .find(|a| a.decision.meeting_id == m_target && a.decision.speaker_id == sid(1))
        .expect("S1 alert before grouping");
    let stale_fence = alert.speaker_fence.clone();

    // Another window now groups S1 under S2 (also confirmed as Ana) without changing speaker_namespace.
    ops::with_index(&lib, |tx, index| {
        ops::group_speakers(
            tx,
            index,
            &m_target,
            sid(2),
            &[sid(1)],
            GroupOrigin::User,
            &stale_fence,
            &model,
            None,
        )
    })
    .unwrap();

    // Both stale rename and stale unconfirm must refuse with speakers_regrouped and touch neither S1 nor S2.
    let unconfirm_err = crate::views::meeting::unconfirm_with_history(
        &lib,
        &m_target,
        sid(1),
        &s.ana,
        &stale_fence,
        &model,
        None,
        &cli,
    )
    .err()
    .expect("stale unconfirm must fail after regrouping");
    assert_eq!(unconfirm_err.code(), "speakers_regrouped");

    let rename_err = crate::views::meeting::rename_confirmed_with_history(
        &lib,
        &m_target,
        sid(1),
        &s.ana,
        &stale_fence,
        s.jose.as_str(),
        &model,
    )
    .err()
    .expect("stale rename must fail after regrouping");
    assert_eq!(rename_err.code(), "speakers_regrouped");

    let after = lib.load_meeting(&m_target).unwrap();
    assert_eq!(
        after.speaker(sid(2)).unwrap().assignment,
        Assignment::Confirmed
    );
    assert_eq!(
        after.speaker(sid(2)).unwrap().person_id.as_ref(),
        Some(&s.ana)
    );
}

#[gpui::test]
async fn review_surfaces_unreadable_profiles_notice_even_without_alerts(
    cx: &mut gpui::TestAppContext,
) {
    let (window, _app, _lib, _s, _dir) = open_review_with(cx, |lib, _| {
        let corrupt = lib.new_person_id();
        let corrupt_person =
            broscribe_core::schema::Person::new(corrupt.clone(), "Synthetic Corrupt");
        lib.write(|tx| tx.save_person(&corrupt_person)).unwrap();
        std::fs::write(
            lib.person_dir(&corrupt)
                .join(broscribe_core::paths::VOICEPRINTS_JSON),
            "{corrupt",
        )
        .unwrap();
    });
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.run_until_parked();
    assert!(
        window
            .read_with(&visual, |v, _| {
                v.identity_checks
                    .as_ref()
                    .and_then(|r| r.as_ref().ok())
                    .is_some_and(|c| c.unreadable_profiles == 1)
                    && v.has_actionable_identity_checks()
            })
            .unwrap()
    );
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    let notice = tree.find("identity-checks-incomplete-profiles");
    assert_eq!(tree.nodes[notice].name, "1 profile could not be checked");
}

#[gpui::test]
fn stale_check_naming_ends_on_reload_restores_focus_and_blocks_row_menu(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;

    let (window, lib, s, _dir) = open_double_check_review(cx);
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(px(1280.), px(1800.)));
    click(
        &mut visual,
        &format!("identity-check-toggle/{}", s.ana),
        Role::Button,
    );
    click(&mut visual, "identity-check/m-000101/S1/name", Role::Button);
    visual.run_until_parked();

    // While check_naming is open, right-clicking a queue row must not open row_popup.
    window
        .update(&mut visual, |view, win, cx| {
            assert!(view.check_naming.is_some());
            let row_key = view.rows()[0].key();
            view.open_row_menu(row_key, gpui::point(px(20.), px(20.)), win, cx);
            assert!(
                view.row_popup.is_none(),
                "row menu must stay closed while check_naming is active"
            );
        })
        .unwrap();

    // An external change resolves the alert out from under the open picker.
    let m1 = MeetingId::parse("m-000101").unwrap();
    let model = broscribe_core::config::Config::default()
        .profile
        .speaker_embedding;
    ops::with_index(&lib, |tx, index| {
        ops::name_speaker(tx, index, &m1, sid(1), s.jose.as_str(), vec![], &model)?;
        Ok(())
    })
    .unwrap();
    window
        .update(&mut visual, |view, _, cx| view.reload(cx))
        .unwrap();
    visual.run_until_parked();
    let _ = visual.update(crate::ui::a11y_tree::draw_and_read);
    visual.run_until_parked();
    // Linux waits 1 ms for AT-SPI to publish the new tree before restoring focus.
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(1));
    visual.run_until_parked();

    window
        .update(&mut visual, |view, win, cx| {
            assert!(
                view.check_naming.is_none(),
                "stale check_naming session must end after alert disappears"
            );
            assert!(
                view.focus_handle.contains_focused(win, cx),
                "reachable review focus must be restored after stale check_naming closes"
            );
            assert!(view.undo_has_focus(win, cx));
        })
        .unwrap();

    // Kept alerts also reconcile: keep m-000102, open check_naming on it, then
    // alter its fence externally and reload.
    click(&mut visual, "identity-check/m-000102/S1/keep", Role::Button);
    visual.run_until_parked();
    click(&mut visual, "identity-checks-kept-toggle", Role::Button);
    visual.run_until_parked();
    click(
        &mut visual,
        "identity-check/kept/m-000102/S1/name",
        Role::Button,
    );
    visual.run_until_parked();
    assert!(
        window
            .read_with(&visual, |view, _| view.check_naming.is_some())
            .unwrap()
    );
    let m2 = MeetingId::parse("m-000102").unwrap();
    ops::with_index(&lib, |tx, index| {
        let mut meeting = tx.load_meeting(&m2)?;
        meeting.speaker_namespace = "reanalysed-fence".into();
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)
    })
    .unwrap();
    window
        .update(&mut visual, |view, _, cx| view.reload(cx))
        .unwrap();
    visual.run_until_parked();
    let _ = visual.update(crate::ui::a11y_tree::draw_and_read);
    visual.run_until_parked();
    // Linux waits 1 ms for AT-SPI to publish the new tree before restoring focus.
    visual
        .executor()
        .advance_clock(std::time::Duration::from_millis(1));
    visual.run_until_parked();
    window
        .update(&mut visual, |view, win, cx| {
            assert!(
                view.check_naming.is_none(),
                "stale kept check_naming session must end when speaker fence changes"
            );
            assert!(view.focus_handle.contains_focused(win, cx));
        })
        .unwrap();
}

#[gpui::test]
fn stale_previous_frame_check_name_click_does_not_open_picker(cx: &mut TestAppContext) {
    use crate::ui::kit::dialog_gate::click;

    let (window, lib, s, _dir) = open_double_check_review(cx);
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    visual.simulate_resize(gpui::size(px(1280.), px(1800.)));
    click(
        &mut visual,
        &format!("identity-check-toggle/{}", s.ana),
        Role::Button,
    );
    visual.run_until_parked();

    // Locate the Name… button in the currently rendered frame and press mouse
    // down without releasing yet.
    let stale_alert = window
        .read_with(&visual, |view, _| {
            view.identity_checks
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .alerts
                .iter()
                .find(|a| a.decision.meeting_id.as_str() == "m-000101")
                .unwrap()
                .clone()
        })
        .unwrap();
    // Prepare the refreshed snapshot (with m-000101 already renamed away) ahead
    // of time, then run MouseDown -> apply_rows -> MouseUp inside a single
    // window update so no intermediate paint replaces the previous frame's
    // Name… button listener before MouseUp fires.
    let m1 = MeetingId::parse("m-000101").unwrap();
    let model = broscribe_core::config::Config::default()
        .profile
        .speaker_embedding;
    ops::with_index(&lib, |tx, index| {
        ops::name_speaker(tx, index, &m1, sid(1), s.jose.as_str(), vec![], &model)?;
        Ok(())
    })
    .unwrap();
    let refreshed =
        ops::identity_checks(&lib, None, &broscribe_core::config::Config::default()).unwrap();
    assert!(
        !refreshed.alerts.iter().any(|a| a.decision.meeting_id == m1),
        "m-000101 alert should be gone after external rename"
    );

    crate::ui::kit::dialog_gate::draw(&mut visual);
    let button_center = visual.update(|win, _| {
        gpui::base::test_support::snapshots(win)
            .into_iter()
            .find(|n| {
                n.role() == Some(Role::Button)
                    && n.path()
                        .last()
                        .is_some_and(|p| p.to_string() == "identity-check/m-000101/S1/name")
            })
            .expect("Name… button snapshot")
            .bounds()
            .center()
    });
    let review = window.entity(&visual).unwrap();
    visual.update(|win, cx| {
        win.dispatch_event(
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                position: button_center,
                button: gpui::MouseButton::Left,
                modifiers: gpui::Modifiers::none(),
                click_count: 1,
                first_mouse: false,
            }),
            cx,
        );
        review.update(cx, |view, cx| {
            let snapshot = ReviewSnapshot {
                names: ReviewNames::default(),
                rows: Vec::new(),
                decision_count: 0,
                short_preview: None,
                without_transcript: Vec::new(),
                dismissed: Vec::new(),
                identity: identity::Snapshot::default(),
                identity_checks: Some(Ok(refreshed)),
                live: Vec::new(),
                live_evidence: live_conflicts::Evidence::default(),
                latest_live_naming: None,
            };
            view.generation += 1;
            let generation = view.generation;
            assert!(view.apply_rows(generation, Ok(snapshot), cx));
            assert!(view.message().is_none());
        });
        win.dispatch_event(
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                position: button_center,
                button: gpui::MouseButton::Left,
                modifiers: gpui::Modifiers::none(),
                click_count: 1,
            }),
            cx,
        );
    });

    window
        .update(&mut visual, |view, win, cx| {
            assert!(
                view.check_naming.is_none(),
                "stale previous-frame Name… click must not open check_naming"
            );
            assert!(
                view.message().is_some(),
                "previous-frame click listener must fire and report stale selection"
            );
            // Direct invocation with a removed alert must also be refused.
            view.message = None;
            view.start_check_naming(stale_alert, win, cx);
            assert!(
                view.check_naming.is_none(),
                "start_check_naming must reject alerts absent from current checks"
            );
            assert!(view.message().is_some());
        })
        .unwrap();
}

#[gpui::test]
fn virtualized_check_list_shrink_keeps_deep_check_naming_picker_visible(cx: &mut TestAppContext) {
    use broscribe_core::ops::{
        IdentityAlert, IdentityCheckDecision, IdentityCheckGroup, IdentityChecks, SpeakerFence,
    };
    use broscribe_core::schema::{VoiceprintKind, VoiceprintSource};

    let (window, _app, _lib, _s, _dir) = open_review(cx);
    let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
    // Short viewport so a 30-group virtual list cannot draw all groups at once.
    visual.simulate_resize(gpui::size(px(960.), px(480.)));

    let make_checks = |start: usize, count: usize| -> IdentityChecks {
        let mut alerts = Vec::new();
        let mut groups = Vec::new();
        for i in start..(start + count) {
            let person_id = PersonId::parse(&format!("p-{:06x}", i + 1)).unwrap();
            let meeting_id = MeetingId::parse(&format!("m-{:06x}", i + 1)).unwrap();
            let alert_ix = alerts.len();
            alerts.push(IdentityAlert {
                decision: IdentityCheckDecision {
                    meeting_id: meeting_id.clone(),
                    speaker_id: sid(1),
                    person_id: person_id.clone(),
                    revision: format!("rev-{i}"),
                },
                person_name: format!("Synthetic Person {i}"),
                meeting_title: Some(format!("Synthetic Check {i}")),
                speaker_fence: SpeakerFence {
                    speaker_namespace: format!("ns-{i}"),
                    grouping_revision: String::new(),
                },
                group_members: vec![sid(1)],
                talk_s: 8.0,
                score: 0.25,
                similarity_floor: 0.60,
                reference_recordings: 3,
                recordings_below_floor: 3,
                occurrence_sample: None,
                reference_sample: VoiceprintSource {
                    meeting_id: None,
                    kind: VoiceprintKind::Confirmation,
                    sha256: None,
                    start: 0.0,
                    end: 1.0,
                    ranges: Vec::new(),
                    speaker_id: None,
                    speaker_track: None,
                    speaker_namespace: String::new(),
                    line: None,
                },
                reference_clip: None,
                closer_person: None,
            });
            groups.push(IdentityCheckGroup {
                person_id,
                person_name: format!("Synthetic Person {i}"),
                alert_indices: vec![alert_ix],
                sample_outlier_indices: Vec::new(),
                meeting_count: 1,
            });
        }
        IdentityChecks {
            alerts,
            sample_outliers: Vec::new(),
            groups,
            compared: count,
            kept: Vec::new(),
            kept_sample_outliers: Vec::new(),
            unreadable_meetings: 0,
            unreadable_profiles: 0,
        }
    };

    let apply_checks = |visual: &mut gpui::VisualTestContext, checks: IdentityChecks| {
        window
            .update(visual, |view, _, cx| {
                let snapshot = ReviewSnapshot {
                    names: ReviewNames::default(),
                    rows: Vec::new(),
                    decision_count: 0,
                    short_preview: None,
                    without_transcript: Vec::new(),
                    dismissed: Vec::new(),
                    identity: identity::Snapshot::default(),
                    identity_checks: Some(Ok(checks)),
                    live: Vec::new(),
                    live_evidence: live_conflicts::Evidence::default(),
                    latest_live_naming: None,
                };
                view.generation += 1;
                let generation = view.generation;
                assert!(view.apply_rows(generation, Ok(snapshot), cx));
            })
            .unwrap();
        visual.run_until_parked();
    };

    // Load 30 groups, jump to the last group (index 29), expand it and open Name….
    apply_checks(&mut visual, make_checks(0, 30));
    let last_person = PersonId::parse(&format!("p-{:06x}", 30)).unwrap();
    let last_meeting = format!("m-{:06x}", 30);
    window
        .update(&mut visual, |view, _, cx| {
            view.open_identity_check = Some(last_person.clone());
            view.check_list.reset(30);
            view.check_list.scroll_to(gpui::ListOffset {
                item_ix: 29,
                offset_in_item: px(0.),
            });
            cx.notify();
        })
        .unwrap();
    visual.run_until_parked();
    let _ = visual.update(crate::ui::a11y_tree::draw_and_read);
    crate::ui::kit::dialog_gate::click(
        &mut visual,
        &format!("identity-check/{last_meeting}/S1/name"),
        Role::Button,
    );
    visual.run_until_parked();
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    tree.find("person-picker");
    let scroll_before = window
        .read_with(&visual, |view, _| {
            assert!(view.check_naming.is_some());
            view.check_list.logical_scroll_top()
        })
        .unwrap();

    // 1. An ordinary unchanged refresh keeps the picker open and scroll intact.
    apply_checks(&mut visual, make_checks(0, 30));
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    tree.find("person-picker");
    window
        .read_with(&visual, |view, _| {
            assert!(view.check_naming.is_some());
            assert_eq!(view.check_list.logical_scroll_top(), scroll_before);
        })
        .unwrap();

    // 2. Removing the first group shrinks the virtualized list from 30 to 29
    // and shifts the open group from index 29 to index 28. The picker must
    // remain rendered and active at its new index (never orphaned invisibly).
    apply_checks(&mut visual, make_checks(1, 29));
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    tree.find("person-picker");
    window
        .read_with(&visual, |view, _| {
            assert!(view.check_naming.is_some());
            assert_eq!(view.check_list.item_count(), 29);
        })
        .unwrap();

    // Escape closes the still-reachable picker cleanly and unblocks Review.
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    window
        .read_with(&visual, |view, _| {
            assert!(view.check_naming.is_none());
        })
        .unwrap();
}
