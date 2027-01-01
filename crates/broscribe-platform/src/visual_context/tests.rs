use super::*;
use crate::fakes::FakeLocalTextReader;
use Method::{Accessibility, LocalOcr};

#[test]
fn projection_keeps_exact_pixel_edges_and_rejects_uncertain_geometry() {
    let mut target = selection(&Arc::new(())).target;
    let window = AxRect {
        x: -420.0,
        y: 30.0,
        width: 400.0,
        height: 300.0,
    };
    target.region = Some(Region {
        x: 201,
        y: 1,
        width: 599,
        height: 599,
    });
    let crop = target.area().unwrap();
    assert!(crop.project(window, 1).is_none());
    let area = crop.project(window, 2).unwrap();
    assert_eq!(
        area,
        AxRect {
            x: -319.5,
            y: 30.5,
            width: 299.5,
            height: 299.5
        }
    );
    let adjacent = AxRect {
        width: 100.5,
        ..window
    };
    assert!(area.disjoint(adjacent));
    assert!(!area.disjoint(AxRect {
        width: 101.0,
        ..adjacent
    }));
    assert!(!area.disjoint(AxRect {
        y: f64::NAN,
        ..adjacent
    }));
    assert!(
        !AxRect {
            height: 299.5,
            ..window
        }
        .contains_rect(area)
    );
    target.region = None;
    let whole = target.area().unwrap().project(window, 2).unwrap();
    assert_eq!(whole, window);
    assert!(!whole.disjoint(adjacent));
}

fn selection(owner: &Arc<()>) -> Scope {
    Scope {
        purpose: Purpose::Meeting,
        allow_local_ocr: true,
        profile: "test".into(),
        session: SessionId::new(
            Arc::downgrade(owner),
            DictationRead::default(),
            Some((Instant::now(), Duration::from_secs(10))),
            Arc::downgrade(owner),
            || true,
        ),
        target: Target {
            app_id: "Example.Slides".into(),
            pid: 7,
            window_id: 11,
            editor: None,
            incarnation: 1,
            width: 800,
            height: 600,
            region: Some(Region {
                x: 200,
                y: 0,
                width: 600,
                height: 600,
            }),
        },
    }
}

struct Windows {
    row: WindowCandidate,
    area: Option<DocumentArea>,
    clear_checks: Mutex<usize>,
}

impl WindowInspector for Windows {
    fn windows(&self) -> crate::Result<Vec<crate::WindowInfo>> {
        panic!("no titles")
    }

    fn document_windows(&self) -> crate::Result<Vec<WindowCandidate>> {
        Ok(vec![self.row.clone()])
    }

    fn document_area_clear(&self, row: &WindowCandidate, area: DocumentArea) -> bool {
        assert!(row == &self.row && Some(area) == self.area);
        let mut left = self.clear_checks.lock().unwrap();
        if *left == 0 {
            return false;
        }
        *left -= 1;
        true
    }
}

fn probe(scope: &Scope) -> Arc<DocumentProbe> {
    clear_for(scope, usize::MAX)
}

fn clear_for(scope: &Scope, checks: usize) -> Arc<DocumentProbe> {
    let mut target = scope.target.clone();
    target.region = None;
    let row = WindowCandidate {
        app_id: target.app_id.clone(),
        pid: target.pid,
        window_id: target.window_id,
    };
    let windows = Windows {
        row: row.clone(),
        area: scope.target.area(),
        clear_checks: Mutex::new(checks),
    };
    DocumentProbe::new(
        row,
        Arc::new(windows),
        Box::new(move |_, _| Some(target.clone())),
        Box::new(|current| current()),
    )
}

fn live(scope: &Scope) -> Live<'_> {
    static ENABLED: VisualContextRequests = VisualContextRequests {
        dictation: true,
        meetings: true,
        excluded_apps: BTreeSet::new(),
    };
    Live {
        current: Some(scope),
        indicator: Some(scope),
        requests: &ENABLED,
        accessibility_permission: true,
        local_ocr_permission: scope.allow_local_ocr,
        excluded: false,
        paused: false,
    }
}

fn visible(request: &Request, _: Method) -> Option<Observation> {
    Some(Observation {
        target: request.scope().target.clone(),
        range_changed: false,
        unobscured: true,
        permitted: true,
        isolated: true,
        protected: false,
    })
}

fn expect_preview(reader: &mut ContextReader, scope: &Scope, expected: Option<(Method, &str)>) {
    let end = Instant::now() + MAX_AGE;
    loop {
        let actual = match reader.preview(live(scope)) {
            Preview::Pending => {
                assert!(Instant::now() < end);
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            Preview::Slide(method, slide) if scope.purpose == Purpose::Meeting => {
                Some((method, slide.cues.title.as_deref().unwrap()))
            }
            Preview::Terms(method, [term]) if scope.purpose == Purpose::Dictation => {
                Some((method, term.as_str()))
            }
            Preview::Terms(..) | Preview::Slide(..) => panic!("unexpected preview for purpose"),
            Preview::Inactive => None,
            Preview::Empty => panic!("unexpected empty preview"),
        };
        assert_eq!(actual, expected);
        return;
    }
}

#[test]
fn fresh_consent_requires_an_exact_live_selection_and_indicator() {
    let owner = Arc::new(());
    let scope = selection(&owner);
    let other = Arc::new(());
    let changed = Scope {
        session: SessionId::new(
            Arc::downgrade(&other),
            DictationRead::default(),
            Some((Instant::now(), Duration::from_secs(10))),
            Arc::downgrade(&owner),
            || true,
        ),
        ..scope.clone()
    };
    let allowed = live(&scope);
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: visible,
        read: |_: &Request, _| Some("slide".into()),
    })
    .unwrap();
    assert!(matches!(reader.preview(allowed), Preview::Inactive));
    for denied in [
        Live {
            current: None,
            ..allowed
        },
        Live {
            current: Some(&changed),
            ..allowed
        },
        Live {
            indicator: None,
            ..allowed
        },
        Live {
            indicator: Some(&changed),
            ..allowed
        },
        Live {
            requests: &VisualContextRequests::default(),
            ..allowed
        },
        Live {
            requests: &VisualContextRequests {
                dictation: true,
                meetings: false,
                ..Default::default()
            },
            ..allowed
        },
        Live {
            excluded: true,
            ..allowed
        },
        Live {
            paused: true,
            ..allowed
        },
        Live {
            accessibility_permission: false,
            ..allowed
        },
        Live {
            local_ocr_permission: false,
            ..allowed
        },
    ] {
        assert!(!reader.start(&scope, denied, probe(&scope)));
        assert!(reader.start(&scope, allowed, probe(&scope)));
        expect_preview(&mut reader, &scope, Some((Accessibility, "slide")));
        assert!(matches!(reader.preview(denied), Preview::Inactive));
        assert!(matches!(reader.preview(allowed), Preview::Inactive));
    }
    let ax_only = Scope {
        allow_local_ocr: false,
        ..selection(&owner)
    };
    assert!(reader.start(&ax_only, live(&ax_only), probe(&ax_only)));
    let mut bad = selection(&owner);
    for x in [201, u32::MAX] {
        bad.target.region.as_mut().unwrap().x = x;
        assert!(!reader.start(&bad, live(&bad), probe(&bad)));
    }
}

#[test]
fn owner_ids_block_both_purposes_and_revoke_the_preview_until_fresh_consent() {
    let owner = Arc::new(());
    use crate::{WindowInfo, fakes::FakeWindowInspector};
    let inspector = FakeWindowInspector {
        windows: [
            Some("EXAMPLE.Slides"),
            Some("example.slides"),
            None,
            Some("bad\nID"),
        ]
        .into_iter()
        .map(|id| WindowInfo {
            app: "Other".into(),
            bundle_id: id.map(str::to_owned),
            title: Some("example.notes".into()),
            ..Default::default()
        })
        .collect(),
    };
    let blocked = VisualContextRequests {
        dictation: true,
        meetings: true,
        excluded_apps: open_app_ids(&inspector).unwrap(),
    };
    assert_eq!(blocked.excluded_apps.len(), 1);
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: visible,
        read: |_: &Request, _| Some("BroScribe".into()),
    })
    .unwrap();
    for purpose in [Purpose::Dictation, Purpose::Meeting] {
        let mut scope = selection(&owner);
        scope.purpose = purpose;
        scope.target.editor =
            (purpose == Purpose::Dictation).then(|| crate::FocusedControl::new(1u32));
        let allowed = live(&scope);
        let denied = Live {
            requests: &blocked,
            ..allowed
        };
        assert!(!reader.start(&scope, denied, probe(&scope)));
        assert!(reader.start(&scope, allowed, probe(&scope)));
        expect_preview(&mut reader, &scope, Some((Accessibility, "BroScribe")));
        assert!(matches!(reader.preview(denied), Preview::Inactive));
        assert!(matches!(reader.preview(allowed), Preview::Inactive));
        // The allowed app below belongs to a different activation.
        let mut other = scope;
        let next = Arc::new(());
        other.session = selection(&next).session;
        other.target.app_id = "bad\nID".into();
        assert!(!reader.start(&other, live(&other), probe(&other)));
        other.target.app_id = "example.slides.beta".into();
        assert!(reader.start(
            &other,
            Live {
                requests: &blocked,
                ..live(&other)
            },
            probe(&other)
        ));
    }
}

#[test]
fn recheck_before_and_after_each_method_never_widen_or_overread() {
    let owner = Arc::new(());
    let generation = Arc::new(());
    let scope = selection(&owner);
    let request = Request {
        probe: probe(&scope),
        scope,
        deadline: Instant::now() + MAX_AGE,
        grant: Arc::downgrade(&generation),
    };
    // Hide/minimize/occlude, revoke permission, lose isolation, enter a
    // protected field, navigate, switch windows or widen the selected area.
    for change in [
        (|s: &mut Observation| s.unobscured = false) as fn(&mut Observation),
        |s| s.permitted = false,
        |s| s.isolated = false,
        |s| s.protected = true,
        |s| s.range_changed = true,
        |s| s.target.incarnation += 1,
        |s| s.target.editor = Some(crate::FocusedControl::new(2u32)),
        |s| s.target.app_id.make_ascii_lowercase(),
        |s| s.target.window_id += 1,
        |s| s.target.region = None,
    ] {
        for fail_at in 1..=4 {
            let mut checks = 0;
            let mut reads = vec![];
            let mut fake = FakeLocalTextReader {
                inspect: |r: &Request, method| {
                    checks += 1;
                    let mut seen = visible(r, method)?;
                    if checks == fail_at {
                        change(&mut seen);
                    }
                    Some(seen)
                },
                read: |_: &Request, method| {
                    reads.push(method);
                    Some(if method == Accessibility { "" } else { "slide" }.into())
                },
            };
            assert!(request.run(&mut fake).is_none());
            assert_eq!(checks, fail_at);
            assert_eq!(reads, [Accessibility, LocalOcr][..fail_at / 2]);
        }
    }
}

#[test]
fn a_covered_crop_stops_each_method_even_when_the_reader_reports_success() {
    let owner = Arc::new(());
    let scope = selection(&owner);
    for clear_checks in 0..4 {
        let (sent, reads) = mpsc::channel();
        let mut reader = ContextReader::new(FakeLocalTextReader {
            inspect: visible,
            read: move |_: &Request, method| {
                sent.send(method).unwrap();
                Some(if method == Accessibility { "" } else { "slide" }.into())
            },
        })
        .unwrap();
        assert!(reader.start(&scope, live(&scope), clear_for(&scope, clear_checks)));
        expect_preview(&mut reader, &scope, None);
        // The cover arrives before or after accessibility, then before
        // or after local OCR. No fallback or result may survive it.
        assert_eq!(
            reads.try_iter().collect::<Vec<_>>(),
            [Accessibility, LocalOcr][..clear_checks.div_ceil(2)]
        );
    }
}

#[test]
fn a_cover_after_acquisition_blocks_the_queued_preview_without_reading_again() {
    let owner = Arc::new(());
    let scope = selection(&owner);
    for (method, checks) in [(Accessibility, 2), (LocalOcr, 4)] {
        let (sent, reads) = mpsc::channel();
        let mut reader = ContextReader::new(FakeLocalTextReader {
            inspect: visible,
            read: move |_: &Request, attempt| {
                sent.send(attempt).unwrap();
                Some(if attempt == method { "slide" } else { "" }.into())
            },
        })
        .unwrap();
        // All the checks bracketing the actual reads succeed. The next
        // check sees a covered crop, despite unchanged host evidence.
        assert!(reader.start(&scope, live(&scope), clear_for(&scope, checks)));
        expect_preview(&mut reader, &scope, None);
        assert_eq!(
            reads.try_iter().collect::<Vec<_>>(),
            [Accessibility, LocalOcr][..checks / 2]
        );
    }
}

#[test]
fn protected_content_detected_only_at_ocr_delivery_ends_the_grant() {
    let owner = Arc::new(());
    let scope = selection(&owner);
    let mut checks = 0;
    let (sent, inspected) = mpsc::channel();
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: move |request: &Request, method| {
            sent.send(method).unwrap();
            let mut observed = visible(request, method)?;
            if method == LocalOcr {
                checks += 1;
                observed.protected = checks > 2;
            }
            Some(observed)
        },
        read: |_: &Request, method| Some(if method == Accessibility { "" } else { "slide" }.into()),
    })
    .unwrap();
    assert!(reader.start(&scope, live(&scope), probe(&scope)));
    expect_preview(&mut reader, &scope, None);
    assert_eq!(
        inspected.try_iter().collect::<Vec<_>>(),
        [Accessibility, Accessibility, LocalOcr, LocalOcr, LocalOcr]
    );
}

#[test]
fn filtering_never_turns_a_nonempty_selection_into_ocr_consent() {
    let owner = Arc::new(());
    let generation = Arc::new(());
    let mut scope = selection(&owner);
    scope.purpose = Purpose::Dictation;
    scope.target.editor = Some(crate::FocusedControl::new(1u32));
    let request = Request {
        probe: probe(&scope),
        scope,
        deadline: Instant::now() + MAX_AGE,
        grant: Arc::downgrade(&generation),
    };
    for ax in ["some ordinary words", "Password:\nSamplePhrase", " "] {
        let mut reads = vec![];
        let text = request
            .run(&mut FakeLocalTextReader {
                inspect: visible,
                read: |_: &Request, method| {
                    reads.push(method);
                    Some(
                        match method {
                            Accessibility => ax,
                            LocalOcr => "the GPUI interface",
                        }
                        .into(),
                    )
                },
            })
            .unwrap();
        if ax.trim().is_empty() {
            assert_eq!(reads, [Accessibility, LocalOcr]);
            assert!(matches!(text.preview(), Preview::Terms(LocalOcr, [term]) if term == "GPUI"));
        } else {
            assert_eq!(reads, [Accessibility]);
            assert!(matches!(text.preview(), Preview::Empty));
        }
    }
}

#[test]
fn cancelling_a_queued_attempt_and_replacing_the_grant_cannot_repeat_dictation() {
    let owner = Arc::new(());
    let mut scope = selection(&owner);
    scope.purpose = Purpose::Dictation;
    scope.target.editor = Some(crate::FocusedControl::new(1u32));
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: visible,
        read: |_: &Request, _| None,
    })
    .unwrap();
    assert!(!reader.start(
        &scope,
        Live {
            indicator: None,
            ..live(&scope)
        },
        probe(&scope)
    ));
    assert!(scope.can_start());
    assert!(reader.start(&scope, live(&scope), probe(&scope)));
    reader.revoke();
    let policy = Arc::new(());
    scope.session = SessionId::new(
        Arc::downgrade(&owner),
        scope.session.dictation_read.clone(),
        None,
        Arc::downgrade(&policy),
        || true,
    );
    assert!(!scope.can_start());
    assert!(!reader.start(&scope, live(&scope), probe(&scope)));
}

#[test]
fn showing_a_dictation_preview_again_checks_for_missed_edits_without_another_read() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let owner = Arc::new(());
    let mut scope = selection(&owner);
    scope.purpose = Purpose::Dictation;
    scope.target.editor = Some(crate::FocusedControl::new(1u32));
    let valid = Arc::new(AtomicBool::new(true));
    let current = valid.clone();
    scope.session = SessionId::new(
        Arc::downgrade(&owner),
        DictationRead::default(),
        None,
        Arc::downgrade(&owner),
        move || current.load(Ordering::SeqCst),
    );
    let (sent, reads) = mpsc::channel();
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: visible,
        read: move |_: &Request, method| {
            sent.send(method).unwrap();
            Some("GPUI".into())
        },
    })
    .unwrap();
    assert!(reader.start(&scope, live(&scope), probe(&scope)));
    // Both acquisition and verification must wake the panel on their
    // own. Neither notification is an approval to display anything.
    let wait = |reader: &mut ContextReader| {
        let (mut ready, remaining) = reader.take_preview_update().unwrap();
        assert!(reader.take_preview_update().is_none());
        let end = Instant::now() + remaining;
        while ready.try_recv().unwrap().is_none() {
            assert!(Instant::now() < end);
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    wait(&mut reader);
    assert!(matches!(reader.preview(live(&scope)), Preview::Pending));
    wait(&mut reader);
    assert!(
        matches!(reader.preview(live(&scope)), Preview::Terms(Accessibility, [term]) if term == "GPUI")
    );
    assert!(reader.take_preview_update().is_none());
    expect_preview(&mut reader, &scope, Some((Accessibility, "GPUI")));
    let sample = || DictationSample {
        session: &scope.session,
        speech_confirmed: true,
        literal: false,
        recognized: "use g p u i",
        processed: "Use G P U I.",
    };
    let other = Arc::new(());
    let other_scope = selection(&other);
    let stale = || DictationSample {
        session: &other_scope.session,
        ..sample()
    };
    // A late sample must neither start a check nor consume one that's ready.
    assert!(matches!(
        reader.preview_spelling(live(&scope), stale()),
        SpellingPreview::Inactive
    ));
    assert!(reader.take_preview_update().is_none());
    for denied in [
        DictationSample {
            literal: true,
            ..sample()
        },
        DictationSample {
            speech_confirmed: false,
            ..sample()
        },
    ] {
        assert!(matches!(
            reader.preview_spelling(live(&scope), sample()),
            SpellingPreview::Pending
        ));
        wait(&mut reader);
        assert!(matches!(
            reader.preview_spelling(live(&scope), denied),
            SpellingPreview::NoChange
        ));
    }
    assert!(matches!(
        reader.preview_spelling(live(&scope), sample()),
        SpellingPreview::Pending
    ));
    wait(&mut reader);
    assert!(matches!(
        reader.preview_spelling(live(&scope), stale()),
        SpellingPreview::Inactive
    ));
    let SpellingPreview::Change(change) = reader.preview_spelling(live(&scope), sample()) else {
        panic!("expected a verified spelling change");
    };
    assert_eq!((change.before, change.after), ("G P U I", "GPUI"));
    valid.store(false, Ordering::SeqCst);
    assert!(matches!(
        reader.preview_spelling(live(&scope), sample()),
        SpellingPreview::Pending
    ));
    wait(&mut reader);
    assert!(matches!(
        reader.preview_spelling(live(&scope), sample()),
        SpellingPreview::Inactive
    ));
    valid.store(true, Ordering::SeqCst);
    assert!(matches!(reader.preview(live(&scope)), Preview::Inactive));
    assert_eq!(reads.try_iter().collect::<Vec<_>>(), [Accessibility]);
}

#[test]
fn ocr_requires_consent_and_a_successful_empty_read() {
    let owner = Arc::new(());
    let generation = Arc::new(());
    let scope = selection(&owner);
    let mut request = Request {
        probe: probe(&scope),
        scope,
        deadline: Instant::now() + MAX_AGE,
        grant: Arc::downgrade(&generation),
    };
    for (allow, content) in [
        (true, None),
        (true, Some("x".repeat(MAX_TEXT_BYTES + 1))),
        (false, Some("  ".into())),
        (true, Some("  ".into())),
    ] {
        request.scope.allow_local_ocr = allow;
        let empty = content.as_ref().is_some_and(|s| s.trim().is_empty());
        let mut reads = vec![];
        let text = request.run(&mut FakeLocalTextReader {
            inspect: visible,
            read: |_: &Request, method| {
                reads.push(method);
                if method == Accessibility {
                    content.clone()
                } else {
                    Some("slide".into())
                }
            },
        });
        if empty && allow {
            assert_eq!(reads, [Accessibility, LocalOcr]);
            assert!(matches!(
                text.as_ref().map(Text::preview),
                Some(Preview::Slide(LocalOcr, s)) if s.cues.title.as_deref() == Some("slide")
            ));
        } else {
            assert_eq!(reads, [Accessibility]);
            assert_eq!(text.is_some(), empty);
        }
    }
    request.deadline = Instant::now();
    assert!(
        request
            .run(&mut FakeLocalTextReader {
                inspect: |_: &Request, _| panic!("expired probe"),
                read: |_: &Request, _| panic!("expired read"),
            })
            .is_none()
    );
}

#[test]
fn stalled_reader_cannot_reuse_a_grant_or_accumulate_observations() {
    let owner = Arc::new(());
    let (entered, calls) = mpsc::channel();
    let (resume, wait) = mpsc::channel();
    let mut first = true;
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: visible,
        read: move |r: &Request, method| {
            entered.send((r.scope().profile.clone(), method)).unwrap();
            if std::mem::take(&mut first) {
                wait.recv_timeout(MAX_AGE).ok()?;
                return Some(String::new());
            }
            Some("new".into())
        },
    })
    .unwrap();
    let scope = selection(&owner);
    assert!(reader.start(&scope, live(&scope), probe(&scope)));
    assert_eq!(
        calls.recv_timeout(MAX_AGE).unwrap(),
        ("test".into(), Accessibility)
    );
    let other = Scope {
        profile: "other".into(),
        ..scope.clone()
    };
    assert!(matches!(reader.preview(live(&other)), Preview::Inactive));
    assert!(reader.start(&other, live(&other), probe(&other)));
    assert!(reader.start(&scope, live(&scope), probe(&scope)));
    assert!(matches!(reader.preview(live(&scope)), Preview::Pending));
    resume.send(()).unwrap();
    expect_preview(&mut reader, &scope, Some((Accessibility, "new")));
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [("test".into(), Accessibility)]
    );
}

#[test]
fn slide_runs_follow_acquisitions_not_paints_and_end_on_empty_or_new_consent() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let owner = Arc::new(());
    let scope = selection(&owner);
    let same = "Sprint  plan\n(BUG-42) BUG-42\n10:01";
    let mut samples = [
        same,
        "Sprint plan\nBUG-42\n10:02",
        "Sprint plan\nBUG-43",
        "Sprint plan\nBUG-43\nPassword",
        "Sprint plan\nBUG-43",
        "Sprint plan\nBUG-43",
    ]
    .into_iter();
    let mut previous = None;
    let moved = Arc::new(AtomicBool::new(false));
    let range = moved.clone();
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: move |request: &Request, method| {
            let mut seen = visible(request, method)?;
            seen.range_changed = range.load(Ordering::SeqCst);
            Some(seen)
        },
        read: move |request: &Request, method| {
            assert_eq!(method, Accessibility);
            let id = request.grant_id();
            assert!(previous.as_ref() != Some(&id));
            previous = Some(id);
            Some(samples.next().unwrap().to_owned())
        },
    })
    .unwrap();
    let observe = |reader: &mut ContextReader, ticket: Option<&str>, changed: bool| {
        let deadline = Instant::now() + MAX_AGE;
        loop {
            match reader.preview(live(&scope)) {
                Preview::Pending => {
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
                Preview::Empty if ticket.is_none() => return None,
                Preview::Slide(Accessibility, slide) => {
                    assert_eq!(slide.cues.title.as_deref(), Some("Sprint plan"));
                    assert_eq!(slide.cues.tickets, [ticket.unwrap()]);
                    assert_eq!(slide.changed, changed);
                    return Some((slide.first_seen, slide.last_seen));
                }
                _ => panic!("unexpected slide preview"),
            }
        }
    };
    let refresh = |reader: &mut ContextReader| {
        let Read::Complete(_, first) = &mut reader.active.as_mut().unwrap().read else {
            panic!("expected an approved sample")
        };
        *first -= MIN_INTERVAL;
        assert_eq!(reader.meeting_refresh_in(), Some(Duration::ZERO));
        assert!(reader.refresh(live(&scope)));
        assert_eq!(reader.meeting_refresh_in(), None);
    };
    assert!(reader.start(&scope, live(&scope), probe(&scope)));
    let first = observe(&mut reader, Some("BUG-42"), true).unwrap();
    assert!(first.0 >= Duration::from_secs(10));
    assert_eq!(first.0, first.1);
    assert_eq!(observe(&mut reader, Some("BUG-42"), false), Some(first));
    refresh(&mut reader);
    let repeated = observe(&mut reader, Some("BUG-42"), false).unwrap();
    assert_eq!(first.0, repeated.0);
    assert!(repeated.1 >= first.1);
    // The presenter advances between samples. A repaint must hide the
    // old cue, even if the new slide later has the same bounds again.
    moved.store(true, Ordering::SeqCst);
    assert_eq!(observe(&mut reader, None, false), None);
    moved.store(false, Ordering::SeqCst);
    assert_eq!(observe(&mut reader, None, false), None);
    assert!(!reader.refresh(live(&scope)));
    refresh(&mut reader);
    let next = observe(&mut reader, Some("BUG-43"), true).unwrap();
    assert_eq!(next.0, next.1);
    refresh(&mut reader);
    assert_eq!(observe(&mut reader, None, false), None);
    refresh(&mut reader);
    observe(&mut reader, Some("BUG-43"), true);
    reader.revoke();
    assert!(reader.start(&scope, live(&scope), probe(&scope)));
    observe(&mut reader, Some("BUG-43"), true);
}

#[test]
fn one_shot_dictation_throttled_meetings_and_late_results() {
    let owner = Arc::new(());
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: visible,
        read: |_: &Request, _| Some("GPUI".into()),
    })
    .unwrap();
    for purpose in [Purpose::Dictation, Purpose::Meeting] {
        let mut scope = selection(&owner);
        scope.purpose = purpose;
        scope.target.editor =
            (purpose == Purpose::Dictation).then(|| crate::FocusedControl::new(1u32));
        let other_requests = VisualContextRequests {
            dictation: purpose == Purpose::Meeting,
            meetings: purpose == Purpose::Dictation,
            ..Default::default()
        };
        let other_only = Live {
            requests: &other_requests,
            ..live(&scope)
        };
        assert!(!reader.start(&scope, other_only, probe(&scope)));
        assert!(reader.start(&scope, live(&scope), probe(&scope)));
        expect_preview(&mut reader, &scope, Some((Accessibility, "GPUI")));
        assert!(!reader.refresh(live(&scope)));
        let Read::Complete(_, first) = reader.active.as_ref().unwrap().read else {
            panic!()
        };
        expect_preview(&mut reader, &scope, Some((Accessibility, "GPUI")));
        let Read::Complete(_, at) = &mut reader.active.as_mut().unwrap().read else {
            panic!()
        };
        assert_eq!(first, *at);
        *at -= MIN_INTERVAL;
        assert_eq!(reader.refresh(live(&scope)), purpose == Purpose::Meeting);
    }
    // Exercise a result already in the channel, independent of worker timing.
    let (reply, result) = mpsc::sync_channel(1);
    reply
        .send(Some(Text {
            method: Accessibility,
            content: Content::Meeting(Slide::extract("late", Duration::ZERO)),
        }))
        .unwrap();
    reader.active.as_mut().unwrap().read = Read::Pending(result, Instant::now());
    assert!(matches!(
        reader.preview(live(&selection(&owner))),
        Preview::Inactive
    ));
}

#[test]
fn a_timely_read_does_not_extend_the_deadline_or_make_a_late_approval_valid() {
    let owner = Arc::new(());
    let scope = selection(&owner);
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: visible,
        read: |_: &Request, _| Some("slide".into()),
    })
    .unwrap();
    for late_approval in [true, false] {
        assert!(reader.start(&scope, live(&scope), probe(&scope)));
        // Simulate a reply that spent a second waiting for the UI.
        let (reply, result) = mpsc::sync_channel(1);
        reply
            .send(Some(Text {
                method: Accessibility,
                content: Content::Meeting(Slide::extract("slide", Duration::ZERO)),
            }))
            .unwrap();
        let deadline = Instant::now() + MAX_AGE - Duration::from_secs(1);
        reader.active.as_mut().unwrap().read = Read::Pending(result, deadline);
        assert!(matches!(reader.preview(live(&scope)), Preview::Pending));
        let Read::Checking(p) = &mut reader.active.as_mut().unwrap().read else {
            panic!("queued text needs a new check");
        };
        assert_eq!(p.deadline, deadline);
        let (approval, checked) = mpsc::sync_channel(1);
        p.checked = checked;
        let now = Instant::now();
        let started = if late_approval {
            now - MAX_HANDOFF
        } else {
            p.deadline = now;
            now
        };
        approval
            .send(DisplayCheck {
                started,
                range_changed: false,
            })
            .unwrap();
        assert!(matches!(reader.preview(live(&scope)), Preview::Inactive));
    }
}

#[test]
fn a_settings_edit_during_inspection_or_acquisition_prevents_reads_and_replies() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let owner = Arc::new(());
    for changed in [Accessibility, LocalOcr] {
        for before in [true, false] {
            let mut scope = selection(&owner);
            let allowed = Arc::new(AtomicBool::new(true));
            let settings = allowed.clone();
            scope.session = SessionId::new(
                Arc::downgrade(&owner),
                DictationRead::default(),
                Some((Instant::now(), Duration::from_secs(10))),
                Arc::downgrade(&owner),
                move || settings.load(Ordering::SeqCst),
            );
            let (send, calls) = mpsc::channel();
            let on_inspect = allowed.clone();
            let mut reader = ContextReader::new(FakeLocalTextReader {
                inspect: move |request: &Request, method| {
                    if before && method == changed {
                        on_inspect.store(false, Ordering::SeqCst);
                    }
                    visible(request, method)
                },
                read: move |_: &Request, method| {
                    if !before && method == changed {
                        allowed.store(false, Ordering::SeqCst);
                    }
                    send.send(method).unwrap();
                    Some(if method == Accessibility { "" } else { "slide" }.into())
                },
            })
            .unwrap();
            assert!(reader.start(&scope, live(&scope), probe(&scope)));
            expect_preview(&mut reader, &scope, None);
            let count = usize::from(changed == LocalOcr) + usize::from(!before);
            assert_eq!(
                calls.try_iter().collect::<Vec<_>>(),
                [Accessibility, LocalOcr][..count]
            );
        }
    }
}

#[test]
fn ending_capture_or_policy_during_a_read_prevents_ocr_before_ui_cleanup() {
    for expire_capture in [true, false] {
        let owner = Arc::new(());
        let policy = Arc::new(());
        let mut scope = selection(&owner);
        scope.session = SessionId::new(
            Arc::downgrade(&owner),
            DictationRead::default(),
            Some((Instant::now(), Duration::from_secs(10))),
            Arc::downgrade(&policy),
            || true,
        );
        let (expire, _keep_alive) = if expire_capture {
            (owner, policy)
        } else {
            (policy, owner)
        };
        let mut expired = Some(expire);
        let (observed, calls) = mpsc::channel();
        let mut reader = ContextReader::new(FakeLocalTextReader {
            inspect: visible,
            read: move |request: &Request, method| {
                drop(expired.take());
                observed.send((method, request.current())).unwrap();
                Some(String::new())
            },
        })
        .unwrap();
        assert!(reader.start(&scope, live(&scope), probe(&scope)));
        // Let the worker finish before polling. A UI poll would independently
        // revoke the grant and could hide an unwanted second read.
        let Read::Pending(result, _) = &reader.active.as_ref().unwrap().read else {
            panic!("expected an outstanding read")
        };
        assert!(result.recv_timeout(MAX_AGE).unwrap().is_none());
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [(Accessibility, false)]
        );
        assert!(matches!(reader.preview(live(&scope)), Preview::Inactive));
        assert!(!reader.start(&scope, live(&scope), probe(&scope)));
    }
}

#[test]
fn denying_host_evidence_invalidates_the_worker_before_discarding_its_job() {
    // Observe the generation exactly when revoke clears the queued request.
    struct AtDiscard(Weak<()>, mpsc::Sender<usize>);
    impl Drop for AtDiscard {
        fn drop(&mut self) {
            let _ = self.1.send(self.0.strong_count());
        }
    }

    let owner = Arc::new(());
    let scope = selection(&owner);
    let (observed, counts) = mpsc::channel();
    for refresh in [true, false] {
        let queue = Arc::new(Mutex::new(None));
        let (wake, _pending) = mpsc::sync_channel(1);
        let mut reader = ContextReader {
            active: None,
            update: None,
            next: Arc::downgrade(&queue),
            wake,
        };
        assert!(reader.start(&scope, live(&scope), probe(&scope)));
        {
            let mut slot = queue.lock().unwrap();
            let request = &mut slot.as_mut().unwrap().request;
            let order = AtDiscard(request.grant.clone(), observed.clone());
            request.scope.session.settings = Arc::new(move || {
                let _ = &order;
                true
            });
        }
        let denied = Live {
            paused: true,
            ..live(&scope)
        };
        if refresh {
            assert!(!reader.refresh(denied));
        } else {
            assert!(matches!(reader.preview(denied), Preview::Inactive));
        }
        assert!(queue.lock().unwrap().is_none());
    }
    assert_eq!(counts.try_iter().collect::<Vec<_>>(), [0, 0]);
}
