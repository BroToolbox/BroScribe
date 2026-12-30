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
        session: SessionId::new(Arc::downgrade(owner), Arc::downgrade(owner)),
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
        unobscured: true,
        permitted: true,
        isolated: true,
        protected: false,
    })
}

fn ready(reader: &mut ContextReader, scope: &Scope) {
    let end = Instant::now() + MAX_AGE;
    while matches!(reader.preview(live(scope)), Preview::Pending) {
        assert!(Instant::now() < end);
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn fresh_consent_requires_an_exact_live_selection_and_indicator() {
    let owner = Arc::new(());
    let scope = selection(&owner);
    let other = Arc::new(());
    let changed = Scope {
        session: SessionId::new(Arc::downgrade(&other), Arc::downgrade(&owner)),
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
        assert!(!reader.start(&scope, denied));
        assert!(reader.start(&scope, allowed));
        ready(&mut reader, &scope);
        assert!(matches!(
            reader.preview(allowed),
            Preview::Ready(Accessibility, "slide")
        ));
        assert!(matches!(reader.preview(denied), Preview::Inactive));
        assert!(matches!(reader.preview(allowed), Preview::Inactive));
    }
    let ax_only = Scope {
        allow_local_ocr: false,
        ..selection(&owner)
    };
    assert!(reader.start(&ax_only, live(&ax_only)));
    let mut bad = selection(&owner);
    for x in [201, u32::MAX] {
        bad.target.region.as_mut().unwrap().x = x;
        assert!(!reader.start(&bad, live(&bad)));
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
        read: |_: &Request, _| Some("slide".into()),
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
        assert!(!reader.start(&scope, denied));
        assert!(reader.start(&scope, allowed));
        ready(&mut reader, &scope);
        assert!(matches!(reader.preview(allowed), Preview::Ready(..)));
        assert!(matches!(reader.preview(denied), Preview::Inactive));
        assert!(matches!(reader.preview(allowed), Preview::Inactive));
        let mut other = scope;
        other.target.app_id = "bad\nID".into();
        assert!(!reader.start(&other, live(&other)));
        other.target.app_id = "example.slides.beta".into();
        assert!(reader.start(
            &other,
            Live {
                requests: &blocked,
                ..live(&other)
            }
        ));
    }
}

#[test]
fn recheck_before_and_after_each_method_never_widen_or_overread() {
    let owner = Arc::new(());
    let generation = Arc::new(());
    let request = Request {
        scope: selection(&owner),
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
fn ocr_requires_consent_and_a_successful_empty_read() {
    let owner = Arc::new(());
    let generation = Arc::new(());
    let mut request = Request {
        scope: selection(&owner),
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
            assert_eq!(
                text.map(|t| (t.method, t.value)),
                Some((LocalOcr, "slide".into()))
            );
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
    assert!(reader.start(&scope, live(&scope)));
    assert_eq!(
        calls.recv_timeout(MAX_AGE).unwrap(),
        ("test".into(), Accessibility)
    );
    let other = Scope {
        profile: "other".into(),
        ..scope.clone()
    };
    assert!(matches!(reader.preview(live(&other)), Preview::Inactive));
    assert!(reader.start(&other, live(&other)));
    assert!(reader.start(&scope, live(&scope)));
    assert!(matches!(reader.preview(live(&scope)), Preview::Pending));
    resume.send(()).unwrap();
    ready(&mut reader, &scope);
    assert!(matches!(
        reader.preview(live(&scope)),
        Preview::Ready(Accessibility, "new")
    ));
    assert_eq!(
        calls.try_iter().collect::<Vec<_>>(),
        [("test".into(), Accessibility)]
    );
}

#[test]
fn one_shot_dictation_throttled_meetings_and_late_results() {
    let owner = Arc::new(());
    let mut reader = ContextReader::new(FakeLocalTextReader {
        inspect: visible,
        read: |_: &Request, _| Some("word".into()),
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
        assert!(!reader.start(&scope, other_only));
        assert!(reader.start(&scope, live(&scope)));
        ready(&mut reader, &scope);
        assert!(!reader.refresh(live(&scope)));
        let Read::Complete(_, at) = &mut reader.active.as_mut().unwrap().read else {
            panic!()
        };
        *at -= MIN_INTERVAL;
        assert_eq!(reader.refresh(live(&scope)), purpose == Purpose::Meeting);
    }
    // Exercise a result already in the channel, independent of worker timing.
    let (reply, result) = mpsc::sync_channel(1);
    reply
        .send(Some(Text {
            method: Accessibility,
            value: "late".into(),
        }))
        .unwrap();
    reader.active.as_mut().unwrap().read = Read::Pending(result, Instant::now());
    assert!(matches!(
        reader.preview(live(&selection(&owner))),
        Preview::Inactive
    ));
}

#[test]
fn ending_capture_or_policy_during_a_read_prevents_ocr_before_ui_cleanup() {
    for expire_capture in [true, false] {
        let owner = Arc::new(());
        let policy = Arc::new(());
        let mut scope = selection(&owner);
        scope.session = SessionId::new(Arc::downgrade(&owner), Arc::downgrade(&policy));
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
        assert!(reader.start(&scope, live(&scope)));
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
        assert!(!reader.start(&scope, live(&scope)));
    }
}
