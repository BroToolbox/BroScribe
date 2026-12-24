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

type Doubt = Option<(SavedVoiceDoubt, Option<[f64; 2]>)>;

/// What the check says about each sample, read with its meeting.
fn assert_doubts<const N: usize>(cases: [(&str, VoiceprintSource, &Meeting, Doubt); N]) {
    let mut wrong = Vec::new();
    for (name, sample, meeting, expected) in cases {
        let (_tmp, lib) = library(meeting, &[sample]);
        let found = check_saved_voices(&lib, None, MODEL).unwrap();
        let unchecked = matches!(expected, Some((SavedVoiceDoubt::Unchecked, _)));
        let doubt = found.samples.first().map(|s| (s.doubt, s.stretch));
        if doubt != expected || found.checked != usize::from(!unchecked) {
            wrong.push((name, doubt, found.checked));
        }
    }
    assert_eq!(wrong, []);
}

fn two_tracks(m: &Meeting) -> Meeting {
    let track = |id: &str| schema::Track {
        id: id.into(),
        role: schema::TrackRole::Participant,
    };
    Meeting {
        tracks: ["t0", "t1"].map(track).into(),
        ..m.clone()
    }
}

#[test]
fn a_saved_voice_is_in_doubt_only_where_naming_would_refuse_it() {
    use SavedVoiceDoubt::{OtherVoice, Pause};
    use VoiceprintKind::{Auto, Confirmation, LiveConfirmation};
    let m = mixed_meeting();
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
    // Six turns of Ana, each with the next speaker's first word 0.1 s early.
    let mut talk = m.clone();
    talk.utterance_people.clear();
    talk.segments.clear();
    talk.speakers
        .iter_mut()
        .for_each(|s| s.clean_speech.clear());
    for i in 0..6 {
        let at = f64::from(i) * 20.0;
        for (speaker, start, end) in [(1, at, at + 9.8), (2, at + 9.9, at + 19.0)] {
            let line = seg(i * 2 + speaker, speaker, start, "Line");
            talk.segments.push(Segment { end, ..line });
        }
        talk.speakers[0].clean_speech.push([at, at + 10.0]);
        talk.speakers[1].clean_speech.push([at + 10.0, at + 19.0]);
    }
    let mut turns = source(&talk, Auto, 0.0, 110.0);
    turns.ranges = (0..6)
        .map(|i| [i as f32 * 20.0, i as f32 * 20.0 + 10.0])
        .collect();
    // A track taken as one voice has no saved speech, only lines.
    let mut alone = m.clone();
    alone.speakers.truncate(1);
    alone.speakers[0].clean_speech.clear();
    alone.segments = vec![seg(0, 1, 1.0, "Line")];
    // Two people at once are nobody's line.
    let mut both = alone.clone();
    both.segments = vec![seg(0, 1, 0.0, "Line"), seg(1, 1, 18.0, "Line")];
    both.segments.push(Segment {
        speaker: None,
        end: 12.0,
        speech_overlap: vec![[8.0, 12.0]],
        ..seg(2, 1, 8.0, "Line")
    });
    both.speakers[0].clean_speech = vec![[0.0, 8.0], [12.0, 20.0]];
    let mut both_hers = both.clone();
    give_line(&mut both_hers, 2, ANA);
    // An analysis from before saved speech: only lines tell the voices apart.
    let mut older = m.clone();
    older.utterance_people.clear();
    older
        .speakers
        .iter_mut()
        .for_each(|s| s.clean_speech.clear());
    older.segments = vec![
        seg(0, 1, 0.0, "Line"),
        seg(1, 3, 2.0, "Line"),
        seg(2, 1, 4.0, "Line"),
    ];
    // After a reprocess the sample's speaker is another one, whom the user
    // named Bia. Found by its record, or by its seconds.
    let mut of_bia = source(&m, Confirmation, 50.0, 52.0);
    of_bia.set_speaker(&m, sid(3));
    let mut found_by_range = of_bia.clone();
    found_by_range.speaker_namespace = "earlier".into();
    let mut guessed = m.clone();
    guessed.speakers[2].assignment = Assignment::Auto;
    let mut refused = m.clone();
    refused.speakers[2].assignment = Assignment::None;
    refused.speakers[2].person_id = None;
    refused.speakers[2].rejected_person_ids = vec![pid(ANA)];

    let sample = |start, end| source(&m, Confirmation, start, end);
    let doubt = |doubt, start, end| Some((doubt, Some([start, end])));
    let live = source(&m, LiveConfirmation, 0.0, 6.0);
    assert_doubts([
        (
            "corrected line",
            sample(60.0, 70.0),
            &m,
            doubt(OtherVoice, 64.0, 66.0),
        ),
        ("voice without words", live, &m, doubt(OtherVoice, 2.0, 4.0)),
        (
            "two voices at once",
            sample(0.0, 20.0),
            &both,
            doubt(OtherVoice, 8.0, 12.0),
        ),
        (
            "two voices, her line",
            sample(0.0, 20.0),
            &both_hers,
            doubt(OtherVoice, 8.0, 12.0),
        ),
        (
            "a line in an older meeting",
            sample(0.0, 6.0),
            &older,
            doubt(OtherVoice, 2.0, 4.0),
        ),
        (
            "a speaker now named Bia",
            of_bia.clone(),
            &m,
            doubt(OtherVoice, 50.0, 52.0),
        ),
        (
            "the same by its seconds",
            found_by_range,
            &m,
            doubt(OtherVoice, 50.0, 52.0),
        ),
        ("only guessed to be Bia", of_bia.clone(), &guessed, None),
        (
            "said not to be Ana",
            of_bia,
            &refused,
            doubt(OtherVoice, 50.0, 52.0),
        ),
        (
            "a hint says nothing of that",
            source(&m, VoiceprintKind::Hint, 50.0, 52.0),
            &refused,
            None,
        ),
        (
            "long silence",
            sample(30.0, 42.0),
            &m,
            doubt(Pause, 32.0, 40.0),
        ),
        ("two seconds of twelve", sample(10.0, 22.0), &m, None),
        ("a breath at the end", sample(30.9, 32.45), &m, None),
        ("joined voice", sample(0.0, 6.0), &joined, None),
        ("early first words", turns, &talk, None),
        (
            "one voice, few words",
            source(&alone, Auto, 0.0, 4.0),
            &alone,
            None,
        ),
    ]);
}

#[test]
fn a_saved_voice_of_unknown_origin_is_never_accused() {
    use SavedVoiceDoubt::{OtherVoice, Unchecked};
    use VoiceprintKind::{Confirmation, Hint};
    let mut m = mixed_meeting();
    let digest = |c: &str| Some(c.repeat(64));
    m.recording = Some(schema::Recording {
        sha256: "c".repeat(64),
        source_sha256: digest("a"),
        ..serde_json::from_value(serde_json::json!({
            "state": "available", "handling": "copy", "path": "audio.m4a",
            "sha256": "", "bytes": 1,
        }))
        .unwrap()
    });
    let two = two_tracks(&m);
    // Bia's line at 50-52 s, under each digest and track mark.
    let hint = |sha256: Option<String>, track: Option<&str>| VoiceprintSource {
        sha256,
        speaker_track: track.map(Into::into),
        ..source(&m, Hint, 50.0, 52.0)
    };
    let mut gone = source(&m, Confirmation, 10.0, 20.0);
    gone.meeting_id = Some(mid(MB));
    // From an earlier analysis: the track that has a line there is a guess.
    let mut earlier = source(&m, Confirmation, 50.0, 52.0);
    earlier.speaker_namespace = "earlier".into();
    earlier.speaker_track = None;
    let other = Some((OtherVoice, Some([50.0, 52.0])));
    let unchecked = Some((Unchecked, None));
    assert_doubts([
        ("only track", hint(None, None), &m, other),
        ("the copy", hint(digest("c"), None), &m, other),
        ("the original file", hint(digest("a"), None), &m, other),
        ("another recording", hint(digest("b"), None), &m, unchecked),
        ("marked track", hint(None, Some("t0")), &two, other),
        ("the other track", hint(None, Some("t1")), &two, None),
        ("unmarked track", hint(None, None), &two, unchecked),
        ("earlier analysis", earlier, &two, unchecked),
        ("meeting gone", gone, &m, unchecked),
        // Only a name the user gave refutes a hint.
        ("unnamed voice", source(&m, Hint, 0.0, 6.0), &m, None),
        ("line given to her", source(&m, Hint, 90.0, 92.0), &m, None),
    ]);
}

fn keep(lib: &Library, sample: &SavedVoice, model: &str) -> Result<Option<ReviewEdit>> {
    let mut config = Config::default();
    config.profile.speaker_embedding = model.into();
    let decision = SampleOutlierDecision {
        person_id: sample.person_id.clone(),
        sample_id: sample.sample_id.clone(),
        revision: sample.revision.clone().unwrap_or_default(),
    };
    let kept = with_index(lib, |tx, index| {
        record_review_edit(tx, index, model, |tx, _| {
            keep_sample_outlier(tx, &decision, &config)
        })
    });
    kept.map(|((), edit)| edit)
}

fn only_sample(lib: &Library, model: &str) -> SavedVoice {
    let mut found = check_saved_voices(lib, None, model).unwrap().samples;
    assert_eq!(found.len(), 1);
    found.remove(0)
}

#[test]
fn a_kept_saved_voice_stays_kept_until_its_doubt_changes() {
    let mut m = mixed_meeting();
    // An unnamed voice inside Ana's sample.
    let (_tmp, lib) = library(&m, &[source(&m, VoiceprintKind::Confirmation, 0.0, 6.0)]);
    let ana = pid(ANA);
    let first = only_sample(&lib, MODEL);
    let mut undo = keep(&lib, &first, MODEL).unwrap().unwrap();
    assert!(only_sample(&lib, MODEL).kept);
    assert!(keep(&lib, &first, MODEL).unwrap().is_none());
    undo.replay(&lib, false).unwrap();
    assert!(!only_sample(&lib, MODEL).kept);
    undo.replay(&lib, true).unwrap();

    // The same seconds, but now the user says whose they are.
    m.speakers[1].person_id = Some(pid(BIA));
    m.speakers[1].assignment = Assignment::Confirmed;
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    let named = only_sample(&lib, MODEL);
    assert_eq!((named.stretch, named.kept), (first.stretch, false));
    let stale = keep(&lib, &first, MODEL).err().unwrap();
    assert_eq!(stale.code(), "invalid_input");
    keep(&lib, &named, MODEL).unwrap();
    lib.write(|tx| remove_voice_sample(tx, &ana, &first.sample_id))
        .unwrap();
    assert!(identity_checks::read_kept(&lib, &ana).unwrap().is_empty());
}

#[test]
fn a_correction_anywhere_in_a_kept_sample_opens_it_again() {
    let mut m = mixed_meeting();
    // Ana is silent at 32-40 s. Her first words before it are a line apart.
    m.segments[2].end = 30.4;
    let rest = seg(9, 1, 30.4, "Line 9");
    m.segments.push(Segment { end: 32.0, ..rest });
    let (_tmp, lib) = library(&m, &[source(&m, VoiceprintKind::Confirmation, 30.0, 42.0)]);
    let pause = only_sample(&lib, MODEL);
    keep(&lib, &pause, MODEL).unwrap();
    assert!(only_sample(&lib, MODEL).kept);
    give_line(&mut m, 2, BIA);
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    let now = only_sample(&lib, MODEL);
    assert_eq!((now.doubt, now.stretch), (pause.doubt, pause.stretch));
    assert!(!now.kept);
    assert!(keep(&lib, &pause, MODEL).is_err());
}

/// A hint names no speaker, so its doubt says nothing of its owner's name.
#[test]
fn a_kept_hint_opens_again_when_its_owner_is_confirmed() {
    let mut m = mixed_meeting();
    m.segments = vec![
        seg(0, 1, 0.0, "Line"),
        seg(1, 1, 2.0, "Line"),
        seg(2, 3, 4.0, "Line"),
    ];
    m.utterance_people.clear();
    m.speakers.iter_mut().for_each(|s| s.clean_speech.clear());
    let ana = std::mem::replace(&mut m.speakers[0], Speaker::new(sid(1), "t0"));
    let (_tmp, lib) = library(&m, &[source(&m, VoiceprintKind::Hint, 0.0, 6.0)]);
    let first = only_sample(&lib, MODEL);
    keep(&lib, &first, MODEL).unwrap();
    m.speakers[0].person_id = ana.person_id;
    m.speakers[0].assignment = ana.assignment;
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    let now = only_sample(&lib, MODEL);
    assert_eq!((now.stretch, now.kept), (first.stretch, false));
    assert!(keep(&lib, &first, MODEL).is_err());
}

/// Undo gives back exactly what a removal took: a sample its meeting
/// contradicts, its copy on an earlier voice model and the Keep on it.
#[test]
fn undo_returns_a_removed_sample_its_meeting_contradicts() {
    let m = mixed_meeting();
    let ana = pid(ANA);
    for (kind, left) in [(VoiceprintKind::Confirmation, 1), (VoiceprintKind::Auto, 0)] {
        // Bia's line at 64-66 s is inside.
        let sample = source(&m, kind, 60.0, 70.0);
        let (_tmp, lib) = library(&m, &[sample.clone(), sample]);
        lib.write(|tx| {
            let mut prints = tx.library().load_voiceprints(&ana)?;
            prints.embeddings[0].model = "earlier".into();
            tx.save_voiceprints(&prints)
        })
        .unwrap();
        keep(&lib, &only_sample(&lib, MODEL), MODEL).unwrap();
        let saved = || {
            let prints = lib.load_voiceprints(&ana).unwrap();
            let kept = identity_checks::read_kept(&lib, &ana).unwrap();
            (prints, kept)
        };
        let before = saved();
        let (_, undo) = with_index(&lib, |tx, index| {
            record_review_edit(tx, index, MODEL, |tx, _| {
                remove_voice_sample(tx, &ana, "vp-01")
            })
        })
        .unwrap();
        assert_eq!(saved().0.embeddings.len(), left, "{kind:?}");
        let mut undo = undo.unwrap();
        undo.replay(&lib, false).unwrap();
        assert_eq!(saved().0.embeddings, before.0.embeddings, "{kind:?}");
        assert_eq!(saved().1, before.1, "{kind:?}");
        assert!(only_sample(&lib, MODEL).kept);
        undo.replay(&lib, true).unwrap();
        assert_eq!(saved().0.embeddings.len(), left, "{kind:?}");
    }
}

/// Removing a hint takes along its copy on another voice model, but never a
/// sample that can be another voice at the same seconds.
#[test]
fn only_the_same_audio_goes_with_a_removed_hint() {
    use VoiceprintKind::{Auto, Confirmation, Hint};
    let m = mixed_meeting();
    let two = two_tracks(&m);
    // One the hints do not name: theirs cannot be read.
    let mut other = m.clone();
    other.id = mid(MB);
    for (meeting, kind, tracks, copies) in [
        (&m, Hint, [None, None], 1),
        (&m, Hint, [None, Some("t0")], 1),
        (&two, Hint, [Some("t0"), Some("t0")], 1),
        (&two, Hint, [Some("t0"), Some("t1")], 0),
        (&two, Hint, [None, Some("t0")], 0),
        (&two, Hint, [None, None], 0),
        (&other, Hint, [Some("t0"), Some("t0")], 1),
        (&other, Hint, [None, Some("t0")], 0),
        // A confirmation leaves a removal record, so its copy can stay.
        (&m, Confirmation, [Some("t0"), Some("t0")], 0),
        // An unconfirmed automatic sample is made again from its meeting.
        (&m, Auto, [Some("t0"), Some("t0")], 0),
    ] {
        let sample = |track: Option<&str>| VoiceprintSource {
            speaker_track: track.map(Into::into),
            ..source(&m, kind, 10.0, 20.0)
        };
        let (_tmp, lib) = library(meeting, &tracks.map(sample));
        let ana = pid(ANA);
        lib.write(|tx| {
            let mut prints = tx.library().load_voiceprints(&ana)?;
            prints.embeddings[0].model = "earlier".into();
            for print in prints.embeddings.iter_mut().filter(|_| kind == Auto) {
                print.strength = Strength::Weak;
            }
            tx.save_voiceprints(&prints)
        })
        .unwrap();
        let preview = remove_voice_sample_preview(&lib, &ana, "vp-01").unwrap();
        assert_eq!(preview.copies, copies, "{kind:?} {tracks:?}");
        lib.write(|tx| remove_voice_sample(tx, &ana, "vp-01"))
            .unwrap();
        let left = lib.load_voiceprints(&ana).unwrap().embeddings;
        assert_eq!(left.len(), 1 - copies, "{kind:?} {tracks:?}");
    }
}

/// A sample can also sound like nobody Ana's other recordings hold. One Keep
/// answers both checks, or neither.
#[test]
fn one_keep_answers_both_checks_of_a_sample_or_neither() {
    let mut m = mixed_meeting();
    let mut sources = vec![source(&m, VoiceprintKind::Confirmation, 60.0, 70.0)];
    for id in [MB, MC, MD] {
        let mut elsewhere = source(&m, VoiceprintKind::Confirmation, 0.0, 2.0);
        elsewhere.meeting_id = Some(mid(id));
        sources.push(elsewhere);
    }
    let (_tmp, lib) = library(&m, &sources);
    let ana = pid(ANA);
    lib.write(|tx| {
        let mut prints = tx.library().load_voiceprints(&ana)?;
        prints.embeddings[0].vector_b64 = schema::encode_vector(&basis(1));
        tx.save_voiceprints(&prints)
    })
    .unwrap();
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let shown = || {
        let sound = identity_checks(&lib, None, &config)
            .unwrap()
            .sample_outliers;
        let saved = check_saved_voices(&lib, None, MODEL).unwrap().samples;
        let saved = saved.into_iter().find(|s| s.sample_id == "vp-00").unwrap();
        let saved = SampleOutlierDecision {
            person_id: ana.clone(),
            sample_id: saved.sample_id,
            revision: saved.revision.unwrap(),
        };
        [sound[0].decision(), saved]
    };
    let keep = |decisions: &[SampleOutlierDecision]| {
        with_index(&lib, |tx, index| {
            record_review_edit(tx, index, MODEL, |tx, _| {
                keep_sample(tx, decisions, &config)
            })
        })
    };
    let kept = || identity_checks::read_kept(&lib, &ana).unwrap().len();

    let old = shown();
    give_line(&mut m, 7, BIA);
    lib.write(|tx| tx.save_meeting(&m)).unwrap();
    assert_eq!(old[0], shown()[0]);
    assert!(keep(&old).is_err());
    assert_eq!(kept(), 0);
    // Remove asks for both as well, and that neither was kept meanwhile.
    let [sound, line] = shown();
    let open =
        |decisions: &[SampleOutlierDecision]| check_sample_open(&lib, decisions, &config).is_ok();
    let both = [sound.clone(), line.clone()];
    assert!(open(&both) && !open(&old));
    for one in [&sound, &line] {
        let mut undo = keep(std::slice::from_ref(one)).unwrap().1.unwrap();
        assert!(!open(&both));
        undo.replay(&lib, false).unwrap();
    }
    let mut undo = keep(&both).unwrap().1.unwrap();
    assert_eq!(kept(), 2);
    undo.replay(&lib, false).unwrap();
    assert_eq!(kept(), 0);
    // With a reference less nothing sounds different any more.
    lib.write(|tx| {
        let mut prints = tx.library().load_voiceprints(&ana)?;
        prints.embeddings.pop();
        tx.save_voiceprints(&prints)
    })
    .unwrap();
    assert!(!open(&both) && open(&[line]));
}

#[test]
fn a_meeting_that_cannot_be_read_is_counted_and_one_that_is_gone_is_not() {
    let m = mixed_meeting();
    let sample = source(&m, VoiceprintKind::Confirmation, 10.0, 20.0);
    let mut gone = sample.clone();
    gone.meeting_id = Some(mid(MB));
    let (_tmp, lib) = library(&m, &[sample.clone(), sample, gone]);
    let found = || {
        let found = check_saved_voices(&lib, None, MODEL).unwrap();
        (
            found.checked,
            found.samples.len(),
            found.unreadable_meetings,
        )
    };
    assert_eq!(found(), (2, 1, 0));
    let dirs = lib.list_meeting_dirs().unwrap();
    std::fs::write(dirs[0].join("meeting.json"), "{").unwrap();
    assert_eq!(found(), (0, 3, 1));
}

#[test]
fn reopening_a_kept_saved_voice_leaves_other_models_alone() {
    let m = mixed_meeting();
    let (_tmp, lib) = library(&m, &[source(&m, VoiceprintKind::Confirmation, 0.0, 6.0)]);
    let ana = pid(ANA);
    lib.write(|tx| {
        let mut prints = tx.library().load_voiceprints(&ana)?;
        let copy = Voiceprint {
            id: "vp-other".into(),
            model: "other".into(),
            ..prints.embeddings[0].clone()
        };
        prints.embeddings.push(copy);
        tx.save_voiceprints(&prints)
    })
    .unwrap();
    for model in [MODEL, "other"] {
        keep(&lib, &only_sample(&lib, model), model).unwrap();
    }
    lib.write(|tx| reopen_identification(tx, &ana, None, None, MODEL))
        .unwrap();
    assert!(!only_sample(&lib, MODEL).kept);
    lib.write(|tx| reopen_sample_outlier(tx, &ana, "vp-other", MODEL))
        .unwrap();
    assert!(only_sample(&lib, "other").kept);
    lib.write(|tx| reopen_sample_outlier(tx, &ana, "vp-other", "other"))
        .unwrap();
    assert!(!only_sample(&lib, "other").kept);
}

#[test]
fn saved_voices_read_each_meeting_once_and_keep_only_its_own() {
    use crate::library::meeting_reads;
    let m = mixed_meeting();
    let mut other = m.clone();
    other.id = mid(MB);
    let sources = [&m, &other].map(|m| source(m, VoiceprintKind::Confirmation, 0.0, 6.0));
    let (_tmp, lib) = library(&m, &sources);
    lib.write(|tx| {
        tx.create_meeting_dir(&other)?;
        tx.save_meeting(&other)?;
        let prints = tx.library().load_voiceprints(&pid(ANA))?.embeddings;
        tx.upsert_voiceprints(&pid(BIA), prints)
    })
    .unwrap();
    let before = meeting_reads();
    let found = check_saved_voices(&lib, None, MODEL).unwrap().samples;
    assert_eq!((found.len(), meeting_reads() - before), (4, 2));
    let before = meeting_reads();
    let stopped = check_saved_voices_while(&lib, None, MODEL, || {
        let wanted = meeting_reads() == before;
        wanted
            .then_some(())
            .ok_or(Error::Internal("stopped".into()))
    });
    assert!(stopped.is_err());
    assert_eq!(meeting_reads() - before, 1);
    let decision = SampleOutlierDecision {
        person_id: found[0].person_id.clone(),
        sample_id: found[0].sample_id.clone(),
        revision: found[0].revision.clone().unwrap(),
    };
    let mut config = Config::default();
    config.profile.speaker_embedding = MODEL.into();
    let before = meeting_reads();
    lib.write(|tx| keep_sample_outlier(tx, &decision, &config))
        .unwrap();
    assert_eq!(meeting_reads() - before, 1);
}
