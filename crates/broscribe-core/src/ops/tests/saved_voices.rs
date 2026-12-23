use super::*;

/// Ana is speaker 1 and Bia speaker 3. Speaker 2 talks at 2-4 s inside Ana's
/// first line, Ana is silent at 32-40 s, and her line at 64-66 s was Bia's.
fn mixed_meeting() -> Meeting {
    let mut m = meeting(MA, 1, (1..=3).map(|n| Speaker::new(sid(n), "t0")).collect());
    m.segments = [
        (1, 0.0, 6.0),
        (1, 10.0, 20.0),
        (1, 30.0, 32.0),
        (1, 40.0, 42.0),
        (3, 50.0, 52.0),
        (1, 60.0, 64.0),
        (1, 64.0, 66.0),
        (1, 66.0, 70.0),
        (3, 90.0, 92.0),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (speaker, start, end))| Segment {
        end,
        ..seg(i as u32, speaker, start, &format!("Line {i}"))
    })
    .collect();
    let speech = [
        [0.0, 2.0],
        [4.0, 6.0],
        [10.0, 20.0],
        [30.0, 32.0],
        [40.0, 42.0],
    ];
    m.speakers[0].clean_speech = [&speech[..], &[[60.0, 70.0]]].concat();
    m.speakers[1].clean_speech = vec![[2.0, 4.0]];
    m.speakers[2].clean_speech = vec![[50.0, 52.0], [90.0, 92.0]];
    for (speaker, person) in [(0, ANA), (2, BIA)] {
        m.speakers[speaker].person_id = Some(pid(person));
        m.speakers[speaker].assignment = Assignment::Confirmed;
    }
    give_line(&mut m, 6, BIA);
    give_line(&mut m, 8, ANA);
    m
}

fn give_line(m: &mut Meeting, segment: usize, person: &str) {
    let line = segment_fingerprint(&m.segments[segment]);
    m.utterance_people.push(schema::UtterancePerson {
        track: line.track,
        start: line.start,
        end: line.end,
        text_sha256: line.text_sha256,
        person_id: pid(person),
        at: schema::now(),
        live_decision: None,
    });
}

fn source(m: &Meeting, kind: VoiceprintKind, start: f64, end: f64) -> VoiceprintSource {
    let mut source = confirmed_print(&pid(ANA), &basis(0), 0.0).source;
    (source.kind, source.start, source.end) = (kind, start, end);
    (source.meeting_id, source.sha256) = (Some(m.id.clone()), None);
    if kind != VoiceprintKind::Hint {
        source.set_speaker(m, sid(1));
    }
    source
}

/// A library where Ana has one confirmed sample from each of `sources`.
fn library(m: &Meeting, sources: &[VoiceprintSource]) -> (TempDir, Library) {
    let people = [(ANA, "Ana Example"), (BIA, "Bia Example")];
    let people = people.map(|(id, name)| (Person::new(pid(id), name), vec![]));
    let (tmp, lib) = setup(people.into(), vec![m.clone()]);
    let prints = sources.iter().enumerate().map(|(i, source)| Voiceprint {
        id: format!("vp-{i:02}"),
        source: source.clone(),
        ..confirmed_print(&pid(ANA), &basis(0), 0.0)
    });
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), prints.collect()))
        .unwrap();
    (tmp, lib)
}

fn doubts(lib: &Library) -> Vec<(SavedVoiceDoubt, Option<[f64; 2]>)> {
    let found = check_saved_voices(lib, None, MODEL).unwrap();
    found.samples.iter().map(|s| (s.doubt, s.stretch)).collect()
}

#[test]
fn saved_voices_are_checked_against_their_meeting() {
    use SavedVoiceDoubt::{OtherVoice, Pause, Unchecked};
    use VoiceprintKind::{Auto, Confirmation, Hint, LiveConfirmation};
    let m = mixed_meeting();
    let mut two_tracks = m.clone();
    two_tracks.tracks = ["t0", "t1"]
        .map(|id| schema::Track {
            id: id.into(),
            role: schema::TrackRole::Participant,
        })
        .into();
    // The voice at 2-4 s has a line here, and the user joined it with Ana's.
    let mut joined = m.clone();
    joined.segments[0].end = 2.0;
    joined.segments.push(seg(9, 2, 2.0, "Line 9"));
    joined.segments.push(seg(10, 1, 4.0, "Line 10"));
    joined.speaker_groups = vec![SpeakerGroup {
        id: "G1".into(),
        kept: sid(1),
        members: vec![sid(2)],
        origin: GroupOrigin::User,
        at: schema::now(),
    }];
    let on = |track: &str, start, end| VoiceprintSource {
        speaker_track: Some(track.into()),
        ..source(&m, Hint, start, end)
    };
    let mut elsewhere = source(&m, Confirmation, 10.0, 20.0);
    elsewhere.meeting_id = Some(mid(MB));
    let mut replaced = source(&m, Confirmation, 10.0, 20.0);
    replaced.sha256 = Some("ab".repeat(32));
    let mut turns = source(&m, Auto, 0.0, 42.0);
    turns.ranges = vec![[0.0, 2.0], [10.0, 20.0], [40.0, 42.0]];
    // Each sample, the meeting it is read with and what the check says.
    let cases = [
        // A corrected line, a voice without words, a long silence.
        (
            source(&m, Confirmation, 60.0, 70.0),
            &m,
            Some((OtherVoice, Some([64.0, 66.0]))),
        ),
        (
            source(&m, LiveConfirmation, 0.0, 6.0),
            &m,
            Some((OtherVoice, Some([2.0, 4.0]))),
        ),
        (
            source(&m, Confirmation, 30.0, 42.0),
            &m,
            Some((Pause, Some([32.0, 40.0]))),
        ),
        (source(&m, Confirmation, 0.0, 6.0), &joined, None),
        // Two seconds of twelve are no reason to ask.
        (source(&m, Confirmation, 10.0, 22.0), &m, None),
        (turns, &m, None),
        // A hint is refuted by a name the user gave, and only there.
        (
            source(&m, Hint, 50.0, 52.0),
            &m,
            Some((OtherVoice, Some([50.0, 52.0]))),
        ),
        (source(&m, Hint, 0.0, 6.0), &m, None),
        (source(&m, Hint, 90.0, 92.0), &m, None),
        (
            source(&m, Hint, 50.0, 52.0),
            &two_tracks,
            Some((Unchecked, None)),
        ),
        (
            on("t0", 50.0, 52.0),
            &two_tracks,
            Some((OtherVoice, Some([50.0, 52.0]))),
        ),
        (on("t1", 50.0, 52.0), &two_tracks, None),
        // Its meeting is gone, or has another recording now.
        (elsewhere, &m, Some((Unchecked, None))),
        (replaced, &m, Some((Unchecked, None))),
    ];
    for (i, (sample, meeting, expected)) in cases.into_iter().enumerate() {
        let (_tmp, lib) = library(meeting, &[sample]);
        assert_eq!(doubts(&lib), Vec::from_iter(expected), "case {i}");
    }

    // What naming learns today is never in doubt.
    let evidence = UserSpeakerEvidence::of(&m);
    let learned: Vec<_> = learnable_speech(&m, sid(1))
        .into_iter()
        .filter(|&(a, b)| evidence.allows_sample(sid(1), &pid(ANA), a, b))
        .map(|(a, b)| source(&m, Confirmation, a, b))
        .collect();
    let (_tmp, lib) = library(&m, &learned);
    let found = check_saved_voices(&lib, Some(&pid(ANA)), MODEL).unwrap();
    assert_eq!((found.checked, found.samples), (5, vec![]));
}

#[test]
fn a_kept_saved_voice_stays_kept_until_its_doubt_changes() {
    let mut m = mixed_meeting();
    let (_tmp, lib) = library(&m, &[source(&m, VoiceprintKind::Confirmation, 60.0, 70.0)]);
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let ana = pid(ANA);
    let sample = || {
        let found = check_saved_voices(&lib, Some(&ana), MODEL).unwrap();
        found.samples.into_iter().next().unwrap()
    };
    let keep = |decision: &SampleOutlierDecision| {
        with_index(&lib, |tx, index| {
            record_review_edit(tx, index, MODEL, |tx, _| {
                keep_sample_outlier(tx, decision, &config)
            })
        })
    };
    let first = sample().decision;
    let mut undo = keep(&first).unwrap().1.unwrap();
    assert!(!sample().is_open());
    undo.replay(&lib, false).unwrap();
    assert!(sample().is_open());
    undo.replay(&lib, true).unwrap();
    assert!(!sample().is_open());
    lib.write(|tx| reopen_sample_outlier(tx, &ana, &first.sample_id, MODEL))
        .unwrap();
    assert!(sample().is_open());

    keep(&first).unwrap();
    give_line(&mut m, 7, BIA);
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    assert!(sample().is_open());
    assert_eq!(keep(&first).err().unwrap().code(), "invalid_input");
    keep(&sample().decision).unwrap();
    lib.write(|tx| remove_voice_sample(tx, &ana, &first.sample_id))
        .unwrap();
    assert!(identity_checks::read_kept(&lib, &ana).unwrap().is_empty());
}
