//! Pure and replay tests of the daemon's live speaker preview (plan D): the
//! turn table, decision fencing and persistence, the progress watchdog and
//! the worker → daemon chain. No capture, no real audio, no models.

use std::sync::Arc;
use std::time::Duration;

use broscribe_capture::journal::{JournalWriter, SessionMeta, Track as CaptureTrack};
use broscribe_core::live_identity::{LiveAction, STALE_REVISION, read_sidecar};
use broscribe_core::{Library, ops};
use broscribe_ipc::live::{
    LiveAttributeOutcome, LiveAttributeParams, LiveIdentitySettings, LiveSegment, LiveSpeaker,
    LiveTurnStatus, LiveWord, SpeakerSpan, SpeakerWindow, SuggestionSource, UnresolvedReason,
    VoiceSuggestion,
};
use broscribe_ipc::{Event, RequestId, Track};

use super::*;
use crate::bus::EventBus;
use crate::live::test_support::TimingWorker;

fn seg(start: f64, end: f64, words: &[(f64, f64)]) -> LiveSegment {
    LiveSegment {
        track: Track::System,
        start_s: start,
        end_s: end,
        text: "synthetic words".into(),
        speaker: LiveSpeaker::Others,
        words: words
            .iter()
            .map(|&(a, b)| LiveWord {
                text: "w".into(),
                start_s: a,
                end_s: b,
            })
            .collect(),
    }
}

struct Span(f64, f64, u32, bool);

fn window(
    epoch: u64,
    from: f64,
    to: f64,
    spans: &[Span],
    voices: &[(u32, Option<&str>)],
    evidence: &str,
) -> SpeakerWindow {
    SpeakerWindow {
        epoch,
        track: Track::System,
        from_sample: sample(from),
        to_sample: sample(to),
        spans: spans
            .iter()
            .map(|s| SpeakerSpan {
                from_sample: sample(s.0),
                to_sample: sample(s.1),
                voice: s.2,
                overlap: s.3,
                from: None,
                to: None,
            })
            .collect(),
        voices: voices
            .iter()
            .map(|&(voice, person)| VoiceSuggestion {
                voice,
                clean_s: 2.0,
                person_id: person.map(str::to_owned),
                source: person.map(|_| SuggestionSource::Library),
                uncalibrated: false,
            })
            .collect(),
        evidence: evidence.into(),
        elapsed_ms: 60,
        behind: false,
    }
}

fn names(id: &str) -> Option<String> {
    match id {
        "p-ana" => Some("Ana".into()),
        "p-bia" => Some("Bia".into()),
        _ => None,
    }
}

fn params(
    turn: &broscribe_ipc::live::LiveTurn,
    action: LiveAction,
    person: Option<&str>,
) -> LiveAttributeParams {
    LiveAttributeParams {
        session_id: turn.session_id.clone(),
        request_id: RequestId::random(),
        turn_id: turn.turn_id.clone(),
        revision: turn.revision,
        epoch: turn.epoch,
        evidence: turn.evidence.clone(),
        action,
        person_ref: person.map(str::to_owned),
    }
}

#[test]
fn record_live_turns_revise_with_windows_and_decisions_stay_on_their_range() {
    let mut board = PreviewBoard::new("s1", LiveIdentitySettings::default());
    let first = board.ingest_segment(&seg(1.0, 4.0, &[(1.0, 2.0), (2.5, 4.0)]), &names);
    assert_eq!(first.turn_id, format!("system-{}", sample(1.0)));
    assert_eq!((first.status, first.revision), (LiveTurnStatus::Preview, 1));
    let changed = board.ingest_window(
        &window(
            1,
            0.0,
            10.0,
            &[Span(0.0, 10.0, 1, false)],
            &[(1, Some("p-ana"))],
            "e1",
        ),
        &names,
    );
    let turn = changed
        .into_iter()
        .find(|t| t.turn_id == first.turn_id)
        .unwrap();
    assert_eq!(turn.status, LiveTurnStatus::Suggested);
    assert_eq!(turn.voice, Some(1));
    assert_eq!(turn.epoch, 1);
    assert_eq!(turn.suggestion.as_ref().unwrap().person.name, "Ana");
    assert!(turn.revision > first.revision);
    // The same window again changes nothing (no spurious revisions).
    assert!(
        board
            .ingest_window(
                &window(
                    1,
                    0.0,
                    10.0,
                    &[Span(0.0, 10.0, 1, false)],
                    &[(1, Some("p-ana"))],
                    "e1"
                ),
                &names,
            )
            .is_empty()
    );
    // Fences.
    assert!(
        board
            .check(&params(&turn, LiveAction::Confirm, Some("p-ana")))
            .is_ok()
    );
    let mut stale = params(&turn, LiveAction::Confirm, Some("p-ana"));
    stale.revision -= 1;
    assert_eq!(board.check(&stale).unwrap_err().code(), STALE_REVISION);
    let mut wrong = params(&turn, LiveAction::Confirm, Some("p-ana"));
    wrong.evidence = "old".into();
    assert_eq!(board.check(&wrong).unwrap_err().code(), STALE_EVIDENCE);
    let mut gone = params(&turn, LiveAction::Confirm, Some("p-ana"));
    gone.turn_id = "system-1".into();
    assert_eq!(board.check(&gone).unwrap_err().code(), STALE_TURN);
    let mut other = params(&turn, LiveAction::Confirm, Some("p-ana"));
    other.session_id = "s2".into();
    assert_eq!(board.check(&other).unwrap_err().code(), "stale_session");

    // Name this turn as Bia: only this turn, never later speech of the voice.
    let named = board
        .apply(
            &turn.turn_id,
            Some(LivePerson {
                person_id: "p-bia".into(),
                name: "Bia".into(),
            }),
            &names,
        )
        .unwrap();
    assert_eq!(named.status, LiveTurnStatus::Named);
    assert!(named.revision > turn.revision);
    let later = board.ingest_segment(&seg(5.0, 8.0, &[]), &names);
    assert_eq!(later.status, LiveTurnStatus::Suggested);
    assert!(later.named.is_none());
    // Later windows keep the decision; the suggestion stays visible beside it.
    board.ingest_window(
        &window(
            1,
            5.0,
            15.0,
            &[Span(5.0, 15.0, 1, false)],
            &[(1, Some("p-ana"))],
            "e1",
        ),
        &names,
    );
    let kept = board.turn(&turn.turn_id).unwrap().clone();
    assert_eq!(kept.status, LiveTurnStatus::Named);
    assert_eq!(kept.named.as_ref().unwrap().person_id, "p-bia");
    // Clear returns to the model's output.
    let cleared = board.apply(&turn.turn_id, None, &names).unwrap();
    assert_eq!(cleared.status, LiveTurnStatus::Suggested);
    assert!(cleared.revision > kept.revision);
    // An older epoch's window is ignored.
    assert!(
        board
            .ingest_window(
                &window(0, 0.0, 10.0, &[Span(0.0, 10.0, 7, false)], &[], "e1"),
                &names
            )
            .is_empty()
    );
}

#[test]
fn tied_voices_cannot_identify_a_word_or_a_wordless_turn() {
    let mut spans = [Span(0.0, 1.0, 1, false), Span(1.0, 2.0, 2, false)];
    for _ in 0..2 {
        let mut board = PreviewBoard::new("s1", LiveIdentitySettings::default());
        board.ingest_window(
            &window(
                1,
                0.0,
                2.0,
                &spans,
                &[(1, Some("p-ana")), (2, Some("p-bia"))],
                "e1",
            ),
            &names,
        );
        for segment in [seg(0.0, 2.0, &[]), seg(0.0, 2.0, &[(0.0, 2.0)])] {
            let turn = board.ingest_segment(&segment, &names);
            assert_eq!(turn.unresolved, Some(UnresolvedReason::Mixed));
            assert!(turn.voice.is_none() && turn.suggestion.is_none());
        }
        spans.reverse();
    }
}

#[test]
fn record_live_mixed_overlapping_and_unsupported_turns_stay_unresolved() {
    let mut board = PreviewBoard::new("s1", LiveIdentitySettings::default());
    let mixed = board.ingest_segment(&seg(1.0, 7.0, &[(1.0, 2.0), (6.0, 7.0)]), &names);
    let overlapped = board.ingest_segment(&seg(12.0, 14.0, &[]), &names);
    let short = board.ingest_segment(&seg(16.0, 18.0, &[(16.0, 18.0)]), &names);
    board.ingest_window(
        &window(
            1,
            0.0,
            20.0,
            &[
                Span(0.0, 5.0, 1, false),
                Span(5.0, 10.0, 2, false),
                Span(11.0, 15.0, 1, false),
                Span(11.5, 14.5, 1, true),
                Span(16.0, 16.4, 2, false),
            ],
            &[(1, Some("p-ana")), (2, None)],
            "e1",
        ),
        &names,
    );
    let status = |id: &str| {
        let t = board.turn(id).unwrap();
        (t.status, t.unresolved, t.suggestion.is_some())
    };
    assert_eq!(
        status(&mixed.turn_id),
        (
            LiveTurnStatus::Unresolved,
            Some(UnresolvedReason::Mixed),
            false
        )
    );
    assert_eq!(
        status(&overlapped.turn_id),
        (
            LiveTurnStatus::Unresolved,
            Some(UnresolvedReason::Overlap),
            false
        )
    );
    assert_eq!(
        status(&short.turn_id),
        (
            LiveTurnStatus::Unresolved,
            Some(UnresolvedReason::Unsupported),
            false
        )
    );
}

#[test]
fn record_live_evidence_change_drops_suggestions_and_forgotten_names() {
    let mut board = PreviewBoard::new("s1", LiveIdentitySettings::default());
    let turn = board.ingest_segment(&seg(1.0, 4.0, &[]), &names);
    board.ingest_window(
        &window(
            1,
            0.0,
            10.0,
            &[Span(0.0, 10.0, 1, false)],
            &[(1, Some("p-ana"))],
            "e1",
        ),
        &names,
    );
    let named = board
        .apply(
            &turn.turn_id,
            Some(LivePerson {
                person_id: "p-gone".into(),
                name: "Gone".into(),
            }),
            &|id| {
                (id == "p-gone")
                    .then(|| "Gone".to_owned())
                    .or_else(|| names(id))
            },
        )
        .unwrap();
    assert_eq!(named.status, LiveTurnStatus::Named);
    // Forgetting changes the evidence: suggestions computed before go, and
    // a person that no longer exists is no longer shown.
    let changed = board.refresh_evidence("e2", &names);
    let after = changed.iter().find(|t| t.turn_id == turn.turn_id).unwrap();
    assert!(after.named.is_none());
    assert!(after.suggestion.is_none());
    assert_eq!(after.status, LiveTurnStatus::Voice);
    assert_eq!(after.evidence, "e2");
    assert!(board.refresh_evidence("e2", &names).is_empty());
}

/// After a forget the first window with the new evidence may come from the
/// other track, while this one has gone quiet.
#[test]
fn record_live_evidence_change_on_one_track_drops_suggestions_on_both() {
    let mut board = PreviewBoard::new("s1", LiveIdentitySettings::default());
    let ana = [(1, Some("p-ana"))];
    let spans = [Span(0.0, 10.0, 1, false)];
    let turn = board.ingest_segment(&seg(1.0, 4.0, &[]), &names);
    board.ingest_window(&window(1, 0.0, 10.0, &spans, &ana, "e1"), &names);
    let suggested = board.turn(&turn.turn_id).unwrap().clone();
    assert_eq!(suggested.status, LiveTurnStatus::Suggested);
    let mic = SpeakerWindow {
        track: Track::Mic,
        ..window(1, 0.0, 10.0, &[], &[], "e2")
    };
    let changed = board.ingest_window(&mic, &names);
    assert_eq!(changed.len(), 1, "the system turn is published");
    assert!(changed[0].suggestion.is_none());
    assert_eq!(changed[0].status, LiveTurnStatus::Voice);
    assert!(changed[0].revision > suggested.revision);
    // The picker opened on the old suggestion can no longer confirm it.
    let mut confirm = params(&suggested, LiveAction::Confirm, Some("p-ana"));
    confirm.evidence = "e2".into();
    assert_eq!(board.check(&confirm).unwrap_err().code(), STALE_REVISION);
}

#[test]
fn zero_turn_limit_still_retains_the_latest_asr_turn() {
    let settings = LiveIdentitySettings {
        max_turns: 0,
        ..Default::default()
    };
    let mut board = PreviewBoard::new("s1", settings);
    board.ingest_segment(&seg(0.0, 1.0, &[]), &names);
    let latest = board.ingest_segment(&seg(1.0, 2.0, &[]), &names);
    assert_eq!(board.snapshot().turns, [latest]);
}

#[test]
fn record_live_board_is_bounded() {
    let settings = LiveIdentitySettings::default();
    let mut board = PreviewBoard::new("s1", settings.clone());
    for i in 0..250u64 {
        let at = i as f64 * 2.0;
        board.ingest_segment(&seg(at, at + 1.5, &[]), &names);
    }
    assert_eq!(board.len(), settings.max_turns);
    for k in 0..100u64 {
        let to = 10.0 + k as f64 * 5.0;
        board.ingest_window(
            &window(
                1,
                to - 10.0,
                to,
                &[
                    Span(to - 10.0, to - 5.0, 1, false),
                    Span(to - 5.0, to, 2, false),
                ],
                &[(1, None), (2, None)],
                "e1",
            ),
            &names,
        );
    }
    // Spans of the last `retain_s` only (two per 5 s hop, plus clipping).
    assert!(board.span_count() <= 2 * (settings.retain_s / settings.hop_s) as usize + 4);
    // Turns beyond the horizon keep what they showed last.
    let oldest = board.snapshot().turns[0].clone();
    assert!(oldest.end_s < 400.0);
    assert_ne!(oldest.status, LiveTurnStatus::Preview);
}

// ---- decisions through the daemon path ----

struct Fixture {
    _tmp: tempfile::TempDir,
    lib: Library,
    journal_root: std::path::PathBuf,
    preview: Arc<LivePreview>,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path().join("library")).unwrap();
    let journal_root = tmp.path().join("journal");
    let mut journal =
        JournalWriter::create(&journal_root, "s1", SessionMeta::default(), 5.0, 1).unwrap();
    journal
        .begin_segment(CaptureTrack::System, 0, None, 48_000, 0)
        .unwrap();
    for second in 0..10u64 {
        journal
            .append(
                CaptureTrack::System,
                second * 1_000_000_000,
                &vec![0.0; 48_000],
            )
            .unwrap();
    }
    let dir = journal.dir().to_owned();
    let preview = LivePreview::new(
        "s1".into(),
        dir,
        LiveIdentitySettings::default(),
        EventBus::new(256),
    );
    preview.attach_library(Some(lib.clone()));
    preview.on_segment(&seg(1.0, 4.0, &[]));
    preview.on_segment(&seg(6.0, 8.0, &[]));
    Fixture {
        _tmp: tmp,
        lib,
        journal_root,
        preview,
    }
}

fn shown(f: &Fixture, index: usize) -> broscribe_ipc::live::LiveTurn {
    f.preview.snapshot().turns[index].clone()
}

fn attribute_ok(f: &Fixture, p: LiveAttributeParams) -> LiveAttributeOutcome {
    let value = attribute(&f.lib, &f.journal_root, &f.preview, p, || Ok(())).unwrap();
    serde_json::from_value(value).unwrap()
}

/// A preview segment of `track`.
fn seg_on(track: Track, start: f64, end: f64) -> LiveSegment {
    LiveSegment {
        track,
        ..seg(start, end, &[])
    }
}

/// `record.live` for "s1", as a client decodes it.
fn record_live(preview: &LivePreview) -> LiveSnapshot {
    snapshot_for(Some(preview), "s1").unwrap()
}

fn turn_ids(snapshot: &LiveSnapshot) -> Vec<String> {
    snapshot.turns.iter().map(|t| t.turn_id.clone()).collect()
}

/// The two tracks close their speech regions independently, so the agent
/// publishes turns out of source-time order. `record.live` returns them in
/// the order the agent drops them at its bound, so a client seeded from it
/// (the panel, `record live --follow`) drops exactly the turn the agent
/// drops, and the turns it still shows can be named.
#[test]
fn record_live_snapshot_keeps_the_order_the_agent_evicts_in() {
    let tmp = tempfile::tempdir().unwrap();
    let lib = Library::open(tmp.path().join("library")).unwrap();
    let journal_root = tmp.path().join("journal");
    let mut journal =
        JournalWriter::create(&journal_root, "s1", SessionMeta::default(), 5.0, 1).unwrap();
    for track in [CaptureTrack::Mic, CaptureTrack::System] {
        journal.begin_segment(track, 0, None, 48_000, 0).unwrap();
    }
    for second in 0..10u64 {
        for track in [CaptureTrack::Mic, CaptureTrack::System] {
            journal
                .append(track, second * 1_000_000_000, &vec![0.0; 48_000])
                .unwrap();
        }
    }
    let dir = journal.dir().to_owned();
    drop(journal);
    let preview = LivePreview::new(
        "s1".into(),
        dir,
        LiveIdentitySettings::default(),
        EventBus::new(1024),
    );
    preview.attach_library(Some(lib.clone()));
    let cap = LiveIdentitySettings::default().max_turns;
    assert_eq!(cap, 200);
    // Every system turn is published before the mic turn that started 10 s
    // earlier (the longer mic region closes later), up to the full bound.
    let mut published = Vec::with_capacity(cap);
    for k in 0..cap {
        let pair = (k / 2) as f64 * 20.0;
        let (track, start) = if k % 2 == 0 {
            (Track::System, pair + 10.0)
        } else {
            (Track::Mic, pair)
        };
        preview.on_segment(&seg_on(track, start, start + 1.5));
        published.push(format!("{}-{}", track.as_str(), sample(start)));
    }
    let before = record_live(&preview);
    assert_eq!(before.session_id, "s1");
    assert_eq!(turn_ids(&before)[..2], ["system-160000", "mic-0"]);
    assert_eq!(turn_ids(&before), published, "publication order, not time");

    // The next turn after the resync: the agent drops its first publication.
    let sub = preview.bus.subscribe();
    let next_start = (cap / 2) as f64 * 20.0 + 10.0;
    preview.on_segment(&seg_on(Track::System, next_start, next_start + 1.5));
    let Some(Event::LiveTurn(next)) = sub.try_next() else {
        panic!("the new turn is published");
    };
    assert_eq!(next.session_id, "s1");
    assert_eq!(next.revision, 1);
    let after = record_live(&preview);
    let mut client: std::collections::VecDeque<String> = turn_ids(&before).into();
    client.push_back(next.turn_id.clone());
    while client.len() > cap {
        client.pop_front();
    }
    assert_eq!(turn_ids(&after), Vec::from(client));
    assert!(!turn_ids(&after).contains(&"system-160000".to_owned()));
    assert_eq!(after.turns[0].turn_id, "mic-0", "the earliest line is kept");
    // Every kept turn is unchanged: revisions, epochs, sessions, evidence.
    assert_eq!(after.turns[..cap - 1], before.turns[1..]);
    assert_eq!(after.turns[cap - 1], *next);

    // The dropped turn is refused and creates nothing; the kept one is named.
    let err = attribute(
        &lib,
        &journal_root,
        &preview,
        params(&before.turns[0], LiveAction::Name, Some("Bia Example")),
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(err.code, STALE_TURN);
    assert!(lib.list_people().unwrap().is_empty());
    let mic = after.turns[0].clone();
    let named: LiveAttributeOutcome = serde_json::from_value(
        attribute(
            &lib,
            &journal_root,
            &preview,
            params(&mic, LiveAction::Name, Some("Ana Example")),
            || Ok(()),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(named.turn.turn_id, "mic-0");
    assert_eq!(named.turn.status, LiveTurnStatus::Named);
    assert!(named.turn.revision > mic.revision);
    let decision = read_sidecar(lib.root(), "s1").unwrap().unwrap();
    let decision = decision.current("mic-0").unwrap();
    assert_eq!(decision.range.track, "mic");
    assert_eq!(decision.range.from_sample, 0);
    // Naming moves nothing: the agent still drops in publication order.
    let named_view = record_live(&preview);
    assert_eq!(turn_ids(&named_view), turn_ids(&after));
    assert_eq!(named_view.turns[0], named.turn);
    // The old revision and another session stay refused.
    let err = attribute(
        &lib,
        &journal_root,
        &preview,
        params(&mic, LiveAction::Name, Some("Someone Else")),
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err.code.as_str(),
        "stale_revision" | "stale_evidence"
    ));
    assert_eq!(
        snapshot_for(Some(&preview), "s2").unwrap_err().code,
        "stale_session"
    );
}

#[test]
fn record_live_name_creates_a_name_only_person_and_persists_the_exact_range() {
    let f = fixture();
    let turn = shown(&f, 0);
    assert!(
        !turn.evidence.is_empty(),
        "stamped with the library evidence"
    );
    let out = attribute_ok(
        &f,
        params(&turn, LiveAction::Name, Some("New Acquaintance")),
    );
    let created = out.created_person_id.clone().unwrap();
    let person = ops::find_person(&f.lib, "New Acquaintance")
        .unwrap()
        .unwrap();
    assert_eq!(person.id.as_str(), created);
    assert_eq!(out.turn.status, LiveTurnStatus::Named);
    // No voiceprint is ever written by a live decision.
    assert!(
        f.lib
            .load_voiceprints(&person.id)
            .unwrap()
            .embeddings
            .is_empty()
    );
    let sidecar = read_sidecar(f.lib.root(), "s1").unwrap().unwrap();
    let decision = sidecar.current(&turn.turn_id).unwrap();
    assert_eq!(decision.action, LiveAction::Name);
    assert_eq!(decision.range.from_sample, sample(1.0));
    assert_eq!(decision.range.to_sample, sample(4.0));
    assert_eq!(decision.range.from.unwrap().seq, 0);
    assert_eq!(decision.range.from.unwrap().frame, 48_000);
    assert!(decision.range.to.is_some());
    // The other turn is untouched.
    assert!(shown(&f, 1).named.is_none());
    assert!(
        read_sidecar(f.lib.root(), "s1")
            .unwrap()
            .unwrap()
            .current(&shown(&f, 1).turn_id)
            .is_none()
    );

    // A retried click on the earlier revision creates nothing more.
    let before = f.lib.list_people().unwrap().len();
    let err = attribute(
        &f.lib,
        &f.journal_root,
        &f.preview,
        params(&turn, LiveAction::Name, Some("Someone Else")),
        || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(
        err.code.as_str(),
        "stale_revision" | "stale_evidence"
    ));
    assert_eq!(f.lib.list_people().unwrap().len(), before);

    // Clear on the current revision: durable, returns to model output.
    let current = out.turn.clone();
    let cleared = attribute_ok(&f, params(&current, LiveAction::Clear, None));
    assert!(cleared.turn.named.is_none());
    let sidecar = read_sidecar(f.lib.root(), "s1").unwrap().unwrap();
    assert_eq!(
        sidecar.current(&turn.turn_id).unwrap().action,
        LiveAction::Clear
    );
    assert!(sidecar.current(&turn.turn_id).unwrap().decision > decision.decision);
}

#[test]
fn record_live_stale_session_or_refusals_create_nothing() {
    let f = fixture();
    let turn = shown(&f, 0);
    let err = attribute(
        &f.lib,
        &f.journal_root,
        &f.preview,
        params(&turn, LiveAction::Name, Some("Ghost Person")),
        || Err::<(), _>(lifecycle::stale_session("s1")),
    )
    .unwrap_err();
    assert_eq!(err.code, "stale_session");
    assert!(ops::find_person(&f.lib, "Ghost Person").unwrap().is_none());
    // Confirm without a suggestion, and Clear without a name, are refused.
    for (action, person) in [
        (LiveAction::Confirm, Some("p-ana")),
        (LiveAction::Clear, None),
        (LiveAction::Name, None),
    ] {
        let err = attribute(
            &f.lib,
            &f.journal_root,
            &f.preview,
            params(&turn, action, person),
            || Ok(()),
        )
        .unwrap_err();
        assert_eq!(err.code, "invalid_input");
    }
    // A discarded session is stale.
    lifecycle::write_discard_intent(&f.journal_root, "s1").unwrap();
    let err = attribute(
        &f.lib,
        &f.journal_root,
        &f.preview,
        params(&turn, LiveAction::Name, Some("Ghost Person")),
        || Ok(()),
    )
    .unwrap_err();
    assert_eq!(err.code, "stale_session");
    assert!(ops::find_person(&f.lib, "Ghost Person").unwrap().is_none());
    assert_eq!(read_sidecar(f.lib.root(), "s1").unwrap(), None);
}

#[test]
fn record_live_forget_person_unnames_live_turns() {
    let f = fixture();
    let turn = shown(&f, 0);
    let out = attribute_ok(&f, params(&turn, LiveAction::Name, Some("Short Lived")));
    let id = out.created_person_id.unwrap();
    ops::with_index(&f.lib, |tx, index| ops::forget_person(tx, index, &id)).unwrap();
    let sidecar = read_sidecar(f.lib.root(), "s1").unwrap().unwrap();
    assert!(sidecar.current(&turn.turn_id).unwrap().forgotten);
    // The next evidence check (a window, a picker) drops the name.
    let fingerprint = evidence_fingerprint_tolerant(&f.lib).unwrap();
    let lib = f.lib.clone();
    let changed =
        lock(&f.preview.board).refresh_evidence(&fingerprint, &|i: &str| name_of(Some(&lib), i));
    let after = changed.iter().find(|t| t.turn_id == turn.turn_id).unwrap();
    assert!(after.named.is_none());
}

#[test]
fn record_live_cached_person_names_show_a_rename_on_the_next_segment() {
    let f = fixture();
    let (mut person, _) = ops::resolve_or_new_person(&f.lib, "Ana Example").unwrap();
    let save = |person: &broscribe_core::schema::Person| {
        ops::with_index(&f.lib, |tx, index| {
            tx.save_person(person)?;
            index.upsert_person(tx, person)
        })
        .unwrap();
    };
    save(&person);
    let id = person.id.as_str().to_owned();
    // A window suggests the person for the one voice of 0–10 s.
    f.preview.on_window(&window(
        1,
        0.0,
        10.0,
        &[Span(0.0, 10.0, 0, false)],
        &[(0, Some(id.as_str()))],
        "e1",
    ));
    let suggested_at = |start: f64| {
        f.preview
            .snapshot()
            .turns
            .into_iter()
            .find(|t| t.from_sample == sample(start))
            .and_then(|t| t.suggestion)
            .map(|s| s.person.name)
    };
    f.preview.on_segment(&seg(2.0, 3.0, &[]));
    assert_eq!(suggested_at(2.0).as_deref(), Some("Ana Example"));
    f.preview.on_segment(&seg(3.5, 4.5, &[]));
    assert_eq!(suggested_at(3.5).as_deref(), Some("Ana Example"));
    // Renamed elsewhere: the next segment shows the new name, never the
    // cached one.
    person.name = "Ana Renamed Example".into();
    save(&person);
    f.preview.on_segment(&seg(4.6, 5.6, &[]));
    assert_eq!(suggested_at(4.6).as_deref(), Some("Ana Renamed Example"));
    // Gone from the library: no name to show, so no suggestion.
    std::fs::remove_dir_all(f.lib.person_dir(&person.id)).unwrap();
    f.preview.on_segment(&seg(8.5, 9.5, &[]));
    assert_eq!(suggested_at(8.5), None);
}

// ---- supervision ----

/// Fast supervision timings for tests (production defaults stay 1 s).
fn fast_supervise() -> LiveSettings {
    LiveSettings {
        restart_backoff: Duration::from_millis(20),
        restart_backoff_max: Duration::from_millis(20),
        config_poll: Duration::from_millis(20),
        ..Default::default()
    }
}

/// Fast but valid settings: the shortest hop the driver accepts, and a progress
/// limit that the start of a fake worker fits in on a slow machine.
fn quick_settings() -> LiveIdentitySettings {
    LiveIdentitySettings {
        window_s: 0.5,
        hop_s: broscribe_ipc::live::MIN_HOP_S,
        retain_s: 1.0,
        progress_timeout_s: 1.0,
        ..Default::default()
    }
}

/// Event-driven handle over one supervised `LivePreview`.
struct SupervisedIdentity {
    _tmp: tempfile::TempDir,
    sub: crate::bus::Subscriber,
    states: Vec<LiveIdentityState>,
    stop: Arc<Shutdown>,
    task: tokio::task::JoinHandle<()>,
}

impl SupervisedIdentity {
    fn start(worker: WorkerCommand, settings: LiveIdentitySettings) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let bus = EventBus::new(1024);
        let sub = bus.subscribe();
        let preview = LivePreview::new("s1".into(), tmp.path().join("journal"), settings, bus);
        let stop = Arc::new(Shutdown::new());
        let supervisor = Arc::clone(&preview).supervise_with(
            WorkerCommand {
                data_dir_override: Some(tmp.path().join("data")),
                ..worker
            },
            tmp.path().join("library"),
            tmp.path().join("data"),
            Arc::clone(&stop),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
            fast_supervise(),
        );
        let task = tokio::spawn(supervisor);
        Self {
            _tmp: tmp,
            sub,
            states: Vec::new(),
            stop,
            task,
        }
    }

    fn record(&mut self, event: Event) -> Option<LiveIdentityState> {
        if let Event::LiveIdentity {
            session_id,
            identity,
        } = event
        {
            assert_eq!(session_id, "s1");
            self.states.push(identity.clone());
            return Some(identity);
        }
        None
    }

    async fn wait_for(
        &mut self,
        limit: Duration,
        pred: impl Fn(&LiveIdentityState) -> bool,
    ) -> LiveIdentityState {
        if let Some(found) = self.states.iter().find(|s| pred(s)).cloned() {
            return found;
        }
        let found = tokio::time::timeout(limit, async {
            while let Some(event) = self.sub.next().await {
                if let Some(state) = self.record(event)
                    && pred(&state)
                {
                    return Some(state);
                }
            }
            None
        })
        .await;
        match found {
            Ok(Some(state)) => state,
            _ => panic!(
                "timed out waiting for identity state; seen: {:?}",
                self.states
            ),
        }
    }

    async fn drain_for(&mut self, duration: Duration) {
        let _ = tokio::time::timeout(duration, async {
            while let Some(event) = self.sub.next().await {
                self.record(event);
            }
        })
        .await;
    }

    async fn finish(self) -> Vec<LiveIdentityState> {
        let Self {
            _tmp,
            sub,
            mut states,
            stop,
            task,
        } = self;
        stop.trigger();
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap();
        while let Some(event) = sub.try_next() {
            if let Event::LiveIdentity {
                session_id,
                identity,
            } = event
            {
                assert_eq!(session_id, "s1");
                states.push(identity);
            }
        }
        states
    }
}

fn available_epochs(states: &[LiveIdentityState]) -> Vec<u64> {
    let mut ready_epochs = Vec::new();
    for state in states {
        if state.is_available() && !ready_epochs.contains(&state.epoch) {
            ready_epochs.push(state.epoch);
        }
    }
    ready_epochs
}

fn speakers_line(event: &SpeakersEvent) -> String {
    event.to_line().unwrap()
}

fn ready_line() -> String {
    speakers_line(&SpeakersEvent::Ready {
        epoch: 0,
        diarizer: "d".into(),
        embedder: "e".into(),
    })
}

fn idle_heartbeat_line() -> String {
    speakers_line(&SpeakersEvent::Heartbeat {
        pending_s: 0.0,
        busy_ms: 0,
    })
}

/// A start that fails after the writer thread ran leaves no thread, process
/// or input behind; the next one works, and its exit is noticed at once.
#[tokio::test]
async fn record_live_speakers_failed_start_leaves_no_worker_behind() {
    let tmp = tempfile::tempdir().unwrap();
    let received = tmp.path().join("received");
    let worker = TimingWorker::new().command(&["save-stdin", "0", received.to_str().unwrap()]);
    let preview = LivePreview::new(
        "s1".into(),
        tmp.path().join("journal"),
        quick_settings(),
        EventBus::new(8),
    );
    let admission = Arc::new(
        broscribe_core::maintenance::ModeLease::acquire(
            &tmp.path().join("data"),
            broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
        )
        .unwrap(),
    );
    crate::live::test_support::FAILS_TO_START.set(Some(2));
    assert!(preview.spawn(&worker, tmp.path(), 1, &admission).is_err());
    assert!(lock(&preview.input).is_none());
    assert_eq!(Arc::strong_count(&admission), 1, "a thread still runs");
    let started = tmp.path().join("started");
    let worker = TimingWorker::new().command(&["touch-and-fail", started.to_str().unwrap()]);
    let child = preview.spawn(&worker, tmp.path(), 2, &admission).unwrap();
    assert!(lock(&preview.input).is_some());
    let mut tick = Duration::from_secs(3600);
    let stop = Shutdown::new();
    let look = child.progress.life.next_look(&mut tick, &stop);
    tokio::time::timeout(Duration::from_secs(20), look)
        .await
        .expect("woken by the end of its output");
}

#[tokio::test]
async fn record_live_watchdog_restarts_a_worker_without_useful_progress() {
    // Ready, then heartbeats with audio pending but no window ever.
    let fixture = TimingWorker::new();
    let worker = fixture.command(&[
        "--period-ms",
        "20",
        "speakers",
        "0",
        "",
        &ready_line(),
        &speakers_line(&SpeakersEvent::Heartbeat {
            pending_s: 10.0,
            busy_ms: 5,
        }),
    ]);
    let mut sup = SupervisedIdentity::start(worker, quick_settings());
    sup.wait_for(Duration::from_secs(10), |s| {
        s.is_available() && s.epoch >= 2
    })
    .await;
    let epochs = available_epochs(&sup.finish().await);
    assert!(epochs.len() >= 2, "restarted: {epochs:?}");
    assert_eq!(epochs[0], 1);
}

#[tokio::test]
async fn record_live_idle_heartbeats_are_not_killed() {
    let settings = quick_settings();
    let limit_ms = (settings.progress_timeout_s * 1000.0).ceil() as u64;
    let poll_ms = fast_supervise().config_poll.as_millis() as u64;
    // Ready, then idle heartbeats well past `progress_timeout_s + 2 * poll`:
    // nothing pending is not a stall.
    let drain_ms = (limit_ms * 13 / 8).max(limit_ms + 2 * poll_ms);
    let fixture = TimingWorker::new();
    let worker = fixture.command(&[
        "--period-ms",
        "20",
        "speakers",
        "0",
        "",
        &ready_line(),
        &idle_heartbeat_line(),
    ]);
    let mut sup = SupervisedIdentity::start(worker, settings);
    sup.wait_for(Duration::from_secs(10), LiveIdentityState::is_available)
        .await;
    sup.drain_for(Duration::from_millis(drain_ms)).await;
    let states = sup.finish().await;
    assert!(states.iter().any(|s| s.is_available()), "{states:?}");
    assert!(
        states
            .iter()
            .all(|s| s.epoch == 1 && !matches!(s.status, LiveIdentityStatus::Restarting { .. })),
        "{states:?}"
    );
}

#[tokio::test]
async fn record_live_watchdog_restarts_a_worker_stuck_in_its_first_window() {
    // Ready, then heartbeats from a worker whose first window never ends:
    // nothing pending (it was read before the window began), busy growing.
    let fixture = TimingWorker::new();
    let worker = fixture.command(&[
        "--period-ms",
        "20",
        "--busy-step-ms",
        "50",
        "speakers-busy",
        "0",
        "",
        &ready_line(),
        "",
    ]);
    let mut sup = SupervisedIdentity::start(worker, quick_settings());
    sup.wait_for(Duration::from_secs(10), |s| {
        s.is_available() && s.epoch >= 2
    })
    .await;
    let epochs = available_epochs(&sup.finish().await);
    assert!(epochs.len() >= 2, "restarted: {epochs:?}");
}

#[tokio::test]
async fn record_live_disabled_identity_keeps_track_only_preview() {
    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("started");
    let bus = EventBus::new(64);
    let sub = bus.subscribe();
    let settings = LiveIdentitySettings {
        enabled: false,
        ..Default::default()
    };
    let preview = LivePreview::new("s1".into(), tmp.path().join("journal"), settings, bus);
    let stop = Arc::new(Shutdown::new());
    let worker = TimingWorker::new().command(&["touch-and-fail", started.to_str().unwrap()]);
    tokio::time::timeout(
        Duration::from_secs(5),
        Arc::clone(&preview).supervise_with(
            WorkerCommand {
                data_dir_override: Some(tmp.path().join("data")),
                ..worker
            },
            tmp.path().join("library"),
            tmp.path().join("data"),
            stop,
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
            fast_supervise(),
        ),
    )
    .await
    .expect("disabled identity ends supervision at once");
    let mut states = Vec::new();
    while let Some(event) = sub.try_next() {
        if let Event::LiveIdentity {
            session_id,
            identity,
        } = event
        {
            assert_eq!(session_id, "s1");
            states.push(identity);
        }
    }
    assert!(available_epochs(&states).is_empty(), "{states:?}");
    assert!(
        !started.exists(),
        "disabled identity must not spawn a worker"
    );
}

#[tokio::test]
async fn record_live_speakers_loading_is_reported_until_ready() {
    let settings = quick_settings();
    let period_ms: u64 = 20;
    let limit_ms = (settings.progress_timeout_s * 1000.0).ceil() as u64;
    let poll_ms = fast_supervise().config_poll.as_millis() as u64;
    let target_ms = (limit_ms * 7 / 4).max(limit_ms + 2 * poll_ms);
    let loading_lines = target_ms.div_ceil(period_ms);
    let period_arg = period_ms.to_string();
    let count_arg = loading_lines.to_string();
    let loading = speakers_line(&SpeakersEvent::Loading {
        diarizer: "d".into(),
        embedder: "e".into(),
        elapsed_ms: 1,
    });
    // Loading lines every 20 ms well past `progress_timeout_s + 2 * poll`:
    // signs of life, so the watchdog does not kill the worker.
    let fixture = TimingWorker::new();
    let worker = fixture.command(&[
        "--period-ms",
        &period_arg,
        "speakers",
        &count_arg,
        &loading,
        &ready_line(),
        &idle_heartbeat_line(),
    ]);
    let mut sup = SupervisedIdentity::start(worker, settings);
    sup.wait_for(Duration::from_secs(10), |s| {
        s.status == LiveIdentityStatus::Ready
    })
    .await;
    let states = sup.finish().await;
    let ready = states
        .iter()
        .position(|s| s.status == LiveIdentityStatus::Ready)
        .unwrap_or_else(|| panic!("never ready: {states:?}"));
    assert_eq!(
        states[0],
        LiveIdentityState {
            status: LiveIdentityStatus::Loading { elapsed_ms: 0 },
            epoch: 1
        }
    );
    assert!(
        states[..ready]
            .iter()
            .all(|s| s.epoch == 1 && matches!(s.status, LiveIdentityStatus::Loading { .. })),
        "{states:?}"
    );
    assert!(ready > 1, "worker-reported loading shown: {states:?}");
    assert_eq!(states[ready].epoch, 1);
    assert!(
        !states
            .iter()
            .any(|s| matches!(s.status, LiveIdentityStatus::Restarting { .. })),
        "{states:?}"
    );
    assert_eq!(states.last().unwrap().status, LiveIdentityStatus::Idle);
}

#[tokio::test]
async fn record_live_speakers_heartbeats_and_warnings_before_ready_are_no_sign_of_life() {
    let warning = speakers_line(&SpeakersEvent::Warning {
        message: "synthetic".into(),
    });
    let fixture = TimingWorker::new();
    let worker = fixture.command(&[
        "--period-ms",
        "20",
        "speakers-unready",
        &idle_heartbeat_line(),
        &warning,
    ]);
    let mut sup = SupervisedIdentity::start(worker, quick_settings());
    sup.wait_for(Duration::from_secs(10), |s| {
        s.epoch == 1
            && s.status
                == LiveIdentityStatus::Restarting {
                    reason: WorkerProblem::Silent,
                }
    })
    .await;
    let states = sup.finish().await;
    assert!(
        states.contains(&LiveIdentityState {
            status: LiveIdentityStatus::Restarting {
                reason: WorkerProblem::Silent
            },
            epoch: 1
        }),
        "{states:?}"
    );
    assert!(
        !states.iter().any(LiveIdentityState::is_available),
        "{states:?}"
    );
}

#[tokio::test]
async fn record_live_speakers_terminal_worker_problem_is_unavailable_and_never_restarted() {
    let loading = speakers_line(&SpeakersEvent::Loading {
        diarizer: "d".into(),
        embedder: "e".into(),
        elapsed_ms: 0,
    });
    let fixture = TimingWorker::new();
    for reason in [WorkerProblem::ModelMissing, WorkerProblem::InvalidSettings] {
        let unavailable = speakers_line(&SpeakersEvent::Unavailable { reason });
        for mode in ["exit1", "exit0", "linger"] {
            let spawns = tempfile::tempdir().unwrap();
            let count = spawns.path().join("spawns");
            let mut sup = SupervisedIdentity::start(
                fixture.command(&[
                    "terminal",
                    count.to_str().unwrap(),
                    mode,
                    &loading,
                    &unavailable,
                ]),
                LiveIdentitySettings::default(),
            );
            sup.wait_for(Duration::from_secs(10), |s| {
                matches!(s.status, LiveIdentityStatus::Unavailable { .. })
            })
            .await;
            sup.drain_for(Duration::from_millis(250)).await;
            let states = sup.finish().await;
            let problems: Vec<&LiveIdentityStatus> = states
                .iter()
                .map(|s| &s.status)
                .filter(|s| {
                    matches!(
                        s,
                        LiveIdentityStatus::Restarting { .. }
                            | LiveIdentityStatus::Unavailable { .. }
                    )
                })
                .collect();
            assert_eq!(
                problems,
                [&LiveIdentityStatus::Unavailable { reason }],
                "{reason:?} {mode}: {states:?}"
            );
            assert_eq!(
                std::fs::read_to_string(&count).unwrap(),
                "spawn\n",
                "{reason:?} {mode}"
            );
        }
    }
}

/// The next `live_identity` state with status `want`.
async fn next_identity(
    sub: &mut crate::bus::Subscriber,
    want: LiveIdentityStatus,
) -> LiveIdentityState {
    let found = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = sub.next().await {
            if let Event::LiveIdentity {
                identity: state, ..
            } = event
                && state.status == want
            {
                return Some(state);
            }
        }
        None
    })
    .await;
    match found {
        Ok(Some(state)) => state,
        _ => panic!("no {want:?}"),
    }
}

/// `[live] identity` turned off mid-recording stops only the companion,
/// through end of stdin; the board keeps its turns and the user's decision,
/// and later turns are track-only. Turned on again, a fresh epoch starts.
#[tokio::test]
async fn record_live_identity_toggle_stops_only_the_companion_and_resumes_with_a_new_epoch() {
    let f = fixture();
    let data_dir = f.journal_root.with_file_name("data");
    std::fs::create_dir_all(&data_dir).unwrap();
    let marks = f.journal_root.with_file_name("marks");
    let worker = TimingWorker::new().command(&[
        "--period-ms",
        "20",
        "toggle",
        marks.to_str().unwrap(),
        &ready_line(),
        &idle_heartbeat_line(),
    ]);
    let named = attribute_ok(
        &f,
        params(&shown(&f, 0), LiveAction::Name, Some("Kept Name")),
    );
    let mut sub = f.preview.bus.subscribe();
    let stop = Arc::new(Shutdown::new());
    let task = tokio::spawn(
        Arc::clone(&f.preview).supervise_with(
            WorkerCommand {
                data_dir_override: Some(data_dir.clone()),
                ..worker
            },
            f.lib.root().to_owned(),
            data_dir.clone(),
            Arc::clone(&stop),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &data_dir,
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
            fast_supervise(),
        ),
    );
    assert_eq!(
        next_identity(&mut sub, LiveIdentityStatus::Ready)
            .await
            .epoch,
        1
    );

    Config::update(&data_dir, |c| {
        c.live.identity = Some(false);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        next_identity(&mut sub, LiveIdentityStatus::Disabled)
            .await
            .epoch,
        1
    );
    assert_eq!(std::fs::read_to_string(&marks).unwrap(), "start\neof\n");
    let snapshot = f.preview.snapshot();
    assert_eq!(snapshot.identity.status, LiveIdentityStatus::Disabled);
    assert_eq!(snapshot.turns.len(), 2);
    assert_eq!(snapshot.turns[0].named, named.turn.named);
    assert!(
        read_sidecar(f.lib.root(), "s1")
            .unwrap()
            .unwrap()
            .current(&named.turn.turn_id)
            .is_some()
    );
    f.preview.on_segment(&seg(12.0, 13.0, &[]));
    let snapshot = f.preview.snapshot();
    assert_eq!(snapshot.turns.len(), 3);
    assert_eq!(snapshot.turns[2].status, LiveTurnStatus::Preview);

    Config::update(&data_dir, |c| {
        c.live.identity = Some(true);
        Ok(())
    })
    .unwrap();
    assert_eq!(
        next_identity(&mut sub, LiveIdentityStatus::Ready)
            .await
            .epoch,
        2
    );
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        f.preview.snapshot().identity.status,
        LiveIdentityStatus::Idle
    );
    assert_eq!(
        std::fs::read_to_string(&marks).unwrap(),
        "start\neof\nstart\neof\n"
    );
    assert_eq!(
        f.preview.snapshot().turns[0].named,
        named.turn.named,
        "the decision outlives the companion"
    );
}

/// The daemon validates hops with the one minimum the live-speakers driver
/// also enforces (both through `LiveIdentitySettings::validate`): a shorter
/// one is reported as invalid settings once and no worker is started (and
/// restarted) only to refuse it.
#[tokio::test]
async fn record_live_hop_below_the_driver_minimum_is_refused_before_any_worker() {
    let tmp = tempfile::tempdir().unwrap();
    let started = tmp.path().join("started");
    let bus = EventBus::new(64);
    let mut sub = bus.subscribe();
    let settings = LiveIdentitySettings {
        hop_s: 0.2,
        ..quick_settings()
    };
    let preview = LivePreview::new("s1".into(), tmp.path().join("journal"), settings, bus);
    let stop = Arc::new(Shutdown::new());
    let worker = TimingWorker::new().command(&["touch-and-fail", started.to_str().unwrap()]);
    tokio::time::timeout(
        Duration::from_secs(5),
        Arc::clone(&preview).supervise_with(
            WorkerCommand {
                data_dir_override: Some(tmp.path().join("data")),
                ..worker
            },
            tmp.path().join("library"),
            tmp.path().join("data"),
            Arc::clone(&stop),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
            fast_supervise(),
        ),
    )
    .await
    .expect("invalid settings end supervision at once");
    let state = tokio::time::timeout(Duration::from_secs(1), async {
        while let Some(event) = sub.next().await {
            if let Event::LiveIdentity {
                session_id,
                identity,
            } = event
            {
                assert_eq!(session_id, "s1");
                return identity;
            }
        }
        panic!("no identity state published");
    })
    .await
    .unwrap();
    assert_eq!(
        state,
        LiveIdentityState {
            status: LiveIdentityStatus::Unavailable {
                reason: WorkerProblem::InvalidSettings
            },
            epoch: 0
        }
    );
    assert!(!started.exists(), "no worker for settings it refuses");
}

// ---- worker → daemon chain ----

/// Labels 0.25 s blocks by dominant tone, like a window-local diarizer.
struct ToneDiarizer;

impl broscribe_models::Diarizer for ToneDiarizer {
    fn diarize(
        &self,
        samples: &[f32],
    ) -> broscribe_core::Result<Vec<broscribe_models::DiarSegment>> {
        let mut labels: Vec<u64> = Vec::new();
        let mut out: Vec<broscribe_models::DiarSegment> = Vec::new();
        for (i, chunk) in samples.chunks(4_000).enumerate() {
            let rms = (chunk.iter().map(|s| s * s).sum::<f32>() / chunk.len() as f32).sqrt();
            if rms < 1e-3 || chunk.len() < 2_000 {
                continue;
            }
            let bucket = (broscribe_models::fakes::ToneEmbedder::dominant_frequency(chunk) / 20.0)
                .round() as u64;
            let speaker = labels.iter().position(|b| *b == bucket).unwrap_or_else(|| {
                labels.push(bucket);
                labels.len() - 1
            }) as u32;
            let start = (i * 4_000) as f64 / 16_000.0;
            let end = start + chunk.len() as f64 / 16_000.0;
            match out.last_mut() {
                Some(last) if last.speaker == speaker && (last.end_s - start).abs() < 1e-9 => {
                    last.end_s = end;
                }
                _ => out.push(broscribe_models::DiarSegment {
                    start_s: start,
                    end_s: end,
                    speaker,
                }),
            }
        }
        Ok(out)
    }
}

struct FixedEvidence(Arc<broscribe_pipeline::live_identity::Evidence>);

impl broscribe_pipeline::live_identity::EvidenceSource for FixedEvidence {
    fn current(
        &mut self,
    ) -> broscribe_core::Result<Arc<broscribe_pipeline::live_identity::Evidence>> {
        Ok(Arc::clone(&self.0))
    }
}

#[test]
fn record_live_worker_windows_drive_board_turns() {
    use broscribe_ipc::live::SpeakersStart;
    use broscribe_pipeline::live_identity::{Driver, Evidence, SpeakerModels};
    let tmp = tempfile::tempdir().unwrap();
    let mut journal =
        JournalWriter::create(tmp.path(), "s1", SessionMeta::default(), 5.0, 1).unwrap();
    journal
        .begin_segment(CaptureTrack::System, 0, None, 48_000, 0)
        .unwrap();
    let mut driver = Driver::new(&SpeakersStart {
        session_id: "s1".into(),
        journal_dir: journal.dir().to_owned(),
        epoch: 1,
        settings: LiveIdentitySettings::default(),
    })
    .unwrap();
    let embedder = broscribe_models::fakes::ToneEmbedder::new("tone", 16);
    let models = SpeakerModels {
        diarizer: &ToneDiarizer,
        embedder: &embedder,
    };
    let mut evidence = FixedEvidence(Arc::new(Evidence {
        fingerprint: "e1".into(),
        ..Default::default()
    }));
    let mut board = PreviewBoard::new("s1", LiveIdentitySettings::default());
    // The ASR segment arrives before speaker analysis covers it.
    let turn = board.ingest_segment(&seg(2.0, 4.0, &[(2.0, 3.0), (3.1, 4.0)]), &names);
    assert_eq!(turn.status, LiveTurnStatus::Preview);
    let tone: Vec<f32> = (0..48_000)
        .map(|i| (0.3 * (2.0 * std::f64::consts::PI * 200.0 * i as f64 / 48_000.0).sin()) as f32)
        .collect();
    let mut revisions = Vec::new();
    for second in 0..15u64 {
        journal
            .append(CaptureTrack::System, second * 1_000_000_000, &tone)
            .unwrap();
        if (second + 1).is_multiple_of(5) {
            driver
                .step(&models, &mut evidence, &|_| {}, &mut |event| {
                    if let SpeakersEvent::Window(w) = &event {
                        for t in board.ingest_window(w, &names) {
                            revisions.push((t.turn_id, t.revision));
                        }
                    }
                    Ok(())
                })
                .unwrap();
        }
    }
    let after = board.turn(&turn.turn_id).unwrap();
    assert_eq!(after.status, LiveTurnStatus::Voice);
    assert_eq!(after.epoch, 1);
    assert_eq!(after.evidence, "e1");
    assert!(after.voice.is_some());
    // Revised once when covered, not on every later window of the voice.
    assert_eq!(
        revisions
            .iter()
            .filter(|(id, _)| *id == turn.turn_id)
            .count(),
        1
    );
}

#[test]
fn wire_turns_and_snapshots_omit_words_while_board_retains_them_for_alignment() {
    let names = |_: &str| None;
    let mut board = PreviewBoard::new("s-wire", LiveIdentitySettings::default());

    // Segment with word timestamps spanning two different diarized speakers:
    // word-level alignment must still classify it as Mixed while every wire
    // copy omits `words`.
    let segment = seg(0.0, 2.0, &[(0.0, 0.9), (1.1, 2.0)]);
    assert_eq!(segment.words.len(), 2);
    let ingested = board.ingest_segment(&segment, &names);
    assert!(ingested.words.is_empty(), "wire LiveTurn must omit words");
    assert_eq!(
        board.turn(&ingested.turn_id).unwrap().words.len(),
        2,
        "PreviewBoard must retain words internally for alignment"
    );

    let window = SpeakerWindow {
        epoch: 1,
        track: Track::System,
        from_sample: 0,
        to_sample: sample(2.0),
        spans: vec![
            SpeakerSpan {
                from_sample: 0,
                to_sample: sample(1.0),
                voice: 1,
                overlap: false,
                from: None,
                to: None,
            },
            SpeakerSpan {
                from_sample: sample(1.0),
                to_sample: sample(2.0),
                voice: 2,
                overlap: false,
                from: None,
                to: None,
            },
        ],
        voices: vec![],
        evidence: "e1".into(),
        elapsed_ms: 10,
        behind: false,
    };
    let changed = board.ingest_window(&window, &names);
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].status, LiveTurnStatus::Unresolved);
    assert_eq!(changed[0].unresolved, Some(UnresolvedReason::Mixed));
    assert!(changed[0].words.is_empty());

    let snapshot = board.snapshot();
    assert_eq!(snapshot.turns.len(), 1);
    assert!(snapshot.turns[0].words.is_empty());
    let snap_json = serde_json::to_string(&snapshot).unwrap();
    assert!(!snap_json.contains("\"words\""));

    // LivePreview bus publication omits words on the serialized JSON wire line.
    let bus = EventBus::new(16);
    let sub = bus.subscribe();
    let preview = LivePreview::new(
        "s-wire".into(),
        std::path::PathBuf::from("/synthetic/journal"),
        LiveIdentitySettings::default(),
        bus,
    );
    preview.on_segment(&segment);
    let event = sub.try_next().expect("LiveTurn published");
    let line = event.to_line().unwrap();
    assert!(!line.contains("\"words\""), "wire event had words: {line}");
    let Event::LiveTurn(turn) = event else {
        panic!("expected LiveTurn, got {event:?}");
    };
    assert!(turn.words.is_empty());
}

#[test]
fn record_live_reader_rejection_withdraws_across_tracks_and_expires_old_picker() {
    use broscribe_core::SpeakerId;
    use broscribe_core::schema::{
        Assignment, Meeting, Person, Segment, Source, Speaker, Strength, Voiceprint,
        VoiceprintKind, VoiceprintSource,
    };

    let f = fixture();
    let ana = Person::new(f.lib.new_person_id(), "Ana Example");
    let mut source_meeting = Meeting::new(
        f.lib.new_meeting_id().unwrap(),
        Source::Recording,
        broscribe_core::schema::now(),
    );
    let mut s1 = Speaker::new(SpeakerId::new(1).unwrap(), "system");
    s1.assignment = Assignment::Auto;
    s1.person_id = Some(ana.id.clone());
    s1.clean_speech = vec![[0.0, 2.0]];
    source_meeting.speakers.push(s1);
    source_meeting.segments.push(Segment::new(
        0,
        "system",
        Some(SpeakerId::new(1).unwrap()),
        0.0,
        2.0,
        "Synthetic line.",
    ));
    let mut cap_vp = Voiceprint {
        id: "vp-ana-cap".into(),
        model: "tone".into(),
        dim: 2,
        vector_b64: broscribe_core::schema::encode_vector(&[1.0, 0.0]),
        source: VoiceprintSource {
            meeting_id: Some(source_meeting.id.clone()),
            ..VoiceprintSource::new(VoiceprintKind::Captions, 0.0, 2.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: broscribe_core::schema::now(),
    };
    cap_vp
        .source
        .set_speaker(&source_meeting, SpeakerId::new(1).unwrap());
    ops::with_index(&f.lib, |tx, index| {
        tx.save_person(&ana)?;
        index.upsert_person(tx, &ana)?;
        tx.create_meeting_dir(&source_meeting)?;
        tx.save_meeting(&source_meeting)?;
        index.upsert_meeting(tx, &source_meeting)?;
        tx.upsert_voiceprints(&ana.id, vec![cap_vp])
    })
    .unwrap();

    // Show a System-track suggestion backed solely by Ana's Confirmed Captions sample.
    let fp_before = evidence_fingerprint_tolerant(&f.lib).unwrap();
    f.preview.on_segment(&seg_on(Track::Mic, 2.0, 4.0));
    f.preview.on_window(&window(
        1,
        0.0,
        10.0,
        &[Span(1.0, 4.0, 0, false)],
        &[(0, Some(ana.id.as_str()))],
        &fp_before,
    ));
    let sys_turn = f
        .preview
        .snapshot()
        .turns
        .into_iter()
        .find(|t| t.track == Track::System && t.from_sample == sample(1.0))
        .expect("system turn shown");
    assert_eq!(
        sys_turn
            .suggestion
            .as_ref()
            .map(|s| s.person.person_id.as_str()),
        Some(ana.id.as_str())
    );
    let old_confirm = params(&sys_turn, LiveAction::Confirm, Some(ana.id.as_str()));

    // Clone the board state into a second preview to also test cross-track
    // withdrawal on the next Microphone window independently of daemon Confirm.
    let mut cross_board = PreviewBoard::new("s1", LiveIdentitySettings::default());
    let names_lib = f.lib.clone();
    let names = |id: &str| name_of(Some(&names_lib), id);
    cross_board.ingest_segment(&seg(1.0, 4.0, &[]), &names);
    cross_board.ingest_segment(&seg_on(Track::Mic, 2.0, 4.0), &names);
    cross_board.ingest_window(
        &window(
            1,
            0.0,
            10.0,
            &[Span(1.0, 4.0, 0, false)],
            &[(0, Some(ana.id.as_str()))],
            &fp_before,
        ),
        &names,
    );
    assert!(
        cross_board
            .snapshot()
            .turns
            .iter()
            .find(|t| t.track == Track::System)
            .unwrap()
            .suggestion
            .is_some()
    );

    // Reject Ana in `source_meeting` without touching `voiceprints.json` bytes.
    let ana_vp_path = f.lib.person_dir(&ana.id).join(paths::VOICEPRINTS_JSON);
    let ana_vp_before = std::fs::read(&ana_vp_path).unwrap();
    ops::with_index(&f.lib, |tx, index| {
        ops::reject_suggestion(
            tx,
            index,
            &source_meeting.id,
            SpeakerId::new(1).unwrap(),
            Some(ana.id.as_str()),
            "tone",
            None,
        )
    })
    .unwrap();
    assert_eq!(std::fs::read(&ana_vp_path).unwrap(), ana_vp_before);
    let fp_after = evidence_fingerprint_tolerant(&f.lib).unwrap();
    assert_ne!(
        fp_after, fp_before,
        "reader-source rejection must change shared live fingerprint"
    );

    // (a) Before any next window arrives, Confirm with the old picker MUST fail
    // (`stale_revision` after `refresh_evidence` drops the suggestion and bumps
    // turn revision) and withdraw the old suggestion on the board.
    let err = attribute(&f.lib, &f.journal_root, &f.preview, old_confirm, || Ok(())).unwrap_err();
    assert_eq!(err.code, STALE_REVISION);
    assert_eq!(f.preview.snapshot().evidence, fp_after);
    let refreshed_sys = f
        .preview
        .snapshot()
        .turns
        .into_iter()
        .find(|t| t.track == Track::System && t.from_sample == sample(1.0))
        .unwrap();
    assert!(refreshed_sys.suggestion.is_none());

    // (b) On the other board, a Microphone-track window carrying `fp_after`
    // withdraws the System-track suggestion across tracks.
    let mut mic_window = window(1, 0.0, 10.0, &[Span(2.0, 4.0, 1, false)], &[], &fp_after);
    mic_window.track = Track::Mic;
    let changed = cross_board.ingest_window(&mic_window, &names);
    assert!(
        changed
            .iter()
            .any(|t| t.track == Track::System && t.suggestion.is_none()),
        "microphone window with new evidence must withdraw system suggestion"
    );
    assert!(
        cross_board
            .snapshot()
            .turns
            .iter()
            .find(|t| t.track == Track::System)
            .unwrap()
            .suggestion
            .is_none()
    );
}

#[test]
fn record_live_actions_succeed_with_unrelated_unreadable_voiceprints_and_expire_on_repair() {
    use broscribe_core::schema::{Person, Strength, Voiceprint, VoiceprintKind, VoiceprintSource};

    let f = fixture();
    let ana = Person::new(f.lib.new_person_id(), "Ana Example");
    let bia = Person::new(f.lib.new_person_id(), "Bia Example");
    let make_vp = |id: &str, v: &[f32]| Voiceprint {
        id: id.into(),
        model: "tone".into(),
        dim: 2,
        vector_b64: broscribe_core::schema::encode_vector(v),
        source: VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 2.0),
        device: None,
        strength: Strength::Confirmed,
        created_at: broscribe_core::schema::now(),
    };
    ops::with_index(&f.lib, |tx, index| {
        tx.save_person(&ana)?;
        index.upsert_person(tx, &ana)?;
        tx.save_person(&bia)?;
        index.upsert_person(tx, &bia)?;
        tx.upsert_voiceprints(&ana.id, vec![make_vp("vp-ana", &[1.0, 0.0])])?;
        tx.upsert_voiceprints(&bia.id, vec![make_vp("vp-bia", &[0.0, 1.0])])
    })
    .unwrap();

    // Replace unrelated Ana's voiceprints.json with a directory (file-level I/O error).
    let ana_vp_path = f.lib.person_dir(&ana.id).join(paths::VOICEPRINTS_JSON);
    let ana_vp_bytes = std::fs::read(&ana_vp_path).unwrap();
    std::fs::remove_file(&ana_vp_path).unwrap();
    std::fs::create_dir(&ana_vp_path).unwrap();

    // Unchanged unreadable profile produces a stable deterministic fingerprint
    // so alternating System/Mic windows keep Bia's healthy suggestion intact.
    let fp_deg_1 = evidence_fingerprint_tolerant(&f.lib).unwrap();
    let fp_deg_2 = evidence_fingerprint_tolerant(&f.lib).unwrap();
    assert_eq!(fp_deg_1, fp_deg_2);

    f.preview.on_segment(&seg_on(Track::Mic, 2.0, 4.0));
    f.preview.on_window(&window(
        1,
        0.0,
        10.0,
        &[Span(1.0, 4.0, 0, false), Span(6.0, 8.0, 0, false)],
        &[(0, Some(bia.id.as_str()))],
        &fp_deg_1,
    ));
    let mut mic_window = window(1, 0.0, 10.0, &[Span(2.0, 4.0, 1, false)], &[], &fp_deg_2);
    mic_window.track = Track::Mic;
    f.preview.on_window(&mic_window);

    let turn0 = f
        .preview
        .snapshot()
        .turns
        .into_iter()
        .find(|t| t.track == Track::System && t.from_sample == sample(1.0))
        .unwrap();
    assert_eq!(
        turn0
            .suggestion
            .as_ref()
            .map(|s| s.person.person_id.as_str()),
        Some(bia.id.as_str()),
        "alternating mic window must not drop healthy Bia suggestion while Ana is unreadable"
    );

    // 1) Healthy Confirm (Bia) succeeds while unrelated Ana is unreadable.
    let confirmed = attribute_ok(
        &f,
        params(&turn0, LiveAction::Confirm, Some(bia.id.as_str())),
    );
    assert_eq!(
        confirmed.turn.named.as_ref().map(|p| p.person_id.as_str()),
        Some(bia.id.as_str())
    );

    // 2) Clear succeeds while unrelated Ana is unreadable.
    let cleared = attribute_ok(&f, params(&confirmed.turn, LiveAction::Clear, None));
    assert!(cleared.turn.named.is_none());

    // 3) Name (creating a brand-new person, exercising post-creation refresh)
    // succeeds while unrelated Ana is unreadable.
    let mic_turn = f
        .preview
        .snapshot()
        .turns
        .into_iter()
        .find(|t| t.track == Track::Mic)
        .unwrap();
    let named = attribute_ok(
        &f,
        params(&mic_turn, LiveAction::Name, Some("Synthetic Newcomer")),
    );
    assert!(named.created_person_id.is_some());

    // Re-publish a healthy Bia suggestion on turn1 under the current degraded
    // fingerprint, then repair Ana's voiceprints.json: old picker MUST expire.
    let fp_deg_after = evidence_fingerprint_tolerant(&f.lib).unwrap();
    assert_ne!(fp_deg_after, fp_deg_1);
    f.preview.on_window(&window(
        1,
        0.0,
        10.0,
        &[Span(6.0, 8.0, 2, false)],
        &[(2, Some(bia.id.as_str()))],
        &fp_deg_after,
    ));
    let turn1 = f
        .preview
        .snapshot()
        .turns
        .into_iter()
        .find(|t| t.track == Track::System && t.from_sample == sample(6.0))
        .unwrap();
    let stale_picker = params(&turn1, LiveAction::Confirm, Some(bia.id.as_str()));

    std::fs::remove_dir(&ana_vp_path).unwrap();
    std::fs::write(&ana_vp_path, &ana_vp_bytes).unwrap();
    let fp_repaired = evidence_fingerprint_tolerant(&f.lib).unwrap();
    assert_ne!(fp_repaired, fp_deg_after);
    let err = attribute(&f.lib, &f.journal_root, &f.preview, stale_picker, || Ok(())).unwrap_err();
    assert_eq!(err.code, STALE_REVISION);
    assert_eq!(f.preview.snapshot().evidence, fp_repaired);

    // Counter-check: unreadable `.forgotten/` entry remains strictly fail-closed.
    let forgotten = f.lib.root().join(ops::FORGOTTEN_DIR);
    std::fs::create_dir_all(&forgotten).unwrap();
    std::fs::create_dir(forgotten.join("0000000000000000")).unwrap();
    assert!(evidence_fingerprint_tolerant(&f.lib).is_err());
    let turn_now = shown(&f, 0);
    assert!(
        attribute(
            &f.lib,
            &f.journal_root,
            &f.preview,
            params(&turn_now, LiveAction::Name, Some("Blocked By Tombstone")),
            || Ok(())
        )
        .is_err()
    );
}

#[cfg(unix)]
#[test]
fn record_live_incomplete_meeting_branch_refuses_worker_and_daemon_attribution() {
    use broscribe_core::schema::{
        Assignment, Meeting, Person, ProcessingStatus, Segment, Source, Speaker, Strength,
        Voiceprint, VoiceprintKind, VoiceprintSource, encode_vector,
    };
    use broscribe_core::{SpeakerId, paths};
    use broscribe_pipeline::live_identity::{EvidenceSource, LibraryEvidence};
    use std::os::unix::fs::PermissionsExt;

    struct RestoreMode(std::path::PathBuf, u32);
    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }

    let f = fixture();
    let ana = Person::new(f.lib.new_person_id(), "Ana Branch");
    let started = chrono::DateTime::parse_from_rfc3339("2026-05-15T10:00:00Z").unwrap();
    let mut source = Meeting::new(f.lib.new_meeting_id().unwrap(), Source::Recording, started);
    source.processing.status = ProcessingStatus::Done;
    let mut sp = Speaker::new(SpeakerId::new(1).unwrap(), "system");
    sp.assignment = Assignment::Auto;
    sp.person_id = Some(ana.id.clone());
    sp.clean_speech = vec![[0.0, 2.0]];
    source.speakers.push(sp);
    source.segments.push(Segment::new(
        0,
        "system",
        Some(SpeakerId::new(1).unwrap()),
        0.0,
        2.0,
        "Caption source line.",
    ));
    let mut cap_vp = Voiceprint {
        id: "vp-ana-cap-branch".into(),
        model: "tone".into(),
        dim: 2,
        vector_b64: encode_vector(&[1.0, 0.0]),
        source: VoiceprintSource {
            meeting_id: Some(source.id.clone()),
            ..VoiceprintSource::new(VoiceprintKind::Captions, 0.0, 2.0)
        },
        device: None,
        strength: Strength::Confirmed,
        created_at: broscribe_core::schema::now(),
    };
    cap_vp
        .source
        .set_speaker(&source, SpeakerId::new(1).unwrap());

    ops::with_index(&f.lib, |tx, index| {
        tx.save_person(&ana)?;
        index.upsert_person(tx, &ana)?;
        tx.create_meeting_dir(&source)?;
        tx.save_meeting(&source)?;
        index.upsert_meeting(tx, &source)?;
        tx.upsert_voiceprints(&ana.id, vec![cap_vp])
    })
    .unwrap();

    // Save the un-rejected bytes, then reject Ana in the canonical 2026/05
    // copy, then place the stale un-rejected duplicate in accessible 2026/06.
    let canonical_dir = f.lib.meeting_dir(&source.id).unwrap();
    let unrejected_bytes = std::fs::read(canonical_dir.join(paths::MEETING_JSON)).unwrap();
    ops::with_index(&f.lib, |tx, index| {
        ops::reject_suggestion(
            tx,
            index,
            &source.id,
            SpeakerId::new(1).unwrap(),
            Some(ana.id.as_str()),
            "tone",
            None,
        )
    })
    .unwrap();
    let dup_dir = f
        .lib
        .root()
        .join("2026")
        .join("06")
        .join(format!("2026-06-15-older-copy-{}", source.id.short_hex()));
    std::fs::create_dir_all(&dup_dir).unwrap();
    std::fs::write(dup_dir.join(paths::MEETING_JSON), &unrejected_bytes).unwrap();

    // Make month branch 2026/05 (holding the canonical rejection) inaccessible
    // while 2026/06's older un-rejected duplicate remains readable.
    let month_05 = f.lib.root().join("2026").join("05");
    let orig_mode = std::fs::metadata(&month_05).unwrap().permissions().mode();
    let _guard = RestoreMode(month_05.clone(), orig_mode);
    std::fs::set_permissions(&month_05, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read_dir(&month_05).is_ok() {
        // Privileged user (e.g. root) bypasses 0o000 directory permissions.
        return;
    }

    // Both the shared live fingerprint, the live worker (`LibraryEvidence`),
    // and daemon attribution MUST fail closed instead of accepting the
    // incomplete scan.
    assert!(
        evidence_fingerprint_tolerant(&f.lib).is_err(),
        "incomplete meeting discovery must not produce a verifiable live fingerprint"
    );
    let mut worker = LibraryEvidence::new(f.lib.clone(), None, "tone");
    assert!(
        worker.current().is_err(),
        "live worker must refuse incomplete meeting discovery"
    );
    let turn0 = shown(&f, 0);
    let err = attribute(
        &f.lib,
        &f.journal_root,
        &f.preview,
        params(&turn0, LiveAction::Name, Some("Blocked By Branch")),
        || Ok(()),
    )
    .unwrap_err();
    assert_ne!(
        err.code, STALE_REVISION,
        "daemon attribution must fail closed on incomplete meeting discovery, not stale_revision"
    );

    // Restoring branch permissions recovers cleanly and sees the rejection in 2026/05.
    drop(_guard);
    let fp = evidence_fingerprint_tolerant(&f.lib).unwrap();
    assert!(!fp.is_empty());
    let ev = worker.current().unwrap();
    assert_eq!(ev.fingerprint, fp);
    assert!(
        !ev.people.iter().any(|p| p.person_id == ana.id),
        "restored scan sees the rejection in 2026/05"
    );
    f.preview
        .on_window(&window(1, 0.0, 10.0, &[Span(1.0, 4.0, 0, false)], &[], &fp));
    let turn_recovered = shown(&f, 0);
    let named = attribute_ok(
        &f,
        params(&turn_recovered, LiveAction::Name, Some("Recovered Name")),
    );
    assert!(named.created_person_id.is_some());
}

#[test]
fn record_live_person_md_corruption_and_repair_invalidates_degraded_picker() {
    use broscribe_core::paths;
    use broscribe_core::schema::{
        Person, Strength, Voiceprint, VoiceprintKind, VoiceprintSource, encode_vector,
    };
    use broscribe_pipeline::live_identity::{EvidenceSource, LibraryEvidence};

    let f = fixture();
    let ana = Person::new(f.lib.new_person_id(), "Ana Live Meta");
    let bia = Person::new(f.lib.new_person_id(), "Bia Live Meta");
    let make_vp = |id: &str, vec: &[f32]| Voiceprint {
        id: id.into(),
        model: "tone".into(),
        dim: 2,
        vector_b64: encode_vector(vec),
        source: VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 2.0),
        device: None,
        strength: Strength::Confirmed,
        created_at: broscribe_core::schema::now(),
    };
    ops::with_index(&f.lib, |tx, index| {
        tx.save_person(&ana)?;
        index.upsert_person(tx, &ana)?;
        tx.save_person(&bia)?;
        index.upsert_person(tx, &bia)?;
        tx.upsert_voiceprints(&ana.id, vec![make_vp("vp-ana", &[1.0, 0.0])])?;
        tx.upsert_voiceprints(&bia.id, vec![make_vp("vp-bia", &[0.0, 1.0])])
    })
    .unwrap();

    let mut worker = LibraryEvidence::new(f.lib.clone(), None, "tone");
    let healthy = worker.current().unwrap();
    assert_eq!(healthy.people.len(), 2);

    // Corrupt competitor Bia's `person.md` in place (still a regular file,
    // voiceprints untouched). Both worker and live fingerprint must rotate.
    let bia_md = f.lib.person_dir(&bia.id).join(paths::PERSON_MD);
    let valid_bia_md = std::fs::read(&bia_md).unwrap();
    std::fs::write(&bia_md, "---\nid: [\n---\n").unwrap();

    let degraded = worker.current().unwrap();
    assert_ne!(
        degraded.fingerprint, healthy.fingerprint,
        "corrupting person.md in place must rotate the live evidence fingerprint"
    );
    assert_eq!(degraded.people.len(), 1);
    assert_eq!(degraded.people[0].person_id, ana.id);

    // Open a Confirm picker for Ana during degradation.
    f.preview.on_window(&window(
        1,
        0.0,
        10.0,
        &[Span(1.0, 4.0, 0, false)],
        &[(0, Some(ana.id.as_str()))],
        &degraded.fingerprint,
    ));
    let turn0 = shown(&f, 0);
    assert_eq!(
        turn0
            .suggestion
            .as_ref()
            .map(|s| s.person.person_id.as_str()),
        Some(ana.id.as_str())
    );
    let stale_picker = params(&turn0, LiveAction::Confirm, Some(ana.id.as_str()));

    // Directory-replaced `person.md` keeps a stable deterministic marker and
    // stays usable until repaired.
    std::fs::remove_file(&bia_md).unwrap();
    std::fs::create_dir(&bia_md).unwrap();
    let fp_dir_1 = evidence_fingerprint_tolerant(&f.lib).unwrap();
    let fp_dir_2 = evidence_fingerprint_tolerant(&f.lib).unwrap();
    assert_eq!(fp_dir_1, fp_dir_2);
    assert_ne!(fp_dir_1, degraded.fingerprint);
    std::fs::remove_dir(&bia_md).unwrap();

    // Repair Bia's `person.md` in place: the live fingerprint rotates back and
    // the daemon MUST reject the old Confirm picker opened while degraded.
    std::fs::write(&bia_md, &valid_bia_md).unwrap();
    let repaired = worker.current().unwrap();
    assert_eq!(repaired.fingerprint, healthy.fingerprint);
    assert_ne!(repaired.fingerprint, degraded.fingerprint);
    assert_eq!(repaired.people.len(), 2);

    let err = attribute(&f.lib, &f.journal_root, &f.preview, stale_picker, || Ok(())).unwrap_err();
    assert_eq!(err.code, STALE_REVISION);
    assert_eq!(f.preview.snapshot().evidence, repaired.fingerprint);
}
