use super::*;

const MD: &str = "m-0000d4";
const CAI: &str = "p-c3c3c3";
const DAN: &str = "p-d4d4d4";

fn named(speaker: u32, person: &str) -> Speaker {
    let mut s = spk(speaker, None);
    s.assignment = Assignment::Confirmed;
    s.person_id = Some(pid(person));
    s
}

fn groups(lib: &Library) -> Vec<IdentityGroup> {
    let entries = review_queue(lib, None).unwrap();
    let mut files = ReviewFiles::new(lib);
    identity_review::identity_groups_using(lib, &entries, MODEL, None, &mut files).unwrap()
}

#[test]
fn batches_rank_by_distinct_meetings_and_include_only_selected_occurrences() {
    let mut a = meeting(
        MA,
        1,
        vec![
            spk(1, Some(basis(0))),
            spk(2, Some(basis(0))),
            spk(9, Some(basis(1))),
        ],
    );
    a.speakers[2].talk_s = 50.0;
    let b = meeting(MB, 2, vec![spk(1, Some(basis(0)))]);
    let c = meeting(MC, 3, vec![spk(1, Some(basis(0)))]);
    let d = meeting(MD, 4, vec![named(1, BIA)]);
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(BIA), "Bia Example"), Vec::new())],
        vec![a, b, c, d],
    );
    let rows = groups(&lib);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].meeting_count, 3);
    assert_eq!(rows[0].occurrences.len(), 4);
    assert_eq!(rows[1].occurrences[0].speaker_id, sid(9));
    let batch = IdentifyBatch {
        person: "Ana Example".into(),
        occurrences: rows[0]
            .occurrences
            .iter()
            .filter(|o| o.meeting_id != mid(MC))
            .cloned()
            .collect(),
    };
    let out = with_index(&lib, |tx, index| {
        identify_batch(tx, index, &batch, MODEL, None)
    })
    .unwrap();
    assert_eq!(out.meeting_count, 2);
    assert_eq!(out.named.len(), 3);
    for o in &batch.occurrences {
        let m = lib.load_meeting(&o.meeting_id).unwrap();
        assert_eq!(
            m.speaker(o.speaker_id).unwrap().named_person(),
            Some(&out.person_id)
        );
    }
    assert_eq!(
        lib.load_meeting(&mid(MC)).unwrap().speakers[0].assignment,
        Assignment::None
    );
    assert_eq!(
        lib.load_meeting(&mid(MD)).unwrap().speakers[0].person_id,
        Some(pid(BIA))
    );
    assert!(
        with_index(&lib, |tx, index| identify_batch(
            tx, index, &batch, MODEL, None
        ))
        .is_err()
    );
}

#[test]
fn batch_checks_current_decisions_and_the_selected_profile_before_writing() {
    let a = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
    let b = meeting(MB, 2, vec![spk(1, Some(basis(0)))]);
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![a, b],
    );
    let batch = IdentifyBatch {
        person: ANA.into(),
        occurrences: groups(&lib)[0].occurrences.clone(),
    };
    let mut b = lib.load_meeting(&mid(MB)).unwrap();
    b.speakers[0].rejected_person_ids.push(pid(ANA));
    lib.write(|tx| tx.save_meeting(&b)).unwrap();
    for shown in [
        batch,
        IdentifyBatch {
            person: ANA.into(),
            occurrences: groups(&lib)[0].occurrences.clone(),
        },
    ] {
        assert!(
            with_index(&lib, |tx, index| identify_batch(
                tx, index, &shown, MODEL, None
            ))
            .is_err()
        );
        assert_eq!(
            lib.load_meeting(&mid(MA)).unwrap().speakers[0].assignment,
            Assignment::None
        );
    }
}

#[test]
fn naming_a_recurring_voice_reads_no_other_waiting_meeting() {
    let reads = |others: u32| {
        let waiting = (0..others).map(|n| {
            let voice = spk(1, Some(basis(1 + n as usize % 3)));
            meeting(&format!("m-0f000{n}"), 3 + n, vec![voice])
        });
        let same = [MA, MB].map(|id| meeting(id, 1, vec![spk(1, Some(basis(0)))]));
        let (_tmp, lib) = setup(
            vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
            same.into_iter().chain(waiting).collect(),
        );
        let batch = IdentifyBatch {
            person: ANA.into(),
            occurrences: groups(&lib)
                .into_iter()
                .map(|group| group.occurrences)
                .find(|voices| voices[0].meeting_id == mid(MA))
                .unwrap(),
        };
        let before = crate::library::meeting_reads();
        let out = with_index(&lib, |tx, index| {
            identify_batch(tx, index, &batch, MODEL, None)
        })
        .unwrap();
        assert_eq!(out.named.len(), 2);
        crate::library::meeting_reads() - before
    };
    assert_eq!(reads(6), reads(0));
}

/// One voice, which only matches those within 25 degrees of it.
fn voice_at(id: &str, degrees: f32, talk_s: f64) -> Meeting {
    let angle = degrees.to_radians();
    let mut voice = spk(1, Some(vec![angle.cos(), angle.sin()]));
    voice.talk_s = talk_s;
    meeting(id, 1, vec![voice])
}

/// Names Review's group with MA's voice, which holds exactly `voices`.
fn batch_with_ma(lib: &Library, voices: [&str; 2]) -> IdentifyBatch {
    let occurrences = groups(lib)
        .into_iter()
        .map(|group| group.occurrences)
        .find(|group| group.iter().any(|voice| voice.meeting_id == mid(MA)))
        .unwrap();
    let ids: Vec<_> = occurrences.iter().map(|o| o.meeting_id.clone()).collect();
    assert_eq!(ids, voices.map(mid));
    IdentifyBatch {
        person: ANA.into(),
        occurrences,
    }
}

fn name_batch(lib: &Library, batch: &IdentifyBatch) -> Result<IdentifyOutcome> {
    with_index(lib, |tx, index| {
        identify_batch(tx, index, batch, MODEL, None)
    })
}

/// Naming `old` is refused and saves nothing; naming `now` works.
fn assert_regrouped(lib: &Library, old: &IdentifyBatch, now: &IdentifyBatch) {
    let saved = || {
        let voices = lib.load_voiceprints(&pid(ANA)).unwrap().embeddings.len();
        (
            [MA, MB].map(|id| lib.load_meeting(&mid(id)).unwrap()),
            voices,
        )
    };
    let before = saved();
    assert_eq!(name_batch(lib, old).unwrap_err().code(), "invalid_input");
    assert_eq!(saved(), before);
    assert_eq!(name_batch(lib, now).unwrap().named.len(), 2);
}

#[test]
fn a_settled_profile_regroups_the_voices_before_the_index_knows() {
    let mut bia = Person::new(pid(BIA), "Bia Example");
    bia.needs_review = true;
    let mut c = voice_at(MC, 0.0, 40.0);
    c.speakers[0].assignment = Assignment::Auto;
    c.speakers[0].person_id = Some(pid(BIA));
    let ana = Person::new(pid(ANA), "Ana Example");
    let (_tmp, lib) = setup(
        vec![(ana, Vec::new()), (bia.clone(), Vec::new())],
        vec![
            c,
            voice_at(MD, 20.0, 30.0),
            voice_at(MA, 40.0, 20.0),
            voice_at(MB, 60.0, 10.0),
        ],
    );
    let old = batch_with_ma(&lib, [MA, MB]);
    // The profile is settled, so its voice leaves Review and frees MD.
    bia.needs_review = false;
    lib.write(|tx| tx.save_person(&bia)).unwrap();
    assert_regrouped(&lib, &old, &batch_with_ma(&lib, [MD, MA]));
}

#[test]
fn a_meeting_the_index_does_not_list_still_groups_its_voice() {
    let library = |meetings: &[&Meeting]| {
        setup(
            vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
            meetings.iter().map(|m| (*m).clone()).collect(),
        )
    };
    let d = voice_at(MD, 20.0, 30.0);
    let [a, b] = [voice_at(MA, 40.0, 20.0), voice_at(MB, 60.0, 10.0)];
    let (_tmp, whole) = library(&[&d, &a, &b]);
    let now = batch_with_ma(&whole, [MD, MA]);
    for remade in [false, true] {
        let (_tmp, lib) = library(&[&a, &b]);
        let old = batch_with_ma(&lib, [MA, MB]);
        // Its save was cut short, or the index was made again since.
        lib.write(|tx| {
            tx.create_meeting_dir(&d)?;
            tx.save_meeting(&d)
        })
        .unwrap();
        if remade {
            std::fs::remove_dir_all(lib.root().join(".index")).unwrap();
            with_index(&lib, |tx, index| {
                index.upsert_meeting(tx, &a)?;
                index.upsert_meeting(tx, &b)
            })
            .unwrap();
        }
        assert_regrouped(&lib, &old, &now);
    }
}

#[test]
fn index_evidence_that_cannot_be_read_leaves_the_group_to_the_files() {
    let same = |id, day| meeting(id, day, vec![spk(1, Some(basis(0)))]);
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![same(MA, 1), same(MB, 2)],
    );
    let batch = IdentifyBatch {
        person: ANA.into(),
        occurrences: groups(&lib).remove(0).occurrences,
    };
    rusqlite::Connection::open(Index::path(lib.root()))
        .unwrap()
        .execute("UPDATE speakers SET review_evidence = '1'", [])
        .unwrap();
    assert_eq!(name_batch(&lib, &batch).unwrap().named.len(), 2);
}

#[test]
fn batch_skips_the_occurrence_with_a_different_saved_line_name() {
    let a = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
    let mut b = meeting(MB, 2, vec![spk(1, Some(basis(0)))]);
    let line = segment_fingerprint(&b.segments[0]);
    b.utterance_people.push(schema::UtterancePerson {
        track: line.track,
        start: line.start,
        end: line.end,
        text_sha256: line.text_sha256,
        person_id: pid(BIA),
        at: schema::now(),
        live_decision: None,
    });
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![a, b],
    );
    let batch = IdentifyBatch {
        person: ANA.into(),
        occurrences: groups(&lib)[0].occurrences.clone(),
    };
    assert_eq!(batch.occurrences.len(), 2);
    let out = with_index(&lib, |tx, index| {
        identify_batch(tx, index, &batch, MODEL, None)
    })
    .unwrap();
    assert_eq!(out.meeting_count, 1);
    assert_eq!(out.skipped_conflicts.len(), 1);
    assert_eq!(out.skipped_conflicts[0].meeting_id, mid(MB));
    let b = lib.load_meeting(&mid(MB)).unwrap();
    assert_eq!(b.speakers[0].assignment, Assignment::None);
    assert!(b.review_notes.is_empty());
    let people = crate::render::PeopleLookup::new(lib.list_people().unwrap());
    assert!(visible_review_notes(&b, &people).any(|(_, note)| {
        note.text.contains("Ana Example") && note.text.contains("Bia Example")
    }));
    assert!(
        !lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .iter()
            .any(|p| p.source.meeting_id.as_ref() == Some(&mid(MB)))
    );
}

#[test]
fn batch_with_new_name_rebinds_skipped_conflict_candidate_to_created_person_id() {
    let a = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
    let mut b = meeting(MB, 2, vec![spk(1, Some(basis(0)))]);
    let line = segment_fingerprint(&b.segments[0]);
    b.utterance_people.push(schema::UtterancePerson {
        track: line.track,
        start: line.start,
        end: line.end,
        text_sha256: line.text_sha256,
        person_id: pid(BIA),
        at: schema::now(),
        live_decision: None,
    });
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(BIA), "Bia Example"), Vec::new())],
        vec![a, b],
    );
    let batch = IdentifyBatch {
        person: "Cara Example".into(),
        occurrences: groups(&lib)[0].occurrences.clone(),
    };
    assert_eq!(batch.occurrences.len(), 2);
    let out = with_index(&lib, |tx, index| {
        identify_batch(tx, index, &batch, MODEL, None)
    })
    .unwrap();
    assert_eq!(out.meeting_count, 1);
    assert_eq!(out.skipped_conflicts.len(), 1);
    let b = lib.load_meeting(&mid(MB)).unwrap();
    let conflict = b.speakers[0]
        .identity_conflict
        .as_ref()
        .expect("conflict noted on skipped speaker");
    assert_eq!(conflict.candidate.as_ref(), Some(&out.person_id));
    let people = crate::render::PeopleLookup::new(lib.list_people().unwrap());
    let notes: Vec<String> = visible_review_notes(&b, &people)
        .map(|(_, note)| note.text.clone())
        .collect();
    assert!(
        notes.iter().any(|text| text.contains("Cara Example")
            && text.contains("Bia Example")
            && !text.contains("someone")),
        "expected both created and existing names without 'someone': {notes:?}"
    );
}

#[test]
fn merge_people_strips_stranded_weak_auto_samples_on_conflicts_and_resumed_merges() {
    // MA: S1 Auto(source) with keep in rejected_person_ids (weak Auto + confirmed Captions).
    let mut ma = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
    ma.speakers[0].assignment = Assignment::Auto;
    ma.speakers[0].person_id = Some(pid(ANA));
    ma.speakers[0].rejected_person_ids.push(pid(BIA));

    // MB: S1 Auto(source) grouped with S2 having keep in rejected_person_ids (cleared by guard).
    let mut mb = meeting(MB, 2, vec![spk(1, Some(basis(1))), spk(2, Some(basis(2)))]);
    mb.speakers[0].assignment = Assignment::Auto;
    mb.speakers[0].person_id = Some(pid(ANA));
    mb.speakers[0].talk_s = 20.0;
    mb.speakers[1].rejected_person_ids.push(pid(BIA));
    mb.speaker_groups.push(schema::SpeakerGroup::new(
        sid(1),
        [sid(2)],
        schema::GroupOrigin::User,
    ));

    // MC: S1 Auto(source) with contradictory line correction for CAI (cleared by guard).
    let mut mc = meeting(MC, 3, vec![spk(1, Some(basis(3)))]);
    mc.speakers[0].assignment = Assignment::Auto;
    mc.speakers[0].person_id = Some(pid(ANA));
    let mc_line = segment_fingerprint(&mc.segments[0]);
    mc.utterance_people.push(schema::UtterancePerson {
        track: mc_line.track,
        start: mc_line.start,
        end: mc_line.end,
        text_sha256: mc_line.text_sha256,
        person_id: pid(CAI),
        at: schema::now(),
        live_decision: None,
    });

    // MD: S1 Auto(source) with NO conflicts -> valid Auto sample stays on keep.
    let mut md = meeting(MD, 4, vec![spk(1, Some(basis(4)))]);
    md.speakers[0].assignment = Assignment::Auto;
    md.speakers[0].person_id = Some(pid(ANA));

    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
            (Person::new(pid(CAI), "Cai Example"), Vec::new()),
        ],
        vec![ma.clone(), mb.clone(), mc.clone(), md.clone()],
    );

    let ma_auto = weak_sample(&ma, sid(1), &pid(ANA)).unwrap().unwrap();
    let mut ma_cap = new_voiceprint(
        &pid(ANA),
        MODEL,
        &ma,
        &basis(0),
        0.0,
        2.0,
        VoiceprintKind::Captions,
        Strength::Confirmed,
    );
    ma_cap.source.set_speaker(&ma, sid(1));
    let mb_auto = weak_sample(&mb, sid(1), &pid(ANA)).unwrap().unwrap();
    let mc_auto = weak_sample(&mc, sid(1), &pid(ANA)).unwrap().unwrap();
    let mut mc_cap = new_voiceprint(
        &pid(ANA),
        MODEL,
        &mc,
        &basis(3),
        0.0,
        2.0,
        VoiceprintKind::Captions,
        Strength::Confirmed,
    );
    mc_cap.source.set_speaker(&mc, sid(1));
    let md_auto = weak_sample(&md, sid(1), &pid(ANA)).unwrap().unwrap();
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &pid(ANA),
            vec![ma_auto, ma_cap, mb_auto, mc_auto, mc_cap, md_auto],
        )
    })
    .unwrap();

    let pair = PersonPair::new(pid(ANA), pid(BIA));
    let request = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
    };
    let (_, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        })
    })
    .unwrap();

    let keep_prints = lib.load_voiceprints(&pid(BIA)).unwrap().embeddings;
    let has_meeting_kind = |id: &str, kind: VoiceprintKind| {
        keep_prints
            .iter()
            .any(|p| p.source.meeting_id.as_ref() == Some(&mid(id)) && p.source.kind == kind)
    };
    assert!(
        !has_meeting_kind(MA, VoiceprintKind::Auto),
        "MA rejected weak Auto stripped"
    );
    assert!(
        has_meeting_kind(MA, VoiceprintKind::Captions),
        "MA rejected-only Confirmed Captions preserved"
    );
    assert!(
        !has_meeting_kind(MB, VoiceprintKind::Auto),
        "MB group-rejected weak Auto stripped"
    );
    assert!(
        !has_meeting_kind(MC, VoiceprintKind::Auto),
        "MC line-conflict weak Auto stripped"
    );
    assert!(
        !has_meeting_kind(MC, VoiceprintKind::Captions),
        "MC line-conflict Confirmed Captions stripped"
    );
    assert!(
        has_meeting_kind(MD, VoiceprintKind::Auto),
        "MD valid weak Auto kept"
    );

    // Load samples for another meeting: MA's preserved Confirmed Captions is
    // excluded while rejected, so only MD's valid Auto sample loads.
    let pool = load_person_samples(&lib, MODEL).unwrap();
    let bia_samples = pool
        .for_meeting(&mid(ME))
        .iter()
        .find(|p| p.person_id == pid(BIA))
        .expect("MD weak Auto sample still present")
        .clone();
    assert!(bia_samples.confirmed.is_empty());
    assert_eq!(bia_samples.weak.len(), 1);

    // Undo and Redo fidelity.
    let mut edit = edit.unwrap();
    edit.replay(&lib, false).unwrap();
    assert_eq!(lib.load_voiceprints(&pid(ANA)).unwrap().embeddings.len(), 6);
    assert!(
        lib.load_voiceprints(&pid(BIA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    edit.replay(&lib, true).unwrap();
    let keep_after_redo = lib.load_voiceprints(&pid(BIA)).unwrap().embeddings;
    assert_eq!(keep_after_redo.len(), 2);

    // Resumed merge: simulate interruption after MA was already written on disk
    // with S1 cleared to Assignment::None, before `pending.cleanup = true`.
    let mut r_ma = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
    r_ma.speakers[0].assignment = Assignment::Auto;
    r_ma.speakers[0].person_id = Some(pid(ANA));
    r_ma.speakers[0].rejected_person_ids.push(pid(BIA));
    let (_tmp_r, lib_r) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![r_ma.clone()],
    );
    let r_auto = weak_sample(&r_ma, sid(1), &pid(ANA)).unwrap().unwrap();
    lib_r
        .write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![r_auto]))
        .unwrap();
    let pair_r = PersonPair::new(pid(ANA), pid(BIA));
    let req_r = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib_r, &pair_r, MODEL)
            .unwrap()
            .revision,
    };
    crate::library::FAIL_AFTER_MEETING_JSON.set(true);
    assert!(
        with_index(&lib_r, |tx, index| {
            merge_people(tx, index, &req_r, MODEL, None)
        })
        .is_err()
    );
    // MA is now already saved on disk as Assignment::None, while `.merge-pending.json`
    // still has `cleanup: false` and source still holds MA's weak Auto sample.
    assert_eq!(
        lib_r.load_meeting(&mid(MA)).unwrap().speakers[0].assignment,
        Assignment::None
    );
    with_index(&lib_r, |tx, index| {
        merge_people(tx, index, &req_r, MODEL, None)
    })
    .unwrap();
    assert!(
        lib_r
            .load_voiceprints(&pid(BIA))
            .unwrap()
            .embeddings
            .is_empty(),
        "resumed merge must not re-introduce stranded weak Auto sample"
    );
}

#[test]
fn merge_people_preserves_agreeing_live_reader_strips_hidden_member_and_tolerates_malformed_centroid()
 {
    // (a) Speaker with a live line agreeing with `keep` (Suggested with 1 live
    // line, no rejection/conflict) retains its Weak Captions & UiActivity samples.
    let mut m_live = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
    m_live.speakers[0].assignment = Assignment::Suggested;
    m_live.speakers[0].suggestion = Some(schema::Suggestion {
        person_id: pid(ANA),
        score: 0.0,
    });
    m_live.speakers[0].live_suggestion_lines = Some(1);
    let live_fp = segment_fingerprint(&m_live.segments[0]);
    m_live.utterance_people.push(schema::UtterancePerson {
        track: live_fp.track,
        start: live_fp.start,
        end: live_fp.end,
        text_sha256: live_fp.text_sha256,
        person_id: pid(ANA),
        at: schema::now(),
        live_decision: Some(7),
    });

    // (b) Hidden grouped members under longer unnamed S1:
    // - S2 is Auto(source) and rejected keep (weak Auto stripped, confirmed Captions kept)
    // - S3 is Auto(source) with NO rejection (valid frozen member: weak Auto preserved)
    let mut m_hidden = meeting(
        MB,
        2,
        vec![
            spk(1, Some(basis(1))),
            spk(2, Some(basis(2))),
            spk(3, Some(basis(3))),
        ],
    );
    m_hidden.speakers[0].talk_s = 30.0;
    m_hidden.speakers[1].assignment = Assignment::Auto;
    m_hidden.speakers[1].person_id = Some(pid(ANA));
    m_hidden.speakers[1].rejected_person_ids.push(pid(BIA));
    m_hidden.speakers[2].assignment = Assignment::Auto;
    m_hidden.speakers[2].person_id = Some(pid(ANA));
    m_hidden.speaker_groups.push(schema::SpeakerGroup::new(
        sid(1),
        [sid(2), sid(3)],
        schema::GroupOrigin::User,
    ));

    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m_live.clone(), m_hidden.clone()],
    );
    let mut live_cap = new_voiceprint(
        &pid(ANA),
        MODEL,
        &m_live,
        &basis(0),
        0.0,
        1.0,
        VoiceprintKind::Captions,
        Strength::Weak,
    );
    live_cap.source.set_speaker(&m_live, sid(1));
    let mut live_act = new_voiceprint(
        &pid(ANA),
        MODEL,
        &m_live,
        &basis(0),
        1.0,
        2.0,
        VoiceprintKind::UiActivity,
        Strength::Weak,
    );
    live_act.source.set_speaker(&m_live, sid(1));
    let s2_auto = weak_sample(&m_hidden, sid(2), &pid(ANA)).unwrap().unwrap();
    let mut s2_cap = new_voiceprint(
        &pid(ANA),
        MODEL,
        &m_hidden,
        &basis(2),
        5.0,
        7.0,
        VoiceprintKind::Captions,
        Strength::Confirmed,
    );
    s2_cap.source.set_speaker(&m_hidden, sid(2));
    let s3_auto = weak_sample(&m_hidden, sid(3), &pid(ANA)).unwrap().unwrap();
    lib.write(|tx| {
        tx.upsert_voiceprints(
            &pid(ANA),
            vec![live_cap, live_act, s2_auto, s2_cap, s3_auto],
        )
    })
    .unwrap();

    let pair = PersonPair::new(pid(ANA), pid(BIA));
    let request = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
    };
    let (_, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        })
    })
    .unwrap();

    let keep_prints = lib.load_voiceprints(&pid(BIA)).unwrap().embeddings;
    assert!(
        keep_prints.iter().any(|p| {
            p.source.meeting_id.as_ref() == Some(&mid(MA))
                && p.source.kind == VoiceprintKind::Captions
        }),
        "agreeing live line must retain Weak Captions sample"
    );
    assert!(
        keep_prints.iter().any(|p| {
            p.source.meeting_id.as_ref() == Some(&mid(MA))
                && p.source.kind == VoiceprintKind::UiActivity
        }),
        "agreeing live line must retain Weak UiActivity sample"
    );
    assert!(
        !keep_prints.iter().any(|p| {
            p.source.meeting_id.as_ref() == Some(&mid(MB))
                && p.source.speaker_id == Some(sid(2))
                && p.source.kind == VoiceprintKind::Auto
        }),
        "cleared hidden grouped member S2's weak Auto sample must be stripped"
    );
    assert!(
        keep_prints.iter().any(|p| {
            p.source.meeting_id.as_ref() == Some(&mid(MB))
                && p.source.speaker_id == Some(sid(2))
                && p.source.kind == VoiceprintKind::Captions
                && p.strength == Strength::Confirmed
        }),
        "rejected-only hidden member S2's Confirmed Captions sample stays stored"
    );
    assert!(
        keep_prints.iter().any(|p| {
            p.source.meeting_id.as_ref() == Some(&mid(MB))
                && p.source.speaker_id == Some(sid(3))
                && p.source.kind == VoiceprintKind::Auto
        }),
        "valid frozen grouped member S3's weak Auto sample must be preserved"
    );

    // Undo and Redo fidelity.
    let mut edit = edit.unwrap();
    edit.replay(&lib, false).unwrap();
    assert_eq!(lib.load_voiceprints(&pid(ANA)).unwrap().embeddings.len(), 5);
    assert!(
        lib.load_voiceprints(&pid(BIA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    edit.replay(&lib, true).unwrap();
    assert_eq!(lib.load_voiceprints(&pid(BIA)).unwrap().embeddings.len(), 4);

    // Resumed merge for hidden grouped member S2 after MB was already saved on disk.
    let (_tmp_r, lib_r) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m_hidden.clone()],
    );
    let r_s2_auto = weak_sample(&m_hidden, sid(2), &pid(ANA)).unwrap().unwrap();
    lib_r
        .write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![r_s2_auto]))
        .unwrap();
    let req_r = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib_r, &pair, MODEL).unwrap().revision,
    };
    crate::library::FAIL_AFTER_MEETING_JSON.set(true);
    assert!(
        with_index(&lib_r, |tx, index| {
            merge_people(tx, index, &req_r, MODEL, None)
        })
        .is_err()
    );
    assert_eq!(
        lib_r
            .load_meeting(&mid(MB))
            .unwrap()
            .speaker(sid(2))
            .unwrap()
            .assignment,
        Assignment::None
    );
    with_index(&lib_r, |tx, index| {
        merge_people(tx, index, &req_r, MODEL, None)
    })
    .unwrap();
    assert!(
        lib_r
            .load_voiceprints(&pid(BIA))
            .unwrap()
            .embeddings
            .is_empty(),
        "resumed merge must strip hidden member S2's weak Auto sample"
    );

    // (c) Participant-only merge with empty prints and an unrelated malformed
    // centroid succeeds cleanly with no stranded pending marker.
    let mut m_part = meeting(MC, 3, vec![spk(1, Some(basis(0)))]);
    m_part.speakers[0].centroid.as_mut().unwrap().vector_b64 = "!!!malformed-base64!!!".into();
    m_part.participants.push(schema::Participant {
        name: Some("Ana Example".into()),
        person_id: Some(pid(ANA)),
        evidence: vec!["calendar".into()],
        ..Default::default()
    });
    let (_tmp_p, lib_p) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m_part],
    );
    let req_p = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib_p, &pair, MODEL).unwrap().revision,
    };
    let out_p = with_index(&lib_p, |tx, index| {
        merge_people(tx, index, &req_p, MODEL, None)
    })
    .unwrap();
    assert_eq!(out_p.meetings_changed, 1);
    assert!(pending_person_merge(&lib_p).unwrap().is_none());
}

#[test]
fn merge_people_preserves_ambiguous_legacy_auto_when_colliding_centroid_is_malformed() {
    // Two speakers on different tracks share the exact same model and [0, 4]
    // window. S1 loses Auto(source) on remap (rejected keep); S2 keeps
    // Auto(keep) but has damaged centroid base64. Metadata-based candidate ID
    // counting still detects the collision so the ambiguous ID-less legacy Auto
    // print survives on both initial merge and resumed merge.
    let build_collision_meeting = |s2_span: (f64, f64)| {
        let mut s1 = Speaker::new(sid(1), "t0");
        s1.assignment = Assignment::Auto;
        s1.person_id = Some(pid(ANA));
        s1.rejected_person_ids.push(pid(BIA));
        s1.centroid = Some(Centroid {
            model: MODEL.into(),
            dim: DIM,
            vector_b64: schema::encode_vector(&basis(0)),
            n_turns: 1,
            ranges: vec![[0.0, 4.0]],
        });
        let mut s2 = Speaker::new(sid(2), "t1");
        s2.assignment = Assignment::Auto;
        s2.person_id = Some(pid(BIA));
        s2.centroid = Some(Centroid {
            model: MODEL.into(),
            dim: DIM,
            vector_b64: "!!!malformed-base64!!!".into(),
            n_turns: 1,
            ranges: vec![[s2_span.0 as f32, s2_span.1 as f32]],
        });
        let mut m = meeting(MA, 1, vec![s1, s2]);
        m.segments = vec![
            schema::Segment::new(0, "t0", Some(sid(1)), 0.0, 4.0, "Track zero speech."),
            schema::Segment::new(
                1,
                "t1",
                Some(sid(2)),
                s2_span.0,
                s2_span.1,
                "Track one speech.",
            ),
        ];
        m
    };

    let make_legacy_auto = |m: &Meeting| {
        let mut vp = weak_sample(m, sid(1), &pid(ANA)).unwrap().unwrap();
        vp.source.speaker_id = None;
        vp.source.speaker_track = None;
        vp
    };

    // 1) Initial merge with colliding [0, 4] damaged S2 centroid: legacy Auto
    // print is ambiguous across tracks and MUST be preserved.
    let m_collide = build_collision_meeting((0.0, 4.0));
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m_collide.clone()],
    );
    let legacy = make_legacy_auto(&m_collide);
    lib.write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![legacy]))
        .unwrap();
    let pair = PersonPair::new(pid(ANA), pid(BIA));
    let req = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
    };
    with_index(&lib, |tx, index| merge_people(tx, index, &req, MODEL, None)).unwrap();
    assert_eq!(
        lib.load_voiceprints(&pid(BIA)).unwrap().embeddings.len(),
        1,
        "ambiguous legacy Auto sample must survive when colliding speaker centroid is damaged"
    );

    // 2) Resumed merge (real `.merge-pending.json` left by an interrupted merge)
    // with the same colliding damaged S2 centroid also preserves the ambiguous
    // legacy Auto print.
    let (_tmp_r, lib_r) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m_collide.clone()],
    );
    let legacy_r = make_legacy_auto(&m_collide);
    lib_r
        .write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![legacy_r]))
        .unwrap();
    let req_r = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib_r, &pair, MODEL).unwrap().revision,
    };
    crate::library::FAIL_AFTER_MEETING_JSON.set(true);
    assert!(
        with_index(&lib_r, |tx, index| {
            merge_people(tx, index, &req_r, MODEL, None)
        })
        .is_err()
    );
    assert!(
        pending_person_merge(&lib_r).unwrap().is_some(),
        "interrupted merge leaves real `.merge-pending.json` on disk"
    );
    with_index(&lib_r, |tx, index| {
        merge_people(tx, index, &req_r, MODEL, None)
    })
    .unwrap();
    assert!(pending_person_merge(&lib_r).unwrap().is_none());
    assert_eq!(
        lib_r.load_voiceprints(&pid(BIA)).unwrap().embeddings.len(),
        1,
        "resumed merge must also preserve ambiguous legacy Auto sample on damaged collision"
    );

    // 3) Counter-check: when damaged S2 has a non-colliding [5, 9] window,
    // S1's legacy Auto ID is genuinely unique and IS stripped cleanly.
    let m_unique = build_collision_meeting((5.0, 9.0));
    let (_tmp_u, lib_u) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), Vec::new()),
            (Person::new(pid(BIA), "Bia Example"), Vec::new()),
        ],
        vec![m_unique.clone()],
    );
    let legacy_u = make_legacy_auto(&m_unique);
    lib_u
        .write(|tx| tx.upsert_voiceprints(&pid(ANA), vec![legacy_u]))
        .unwrap();
    let req_u = MergePeople {
        source: pid(ANA),
        keep: pid(BIA),
        revision: preview_person_merge(&lib_u, &pair, MODEL).unwrap().revision,
    };
    with_index(&lib_u, |tx, index| {
        merge_people(tx, index, &req_u, MODEL, None)
    })
    .unwrap();
    assert!(
        lib_u
            .load_voiceprints(&pid(BIA))
            .unwrap()
            .embeddings
            .is_empty(),
        "non-colliding legacy Auto sample must still be stripped when unrelated centroid is damaged"
    );
}

#[test]
fn duplicates_rank_by_score_then_distinct_meetings_and_exclusions_survive_rebuild() {
    let voice = |x: f32| vec![x, (1.0 - x * x).sqrt()];
    let a = meeting(MA, 1, vec![named(1, ANA), named(2, BIA)]);
    let b = meeting(MB, 2, vec![named(1, ANA)]);
    let c = meeting(MC, 3, vec![named(1, CAI)]);
    let d = meeting(MD, 4, vec![named(1, DAN)]);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![voice(1.0)]),
            (Person::new(pid(BIA), "Bia Example"), vec![voice(1.0)]),
            (Person::new(pid(CAI), "Cai Example"), vec![voice(1.0)]),
            (Person::new(pid(DAN), "Dan Example"), vec![voice(0.95)]),
        ],
        vec![a, b, c, d],
    );
    let pairs = person_duplicates(&lib, MODEL, None).unwrap();
    assert_eq!(pairs[0].pair, PersonPair::new(pid(ANA), pid(CAI)));
    assert_eq!(pairs[0].meeting_count, 3);
    assert_eq!(pairs[1].pair, PersonPair::new(pid(ANA), pid(BIA)));
    assert_eq!(pairs[1].meeting_count, 2);
    assert_eq!(pairs[2].score, 1.0);
    let refused = PersonPair(pid(CAI), pid(ANA));
    lib.write(|tx| dismiss_person_duplicate(tx, &refused))
        .unwrap();
    lib.write(|tx| Index::rebuild(tx).map(|_| ())).unwrap();
    assert_eq!(
        person_duplicates(&lib, MODEL, None).unwrap()[0].pair,
        pairs[1].pair
    );
}

#[test]
fn identity_conflict_profile_merge_settles_shown_and_grouped_speakers() {
    let mut m = meeting(MA, 10, (1..=5).map(|id| spk(id, None)).collect());
    m.speaker_mut(sid(4))
        .unwrap()
        .rejected_person_ids
        .push(pid(BIA));
    for segment in &m.segments[1..4] {
        let line = segment_fingerprint(segment);
        m.utterance_people.push(schema::UtterancePerson {
            track: line.track,
            start: line.start,
            end: line.end,
            text_sha256: line.text_sha256,
            person_id: pid(if segment.speaker == Some(sid(4)) {
                CAI
            } else {
                BIA
            }),
            at: schema::now(),
            live_decision: None,
        });
    }
    let evidence = UserSpeakerEvidence::of(&m);
    for id in [sid(2), sid(3), sid(4)] {
        let conflict = evidence.conflict(&m, id, Some(&pid(ANA))).unwrap();
        assert!(!conflict.rejected);
        m.speaker_mut(id).unwrap().identity_conflict = Some(conflict);
    }
    m.speaker_groups = vec![
        schema::SpeakerGroup::new(sid(1), [sid(1), sid(2)], schema::GroupOrigin::User),
        schema::SpeakerGroup::new(sid(5), [sid(4), sid(5)], schema::GroupOrigin::User),
    ];
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Rina Example"), vec![]),
            (Person::new(pid(BIA), "Rina Former"), vec![]),
            (Person::new(pid(CAI), "Cai Example"), vec![]),
        ],
        vec![m.clone()],
    );
    let people_before = crate::render::PeopleLookup::new(lib.list_people().unwrap());
    assert!(
        visible_review_notes(&m, &people_before).any(|(_, note)| note.text.contains("Voice 3"))
    );
    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: preview_person_merge(&lib, &PersonPair::new(pid(ANA), pid(BIA)), MODEL)
            .unwrap()
            .revision,
    };
    with_index(&lib, |tx, index| {
        merge_people(tx, index, &request, MODEL, None)
    })
    .unwrap();
    let after = lib.load_meeting(&mid(MA)).unwrap();
    let people_after = crate::render::PeopleLookup::new(lib.list_people().unwrap());
    assert!(after.review_notes.is_empty());
    assert!(visible_review_notes(&after, &people_after).next().is_none());
    for id in [sid(2), sid(3)] {
        let speaker = after.speaker(id).unwrap();
        assert_eq!(speaker.assignment, Assignment::None);
        assert!(speaker.identity_conflict.is_none(), "conflict for {id}");
    }
    let conflict = after
        .speaker(sid(4))
        .unwrap()
        .identity_conflict
        .as_ref()
        .unwrap();
    assert!(conflict.rejected);
    assert_eq!(conflict.candidate, Some(pid(ANA)));
    with_index(&lib, |tx, index| {
        ungroup_speakers(tx, index, &mid(MA), "G5", &SpeakerFence::of(&after))
    })
    .unwrap();
    let split = lib.load_meeting(&mid(MA)).unwrap();
    assert!(split.review_notes.is_empty());
    let split_notes: Vec<_> = visible_review_notes(&split, &people_after).collect();
    assert_eq!(split_notes.len(), 1);
    assert!(split_notes[0].1.text.contains("Review Voice 4."));
}

#[test]
fn merge_preflights_enrollment_and_preserves_attributions_notes_voice_and_exclusions() {
    let a = meeting(MA, 1, vec![named(1, ANA)]);
    let mut b = meeting(MB, 2, vec![named(1, BIA)]);
    let line = segment_fingerprint(&b.segments[0]);
    b.utterance_people.push(schema::UtterancePerson {
        track: line.track,
        start: line.start,
        end: line.end,
        text_sha256: line.text_sha256,
        person_id: pid(BIA),
        at: schema::now(),
        live_decision: None,
    });
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![basis(0)]),
            (Person::new(pid(BIA), "Bia Example"), vec![basis(0)]),
            (Person::new(pid(CAI), "Cai Example"), vec![basis(0)]),
        ],
        vec![a, b],
    );
    lib.write(|tx| {
        let mut source = lib.load_person(&pid(BIA))?;
        source.emails.push("bia@example.test".into());
        tx.save_person_with_notes(&source, "Source notes")?;
        tx.save_person_with_notes(&lib.load_person(&pid(ANA))?, "Target notes")?;
        dismiss_person_duplicate(tx, &PersonPair(pid(BIA), pid(CAI)))
    })
    .unwrap();
    let to = lib.person_dir(&pid(ANA)).join("enrollment");
    let sample = kept_enrollment(&lib, &pid(BIA), b"synthetic");
    let another = kept_enrollment(&lib, &pid(BIA), b"another synthetic sample");
    fs::create_dir_all(&to).unwrap();
    fs::write(to.join(&sample), b"conflict").unwrap();
    let row = person_duplicates(&lib, MODEL, None).unwrap().remove(0);
    assert_eq!(row.pair, PersonPair(pid(ANA), pid(BIA)));
    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: row.revision,
    };
    assert!(
        with_index(&lib, |tx, index| merge_people(
            tx, index, &request, MODEL, None
        ))
        .is_err()
    );
    assert!(pending_person_merge(&lib).unwrap().is_none());
    assert!(!to.join(&another).exists());
    assert_eq!(fs::read(to.join(&sample)).unwrap(), b"conflict");
    assert!(
        crate::queue::Queue::open(lib.root())
            .unwrap()
            .snapshot()
            .unwrap()
            .jobs
            .is_empty()
    );
    assert_eq!(
        lib.load_meeting(&mid(MB)).unwrap().speakers[0].person_id,
        Some(pid(BIA))
    );
    fs::remove_file(to.join(&sample)).unwrap();
    #[cfg(unix)]
    {
        let outside = _tmp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::remove_dir(&to).unwrap();
        std::os::unix::fs::symlink(&outside, &to).unwrap();
        let result = with_index(&lib, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        });
        assert!(fs::read_dir(outside).unwrap().next().is_none());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains(&to.display().to_string())
        );
        fs::remove_file(&to).unwrap();
        fs::create_dir(&to).unwrap();
    }
    let dest = to.join(&sample);
    let late = dest.clone();
    super::super::person_merge::BEFORE_ENROLLMENT_COPY.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            fs::write(late, b"restored sample").unwrap()
        }));
    });
    let result = with_index(&lib, |tx, index| {
        merge_people(tx, index, &request, MODEL, None)
    });
    assert_eq!(fs::read(&dest).unwrap(), b"restored sample");
    assert_eq!(
        fs::read(lib.person_dir(&pid(BIA)).join("enrollment").join(&sample)).unwrap(),
        b"synthetic"
    );
    let canonical_dest = dest.canonicalize().unwrap();
    let message = result.unwrap_err().to_string();
    assert!(
        message.contains(&canonical_dest.display().to_string()),
        "{message}"
    );
    fs::remove_file(&dest).unwrap();
    let out = with_index(&lib, |tx, index| {
        merge_people(tx, index, &request, MODEL, None)
    })
    .unwrap();
    assert_eq!(out.meetings_changed, 1);
    assert!(pending_person_merge(&lib).unwrap().is_none());
    assert!(lib.load_person(&pid(BIA)).is_err());
    let (keep, notes) = lib.load_person_with_notes(&pid(ANA)).unwrap();
    assert_eq!(keep.aliases, ["Bia Example"]);
    assert_eq!(keep.emails, ["bia@example.test"]);
    assert!(notes.contains("Target notes") && notes.contains("Source notes"));
    assert_eq!(lib.load_voiceprints(&pid(ANA)).unwrap().embeddings.len(), 4);
    assert_eq!(fs::read(to.join(&sample)).unwrap(), b"synthetic");
    assert_eq!(
        fs::read(to.join(&another)).unwrap(),
        b"another synthetic sample"
    );
    let b = lib.load_meeting(&mid(MB)).unwrap();
    assert_eq!(b.speakers[0].person_id, Some(pid(ANA)));
    assert_eq!(b.utterance_people[0].person_id, pid(ANA));
    assert!(md(&lib, MB).contains("Ana Example"));
    assert!(person_duplicates(&lib, MODEL, None).unwrap().is_empty());
}

#[test]
fn merging_profiles_caps_confirmed_samples_per_model_and_requests_recheck() {
    let half = MAX_CONFIRMED / 2 + 1;
    let mut sources = vec![basis(0); half];
    sources[0] = basis(1);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![basis(0); half]),
            (Person::new(pid(BIA), "Bia Example"), sources),
        ],
        Vec::new(),
    );
    let other_model = "second-embedder";
    lib.write(|tx| {
        for person in [pid(ANA), pid(BIA)] {
            let copies = lib
                .load_voiceprints(&person)?
                .embeddings
                .into_iter()
                .map(|mut print| {
                    print.model = other_model.into();
                    print.id.push_str("-other");
                    print
                })
                .collect();
            tx.upsert_voiceprints(&person, copies)?;
        }
        Ok(())
    })
    .unwrap();
    let row = person_duplicates(&lib, MODEL, None).unwrap().remove(0);
    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: row.revision,
    };
    with_index(&lib, |tx, index| {
        merge_people(tx, index, &request, MODEL, None)
    })
    .unwrap();
    let prints = lib.load_voiceprints(&pid(ANA)).unwrap().embeddings;
    let queue = crate::queue::Queue::open(lib.root()).unwrap();
    for model in [MODEL, other_model] {
        assert_eq!(
            prints
                .iter()
                .filter(|print| print.model == model && print.strength == Strength::Confirmed)
                .count(),
            MAX_CONFIRMED
        );
        assert!(
            prints
                .iter()
                .any(|print| print.model == model && print.vector().unwrap() == basis(1))
        );
        let job = queue.get(&crate::learning::job_id(model)).unwrap();
        assert_eq!(
            crate::learning::ReidentifyInput::of(&job)
                .unwrap()
                .requested,
            1
        );
    }
}

#[test]
fn interrupted_merge_cleanup_refuses_new_source_edits_and_can_resume() {
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![]),
            (Person::new(pid(BIA), "Bia Example"), vec![]),
        ],
        vec![meeting(MA, 1, vec![spk(1, None)])],
    );
    let spec = PersonEditSpec {
        notes: Some("Copied notes".into()),
        ..Default::default()
    };
    let edit = with_index(&lib, |tx, index| edit_person(tx, index, &pid(BIA), &spec)).unwrap();
    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: "already reviewed".into(),
    };
    let marker = lib
        .root()
        .join(paths::PEOPLE_DIR)
        .join(".merge-pending.json");
    lib.write(|tx| {
        tx.save_person_with_notes(&lib.load_person(&request.keep)?, "Copied notes")?;
        fsutil::write_json_atomic(
            &marker,
            &serde_json::json!({ "request": request, "affected": [], "cleanup": true }),
        )
    })
    .unwrap();
    let late = PersonEditSpec {
        notes: Some("Later notes".into()),
        ..Default::default()
    };
    let undo_path = lib.person_dir(&request.source).join(PERSON_UNDO_FILE);
    let undo_before = fs::read(&undo_path).unwrap();
    let refused = with_index(&lib, |tx, index| {
        edit_person(tx, index, &request.source, &late)
    });
    assert_eq!(refused.unwrap_err().code(), "library_busy");
    let undo = with_index(&lib, |tx, index| {
        undo_person_edit(tx, index, &request.source, edit.undo_id.as_deref().unwrap())
    });
    assert_eq!(undo.unwrap_err().code(), "library_busy");
    let voice_write =
        lib.write(|tx| tx.save_voiceprints(&Voiceprints::empty(request.source.clone())));
    assert_eq!(voice_write.unwrap_err().code(), "library_busy");
    let name = with_index(&lib, |tx, index| {
        name_speaker(tx, index, &mid(MA), sid(1), BIA, Vec::new(), MODEL)
    });
    assert_eq!(name.unwrap_err().code(), "library_busy");
    assert_eq!(
        attribute(&lib, &[0], Some(BIA)).unwrap_err().code(),
        "library_busy"
    );

    let participant = lib.write(|tx| {
        tx.update_meeting(&mid(MA), |meeting| {
            meeting.participants.push(schema::Participant {
                person_id: Some(pid(BIA)),
                ..Default::default()
            });
            Ok(())
        })
    });
    assert_eq!(participant.unwrap_err().code(), "library_busy");
    let meeting = lib.load_meeting(&mid(MA)).unwrap();
    assert!(!meeting_references_person(&meeting, &pid(BIA)));

    assert_eq!(fs::read(&undo_path).unwrap(), undo_before);
    assert_eq!(
        person_state(&lib, &request.source).unwrap().notes,
        "Copied notes"
    );
    with_index(&lib, |tx, index| {
        merge_people(tx, index, &request, MODEL, None)
    })
    .unwrap();
    assert!(pending_person_merge(&lib).unwrap().is_none());
    assert!(!lib.person_dir(&request.source).exists());
    assert_eq!(
        person_state(&lib, &request.keep).unwrap().notes,
        "Copied notes"
    );
}

#[test]
fn manually_added_and_edited_people_return_their_persisted_hue_and_revision() {
    let (_tmp, lib) = setup(vec![], vec![]);
    let person = with_index(&lib, |tx, index| {
        add_person(
            tx,
            index,
            &NewPersonSpec {
                name: "Ana Example".into(),
                emails: vec![],
                notes: "Seed notes".into(),
                ..NewPersonSpec::default()
            },
        )
    })
    .unwrap();
    assert!(person.hue.is_some());
    assert_eq!(person, lib.load_person(&person.id).unwrap());

    let mut legacy = person;
    legacy.hue = None;
    fs::write(
        lib.person_dir(&legacy.id).join(paths::PERSON_MD),
        crate::render::render_person_md(&legacy, "Seed notes").unwrap(),
    )
    .unwrap();
    let spec = PersonEditSpec {
        notes: Some("Edited notes".into()),
        ..Default::default()
    };
    let edited = with_index(&lib, |tx, index| edit_person(tx, index, &legacy.id, &spec)).unwrap();
    let persisted = person_state(&lib, &legacy.id).unwrap();
    assert_eq!(persisted.person.hue, Some(legacy.hue()));
    assert_eq!(edited.person, persisted.person);
    assert_eq!(edited.revision, persisted.revision);
}

#[test]
fn invalid_person_md_hues_fall_back_to_the_derived_hue() {
    let person = Person::new(pid(ANA), "Ana Example");
    let md = crate::render::render_person_md(&person, "Saved notes").unwrap();
    for (yaml, expected) in [
        ("300", None),
        ("-1", None),
        ("0", None),
        ("8", None),
        ("\"red\"", None),
        ("\"3\"", None),
        ("[1, 2]", None),
        ("{red: 1}", None),
        ("null", None),
        ("3", Some(3)),
    ] {
        let md = md.replacen("---\n", &format!("---\nhue: {yaml}\n"), 1);
        let (decoded, notes) = crate::render::parse_person_md(&md).unwrap();
        assert_eq!(decoded.hue, expected, "hue: {yaml}");
        assert_eq!(decoded.hue(), expected.unwrap_or_else(|| person.hue()));
        assert_eq!(decoded.name, person.name);
        assert_eq!(notes, "Saved notes");
    }
}

#[test]
fn applied_review_edit_succeeds_when_only_the_undo_receipt_fails() {
    let (_tmp, lib) = setup(vec![(Person::new(pid(ANA), "Ana Example"), vec![])], vec![]);
    let (result, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            let mut person = lib.load_person(&pid(ANA))?;
            person.aliases.push("A. Example".into());
            tx.save_person(&person)?;
            index.upsert_person(tx, &person)?;
            // A directory at the fence path makes the receipt's final read fail.
            fs::create_dir_all(tombstone_path(lib.root(), ANA)).unwrap();
            Ok(person)
        })
    })
    .unwrap();
    assert_eq!(result.aliases, ["A. Example"]);
    assert_eq!(lib.load_person(&pid(ANA)).unwrap(), result);
    assert!(edit.is_none());
}

#[test]
fn identification_history_restores_assignments_and_learning_as_one_edit() {
    let a = meeting(MA, 1, vec![spk(1, Some(basis(0)))]);
    let b = meeting(MB, 2, vec![spk(1, Some(basis(0)))]);
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![a, b],
    );
    let batch = IdentifyBatch {
        person: ANA.into(),
        occurrences: groups(&lib)[0].occurrences.clone(),
    };
    let (_, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            identify_batch(tx, index, &batch, MODEL, None)
        })
    })
    .unwrap();
    let mut edit = edit.unwrap();
    let mut a = lib.load_meeting(&mid(MA)).unwrap();
    let mut later = new_voiceprint(
        &pid(ANA),
        MODEL,
        &a,
        &basis(0),
        0.2,
        1.5,
        VoiceprintKind::Confirmation,
        Strength::Confirmed,
    );
    later.source.set_speaker(&a, sid(1));
    a.tags.push("reviewed".into());
    lib.write(|tx| {
        tx.save_meeting(&a)?;
        tx.upsert_voiceprints(&pid(ANA), vec![later]).map(|_| ())
    })
    .unwrap();
    let before_undo = lib.load_voiceprints(&pid(ANA)).unwrap();
    assert_eq!(before_undo.embeddings.len(), 3);
    edit.replay(&lib, false).unwrap();
    for id in [MA, MB] {
        assert_eq!(
            lib.load_meeting(&mid(id)).unwrap().speakers[0].assignment,
            Assignment::None
        );
    }
    assert_eq!(lib.load_meeting(&mid(MA)).unwrap().tags, ["reviewed"]);
    assert!(
        lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
    edit.replay(&lib, true).unwrap();
    for id in [MA, MB] {
        assert_eq!(
            lib.load_meeting(&mid(id)).unwrap().speakers[0].named_person(),
            Some(&pid(ANA))
        );
    }
    assert_eq!(lib.load_voiceprints(&pid(ANA)).unwrap(), before_undo);

    with_index(&lib, |tx, index| forget_voice(tx, index, ANA)).unwrap();
    assert_eq!(
        edit.replay(&lib, false).unwrap_err().code(),
        "identity_edit_changed"
    );
    assert!(
        lib.load_voiceprints(&pid(ANA))
            .unwrap()
            .embeddings
            .is_empty()
    );
}

#[test]
fn profile_merge_history_restores_the_original_profile_and_enrollment() {
    let a = meeting(MA, 1, vec![named(1, ANA)]);
    let b = meeting(MB, 2, vec![named(1, BIA)]);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![basis(0)]),
            (Person::new(pid(BIA), "Bia Example"), vec![basis(0)]),
        ],
        vec![a, b],
    );
    let source = lib.person_dir(&pid(BIA)).join("enrollment");
    let keep = lib.person_dir(&pid(ANA)).join("enrollment");
    for id in [ANA, BIA] {
        let mut profile = lib.load_person(&pid(id)).unwrap();
        profile.hue = None;
        fs::write(
            lib.person_dir(&profile.id).join(paths::PERSON_MD),
            crate::render::render_person_md(&profile, "").unwrap(),
        )
        .unwrap();
    }
    let sample = kept_enrollment(&lib, &pid(BIA), b"synthetic");
    let voiceprints = |person| {
        let mut prints = lib.load_voiceprints(&pid(person)).unwrap();
        prints.embeddings.sort_by(|a, b| a.id.cmp(&b.id));
        prints
    };
    let before = voiceprints(BIA);
    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: person_duplicates(&lib, MODEL, None)
            .unwrap()
            .remove(0)
            .revision,
    };
    let (_, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        })
    })
    .unwrap();
    let mut edit = edit.unwrap();
    assert!(lib.load_person(&pid(BIA)).is_err());
    let merged = voiceprints(ANA);

    assert_eq!(
        resolve_merged_person(&lib, &pid(BIA)).unwrap().unwrap().id,
        pid(ANA)
    );
    edit.replay(&lib, false).unwrap();
    assert!(!merge_redirect_path(lib.root(), &pid(BIA)).exists());
    let restored = lib.load_person(&pid(BIA)).unwrap();
    assert_eq!(restored.name, "Bia Example");
    assert_eq!(restored.hue, Some(schema::derived_hue(&restored.id)));
    assert_eq!(
        lib.load_meeting(&mid(MB)).unwrap().speakers[0].named_person(),
        Some(&pid(BIA))
    );
    assert_eq!(voiceprints(BIA), before);
    assert!(lib.load_person(&pid(ANA)).unwrap().aliases.is_empty());
    assert_eq!(fs::read(source.join(&sample)).unwrap(), b"synthetic");
    assert!(!keep.join(&sample).exists());

    let mut later = meeting(MC, 3, vec![spk(1, None)]);
    lib.write(|tx| tx.create_meeting_dir(&later).map(|_| ()))
        .unwrap();
    later.speakers[0].identity_conflict = Some(IdentityConflict {
        candidate: Some(pid(BIA)),
        lines: vec![],
        rejected: true,
        unlinked_caption: None,
    });
    lib.write(|tx| tx.save_meeting(&later)).unwrap();
    assert_eq!(
        edit.replay(&lib, true).unwrap_err().code(),
        "identity_edit_changed"
    );
    assert!(lib.load_person(&pid(BIA)).is_ok());

    later.speakers[0].identity_conflict = None;
    later.speakers[0].live_promotion = Some(crate::live_identity::LivePromotion {
        person_id: pid(BIA),
        decision_ids: vec![1, 2],
        line_count: 2,
        required_lines: 2,
        at: schema::now(),
    });
    lib.write(|tx| tx.save_meeting(&later)).unwrap();
    assert_eq!(
        edit.replay(&lib, true).unwrap_err().code(),
        "identity_edit_changed"
    );
    assert!(lib.load_person(&pid(BIA)).is_ok());

    later.speakers[0].live_promotion = None;
    lib.write(|tx| tx.save_meeting(&later)).unwrap();
    edit.replay(&lib, true).unwrap();
    assert!(lib.load_person(&pid(BIA)).is_err());
    assert_eq!(voiceprints(ANA), merged);
    assert_eq!(fs::read(keep.join(&sample)).unwrap(), b"synthetic");
    assert_eq!(
        lib.load_meeting(&mid(MB)).unwrap().speakers[0].named_person(),
        Some(&pid(ANA))
    );
    assert_eq!(
        resolve_merged_person(&lib, &pid(BIA)).unwrap().unwrap().id,
        pid(ANA)
    );

    edit.replay(&lib, false).unwrap();
    with_index(&lib, |tx, index| forget_person(tx, index, BIA)).unwrap();
    assert!(resolve_merged_person(&lib, &pid(BIA)).unwrap().is_none());
}

#[test]
fn explicit_merge_compares_profiles_without_voice_matches_and_fences_changes() {
    let temp = tempfile::tempdir().unwrap();
    let lib = Library::open(temp.path().join("library")).unwrap();
    let mut me = Person::new(PersonId::random(), "Tess Fiction");
    me.is_self = true;
    let mut alias = Person::new(PersonId::random(), "Tess Example");
    let save = |person: &Person| {
        with_index(&lib, |tx, index| {
            tx.save_person(person)?;
            index.upsert_person(tx, person)
        })
        .unwrap();
    };
    save(&me);
    save(&alias);
    let pair = PersonPair::new(me.id.clone(), alias.id.clone());
    let first = preview_person_merge(&lib, &pair, "example-model").unwrap();
    assert!(first.keep_locked);
    assert_eq!(first.keep, me.id);
    assert!(
        person_duplicates(&lib, "example-model", None)
            .unwrap()
            .is_empty()
    );
    alias.aliases.push("New saved alias".into());
    save(&alias);
    let persisted = lib.load_person(&alias.id).unwrap();
    let mut spec = MergePeople {
        keep: me.id.clone(),
        source: alias.id.clone(),
        revision: first.revision,
    };
    assert!(
        with_index(&lib, |tx, index| merge_people(
            tx,
            index,
            &spec,
            "example-model",
            None
        ))
        .unwrap_err()
        .to_string()
        .contains("These profiles changed")
    );
    assert!(lib.load_person(&alias.id).is_ok());
    spec.revision = preview_person_merge(&lib, &pair, "example-model")
        .unwrap()
        .revision;
    let (_, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, "example-model", |tx, index| {
            merge_people(tx, index, &spec, "example-model", None)
        })
    })
    .unwrap();
    assert!(lib.load_person(&alias.id).is_err());
    edit.unwrap().replay(&lib, false).unwrap();
    assert_eq!(lib.load_person(&alias.id).unwrap(), persisted);
}

#[test]
fn identifying_a_group_requeues_failed_search_at_the_original_destination() {
    use crate::schema::{GroupOrigin, SpeakerGroup};
    let mut a = meeting(MA, 1, vec![spk(1, Some(basis(0))), spk(2, Some(basis(0)))]);
    a.speakers[1].assignment = Assignment::Auto;
    a.speakers[1].person_id = Some(pid(BIA));
    a.speaker_groups
        .push(SpeakerGroup::new(sid(1), [sid(2)], GroupOrigin::User));
    let b = meeting(MB, 2, vec![spk(1, Some(basis(0)))]);
    let mut caption = new_voiceprint(
        &pid(BIA),
        MODEL,
        &a,
        &basis(0),
        5.0,
        7.0,
        VoiceprintKind::Captions,
        Strength::Weak,
    );
    caption.source.set_speaker(&a, sid(2));
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Rina Example"), vec![]),
            (Person::new(pid(BIA), "Bia Example"), vec![]),
        ],
        vec![a, b],
    );
    lib.write(|tx| tx.upsert_voiceprints(&pid(BIA), vec![caption]))
        .unwrap();
    let batch = IdentifyBatch {
        person: ANA.into(),
        occurrences: groups(&lib)
            .into_iter()
            .flat_map(|group| group.occurrences)
            .filter(|shown| shown.meeting_id == mid(MA))
            .take(1)
            .collect(),
    };
    seed_search_approval(&lib, &mid(MA), crate::queue::JobState::Failed);
    let outcome = with_index(&lib, |tx, index| {
        identify_batch(tx, index, &batch, MODEL, None)
    })
    .unwrap();
    assert_eq!(outcome.named[0].separated.len(), 1);
    assert_search_refresh_preserved(&lib, &mid(MA));
}

#[test]
fn r61_person_merge_and_review_restore_leave_unlisted_enrollment_audio() {
    let a = meeting(MA, 1, vec![named(1, ANA)]);
    let b = meeting(MB, 2, vec![named(1, BIA)]);
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![basis(0)]),
            (Person::new(pid(BIA), "Bia Example"), vec![basis(0)]),
        ],
        vec![a, b],
    );
    let source_dir = lib.person_dir(&pid(BIA));
    let source_enroll = source_dir.join("enrollment");
    let keep_enroll = lib.person_dir(&pid(ANA)).join("enrollment");
    let sample = kept_enrollment(&lib, &pid(BIA), b"listed sample");
    let older = source_enroll.join("older-sample.wav");
    fs::write(&older, b"unlisted older audio").unwrap();

    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: person_duplicates(&lib, MODEL, None)
            .unwrap()
            .remove(0)
            .revision,
    };
    let (merged, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        })
    })
    .unwrap();
    let mut edit = edit.unwrap();
    assert!(lib.load_person(&pid(BIA)).is_err());
    assert_eq!(merged.left_in_place, std::slice::from_ref(&older));
    assert!(!keep_enroll.join("older-sample.wav").exists());
    assert_eq!(
        fs::read(keep_enroll.join(&sample)).unwrap(),
        b"listed sample"
    );
    assert!(!source_enroll.join(&sample).exists());
    assert_eq!(
        fs::read(&older).unwrap(),
        b"unlisted older audio",
        "person merge must leave unlisted audio in place"
    );

    edit.replay(&lib, false).unwrap();
    assert_eq!(
        fs::read(source_enroll.join(&sample)).unwrap(),
        b"listed sample"
    );
    assert!(!keep_enroll.join(&sample).exists());
    assert_eq!(fs::read(&older).unwrap(), b"unlisted older audio");

    edit.replay(&lib, true).unwrap();
    assert!(lib.load_person(&pid(BIA)).is_err());
    assert!(!source_enroll.join(&sample).exists());
    assert_eq!(
        fs::read(&older).unwrap(),
        b"unlisted older audio",
        "review restore redo must leave unlisted audio in place"
    );
}

#[test]
fn a_merge_keeps_a_note_that_ends_another_one() {
    for (kept, source, expected) in [
        ("Not approved", "approved", "Not approved\n\napproved"),
        ("Approved", "Approved\n", "Approved"),
        // What a merge that stopped after saving the profile left.
        (
            "Not approved\n\napproved",
            "approved",
            "Not approved\n\napproved",
        ),
    ] {
        let people = [(ANA, "Ana Example"), (BIA, "Bia Example")]
            .map(|(id, name)| (Person::new(pid(id), name), vec![]));
        let (_tmp, lib) = setup(people.into(), vec![]);
        lib.write(|tx| {
            tx.save_person_with_notes(&lib.load_person(&pid(ANA))?, kept)?;
            tx.save_person_with_notes(&lib.load_person(&pid(BIA))?, source)
        })
        .unwrap();
        let pair = PersonPair::new(pid(ANA), pid(BIA));
        let request = MergePeople {
            keep: pid(ANA),
            source: pid(BIA),
            revision: preview_person_merge(&lib, &pair, MODEL).unwrap().revision,
        };
        with_index(&lib, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        })
        .unwrap();
        let (_, notes) = lib.load_person_with_notes(&pid(ANA)).unwrap();
        assert_eq!(notes.trim_end(), expected);
    }
}

#[test]
fn person_merge_inherits_empty_company_and_role_and_undo_restores() {
    let a = meeting(MA, 1, vec![named(1, ANA), named(2, ANA)]);
    let b = meeting(MB, 2, vec![named(1, BIA)]);
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.company = Some("Keep Co".into());
    let mut bia = Person::new(pid(BIA), "Bia Example");
    bia.company = Some("Source Co".into());
    bia.role = Some("Director".into());
    let (_tmp, lib) = setup(
        vec![(ana, vec![basis(0)]), (bia, vec![basis(0)])],
        vec![a, b],
    );

    let dups = person_duplicates(&lib, MODEL, None).unwrap();
    assert_eq!(dups.len(), 1);
    assert_eq!(
        dups[0].companies,
        [Some("Keep Co".into()), Some("Source Co".into())]
    );
    assert_eq!(dups[0].roles, [None, Some("Director".into())]);
    let preview = preview_person_merge(&lib, &dups[0].pair, MODEL).unwrap();
    assert_eq!(preview.companies, dups[0].companies);
    assert_eq!(preview.roles, dups[0].roles);

    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: preview.revision,
    };
    let (_merged, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            merge_people(tx, index, &request, MODEL, None)
        })
    })
    .unwrap();
    let mut edit = edit.unwrap();
    let kept = lib.load_person(&pid(ANA)).unwrap();
    assert_eq!(kept.company.as_deref(), Some("Keep Co"));
    assert_eq!(kept.role.as_deref(), Some("Director"));

    edit.replay(&lib, false).unwrap();
    let ana_restored = lib.load_person(&pid(ANA)).unwrap();
    let bia_restored = lib.load_person(&pid(BIA)).unwrap();
    assert_eq!(ana_restored.company.as_deref(), Some("Keep Co"));
    assert_eq!(ana_restored.role, None);
    assert_eq!(bia_restored.company.as_deref(), Some("Source Co"));
    assert_eq!(bia_restored.role.as_deref(), Some("Director"));

    edit.replay(&lib, true).unwrap();
    let ana_redone = lib.load_person(&pid(ANA)).unwrap();
    assert_eq!(ana_redone.company.as_deref(), Some("Keep Co"));
    assert_eq!(ana_redone.role.as_deref(), Some("Director"));
}

#[test]
fn person_merge_treats_blank_crm_values_as_empty() {
    let a = meeting(MA, 1, vec![named(1, ANA), named(2, ANA)]);
    let b = meeting(MB, 2, vec![named(1, BIA)]);
    let mut ana = Person::new(pid(ANA), "Ana Example");
    ana.company = Some("   ".into());
    ana.role = Some("Lead".into());
    let mut bia = Person::new(pid(BIA), "Bia Example");
    bia.company = Some("Inherited Co".into());
    bia.role = Some("   ".into());
    let (_tmp, lib) = setup(
        vec![(ana, vec![basis(0)]), (bia, vec![basis(0)])],
        vec![a, b],
    );
    let rev = person_duplicates(&lib, MODEL, None)
        .unwrap()
        .remove(0)
        .revision;
    let request = MergePeople {
        keep: pid(ANA),
        source: pid(BIA),
        revision: rev,
    };
    with_index(&lib, |tx, index| {
        merge_people(tx, index, &request, MODEL, None)
    })
    .unwrap();
    let kept = lib.load_person(&pid(ANA)).unwrap();
    assert_eq!(kept.company.as_deref(), Some("Inherited Co"));
    assert_eq!(kept.role.as_deref(), Some("Lead"));
}

#[test]
fn manual_action_owner_follows_merge_undo_and_forget_chain() {
    use crate::index::ActionQuery;
    use crate::manual_actions::{self, Create};
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![]),
            (Person::new(pid(BIA), "Bia Example"), vec![]),
            (Person::new(pid(CAI), "Cai Example"), vec![]),
        ],
        vec![],
    );
    let action = with_index(&lib, |tx, index| {
        manual_actions::create(
            tx,
            index,
            Create {
                text: "Check the plans".into(),
                owner: Some(pid(ANA)),
                ..Default::default()
            },
        )
    })
    .unwrap();
    let merge = |source: &str, keep: &str| {
        let pair = PersonPair::new(pid(source), pid(keep));
        let preview = preview_person_merge(&lib, &pair, MODEL).unwrap();
        let request = MergePeople {
            source: pid(source),
            keep: pid(keep),
            revision: preview.revision,
        };
        with_index(&lib, |tx, index| {
            record_review_edit(tx, index, MODEL, |tx, index| {
                merge_people(tx, index, &request, MODEL, None)
            })
        })
        .unwrap()
        .1
        .unwrap()
    };
    let check = |owner: Option<&str>| {
        let expected = owner.map(pid);
        let current = manual_actions::get(&lib, &action.id).unwrap();
        assert_eq!(current.owner_person_id, expected);
        let index = Index::open_unmigrated(lib.root()).unwrap();
        let rows = index
            .list_actions(&ActionQuery {
                owner: expected.clone(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].owner_person_id, expected);
        assert_eq!(
            rows[0].revision.as_deref(),
            Some(current.revision().as_str())
        );
    };
    // A damaged unrelated owner must not strand a merge or its Undo.
    let path = lib.person_dir(&pid(ANA)).join(crate::paths::PERSON_MD);
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, "broken").unwrap();
    let mut unrelated = merge(BIA, CAI);
    assert!(pending_person_merge(&lib).unwrap().is_none());
    check(Some(ANA));
    unrelated.replay(&lib, false).unwrap();
    assert!(lib.load_person(&pid(BIA)).is_ok());
    check(Some(ANA));
    std::fs::write(&path, bytes).unwrap();

    let mut edit = merge(ANA, BIA);
    check(Some(BIA));
    edit.replay(&lib, false).unwrap();
    check(Some(ANA));
    edit.replay(&lib, true).unwrap();
    merge(BIA, CAI);
    check(Some(CAI));
    #[cfg(unix)]
    {
        // A lookup error for a redirected profile must not hide an assignment
        // from Forget. A symlink loop fails even when tests run as root.
        let source = lib.person_dir(&pid(ANA));
        fs::create_dir_all(&source).unwrap();
        let profile = source.join(crate::paths::PERSON_MD);
        std::os::unix::fs::symlink(crate::paths::PERSON_MD, &profile).unwrap();
        assert!(manual_actions::get(&lib, &action.id).is_err());
        assert!(preview_forget(&lib, CAI, true, |_, _| {}).is_err());
        fs::remove_file(profile).unwrap();
    }
    with_index(&lib, |tx, index| forget_voice(tx, index, CAI)).unwrap();
    with_index(&lib, |tx, index| forget_person(tx, index, ANA)).unwrap();
    check(Some(CAI));
    assert_eq!(
        manual_actions::load(&lib).unwrap()[0].owner_person_id,
        Some(pid(ANA))
    );
    assert_eq!(
        preview_forget(&lib, CAI, true, |_, _| {})
            .unwrap()
            .manual_actions,
        1
    );
    with_index(&lib, |tx, index| forget_person(tx, index, CAI)).unwrap();
    check(None);
    assert_eq!(manual_actions::load(&lib).unwrap()[0].owner_person_id, None);
}

/// Makes every save of the meeting fail before it changes `meeting.json`.
fn block_meeting_md(lib: &Library, id: &str) -> std::path::PathBuf {
    let path = lib
        .meeting_dir(&mid(id))
        .unwrap()
        .join(crate::paths::MEETING_MD);
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    path
}

/// A voice that cannot be saved stops the batch and teaches nothing; the
/// names saved before it keep their result, Undo and Redo.
#[test]
fn a_batch_stopped_by_an_error_returns_the_names_it_saved() {
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(ANA), "Ana Example"), Vec::new())],
        vec![
            meeting(MA, 1, vec![spk(1, Some(basis(0)))]),
            meeting(MB, 2, vec![spk(1, Some(basis(0)))]),
        ],
    );
    let mut occurrences = groups(&lib)[0].occurrences.clone();
    occurrences.sort_by_key(|o| o.meeting_id != mid(MA));
    let batch = IdentifyBatch {
        person: ANA.into(),
        occurrences,
    };
    let blocked = block_meeting_md(&lib, MB);
    let mut blocked_first = batch.clone();
    blocked_first.person = "Cai Example".into();
    blocked_first.occurrences.reverse();
    assert!(
        with_index(&lib, |tx, index| identify_batch(
            tx,
            index,
            &blocked_first,
            MODEL,
            None
        ))
        .is_err()
    );
    assert_eq!(lib.list_people().unwrap().len(), 1);
    let (out, edit) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            identify_batch(tx, index, &batch, MODEL, None)
        })
    })
    .unwrap();
    fs::remove_dir(&blocked).unwrap();
    let named = |id| {
        let speaker = lib.load_meeting(&mid(id)).unwrap().speakers.remove(0);
        speaker.named_person().cloned()
    };
    assert_eq!((out.named.len(), out.meeting_count), (1, 1));
    assert_eq!(out.incomplete, batch.occurrences[1..]);
    assert!(out.error.is_some());
    assert_eq!((named(MA), named(MB)), (Some(pid(ANA)), None));

    let learned_from = || -> Vec<_> {
        let prints = lib.load_voiceprints(&pid(ANA)).unwrap().embeddings;
        prints
            .into_iter()
            .filter_map(|p| p.source.meeting_id)
            .collect()
    };
    assert_eq!(learned_from(), [mid(MA)]);

    let mut edit = edit.unwrap();
    edit.replay(&lib, false).unwrap();
    assert_eq!(named(MA), None);
    assert!(learned_from().is_empty());
    edit.replay(&lib, true).unwrap();
    assert_eq!((named(MA), named(MB)), (Some(pid(ANA)), None));
    assert_eq!(learned_from(), [mid(MA)]);
}

/// A meeting whose recording is still there.
fn recorded(id: &str, day: u32, speakers: Vec<Speaker>) -> Meeting {
    let mut m = meeting(id, day, speakers);
    m.recording = Some(schema::Recording {
        state: RecordingState::Available,
        handling: schema::Handling::Copy,
        path: "audio.wav".into(),
        original_path: None,
        sha256: "bc".repeat(32),
        bytes: 1,
        source_sha256: None,
        sources: Vec::new(),
        retention_override: None,
        delete_after: None,
    });
    m
}

/// The library after its writer named the first voice as Ana Example and
/// died right after it saved the meeting, before it asked the queue.
fn named_then_crashed() -> (TempDir, Library) {
    let voices = vec![spk(1, Some(basis(0))), spk(2, Some(basis(0)))];
    let (tmp, lib) = setup(Vec::new(), vec![recorded(MA, 1, voices)]);
    crate::library::CRASH_AFTER_MEETING_JSON.set(true);
    let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        with_index(&lib, |tx, index| {
            name_and_queue(tx, index, &mid(MA), sid(1), "Ana Example", MODEL)
        })
    }));
    assert!(crashed.is_err());
    let lib = Library::open(tmp.path()).unwrap();
    (tmp, lib)
}

/// A writer that dies right after it saved a name loses nothing: the voice
/// request came with the name and holds the recording until it is queued.
#[test]
fn a_name_is_saved_together_with_its_voice_request() {
    let (_tmp, lib) = named_then_crashed();
    let queue = Queue::open(lib.root()).unwrap();
    assert!(queue.list(CONFIRM_KIND).unwrap().is_empty());
    let mut saved = lib.load_meeting(&mid(MA)).unwrap();
    assert!(saved.speakers[0].named_person().is_some());
    assert!(confirmations_hold_recording(&lib, &saved, true));
    lib.write(|tx| queue::dispatch_confirmations(tx, &mut saved))
        .unwrap();
    assert!(saved.pending_confirmations.is_empty());
    assert_eq!(queue.list(CONFIRM_KIND).unwrap().len(), 1);
}

/// Merging would change the turns of a voice request the queue never got, so
/// it hands the request over and waits for it like for any other voice job.
#[test]
fn grouping_waits_for_a_voice_request_the_queue_never_got() {
    for automatic in [false, true] {
        let (_tmp, lib) = named_then_crashed();
        let fence = SpeakerFence::of(&lib.load_meeting(&mid(MA)).unwrap());
        let merge = |tx: &mut WriteTx<'_>, index: &mut Index| {
            let origin = GroupOrigin::User;
            let merged = group_speakers(
                tx,
                index,
                &mid(MA),
                sid(1),
                &[sid(2)],
                origin,
                &fence,
                MODEL,
                None,
            );
            Ok(merged.is_err_and(|e| e.code() == "library_busy"))
        };
        let busy = if automatic {
            grouping::auto_group(&lib, None).skipped.is_some()
        } else {
            with_index(&lib, merge).unwrap()
        };
        assert!(busy, "automatic: {automatic}");
        let saved = lib.load_meeting(&mid(MA)).unwrap();
        assert!(saved.speaker_groups.is_empty());
        let jobs = Queue::open(lib.root()).unwrap().list(CONFIRM_KIND).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(
            jobs[0].input["naming_revision"],
            queue::naming_revision(&saved, sid(1)).unwrap()
        );
    }
}

/// Forgetting a person, or only their voice, takes back a voice request the
/// queue never got: no ID stays in the meeting and nothing holds the audio.
#[test]
fn forgetting_removes_a_voice_request_the_queue_never_got() {
    for voice_only in [false, true] {
        let (_tmp, lib) = named_then_crashed();
        let ana = lib.list_people().unwrap().remove(0).id;
        with_index(&lib, |tx, index| {
            if voice_only {
                // The request alone still leads to the meeting.
                unconfirm_speaker(tx, index, &mid(MA), sid(1), None, MODEL, None)?;
                forget_voice(tx, index, ana.as_str())
            } else {
                forget_person(tx, index, ana.as_str())
            }
        })
        .unwrap();
        let saved = lib.load_meeting(&mid(MA)).unwrap();
        assert!(saved.pending_confirmations.is_empty());
        assert!(!confirmations_hold_recording(&lib, &saved, false));
        let record = lib
            .meeting_dir(&mid(MA))
            .unwrap()
            .join(crate::paths::MEETING_JSON);
        let named = fs::read_to_string(record).unwrap().contains(ana.as_str());
        assert_eq!(named, voice_only, "only the rejection of a kept person");
    }
}

/// "Can't tell" on another voice changes nothing the voice job is bound to,
/// so it does not wait for it, nor does setting short voices aside.
#[test]
fn a_voice_is_dismissed_while_the_samples_of_another_wait() {
    let mut voices = vec![
        spk(1, Some(basis(0))),
        spk(2, Some(basis(1))),
        spk(3, Some(basis(2))),
    ];
    voices[2].talk_s = 1.0;
    let (_tmp, lib) = setup(Vec::new(), vec![recorded(MA, 1, voices)]);
    let named = with_index(&lib, |tx, index| {
        name_and_queue(tx, index, &mid(MA), sid(1), "Ana Example", MODEL)
    })
    .unwrap();
    let fence = SpeakerFence::of(&lib.load_meeting(&mid(MA)).unwrap());
    with_index(&lib, |tx, index| {
        dismiss_review(tx, index, &mid(MA), sid(2), &fence)
    })
    .unwrap();
    let config = Config::default();
    let short = preview_short_reviews(&lib, &config).unwrap();
    let (short, _) = lib
        .write(|tx| dismiss_short_reviews(tx, &config, &short))
        .unwrap();
    assert_eq!((short.changed.len(), short.skipped.len()), (1, 0));
    let queue = Queue::open(lib.root()).unwrap();
    let job = queue.get(&named.confirm_job_id.unwrap()).unwrap();
    assert_eq!(job.state, queue::JobState::Queued);
    let saved = lib.load_meeting(&mid(MA)).unwrap();
    assert!(saved.speakers[1].review_dismissed_at.is_some());
    assert_eq!(
        job.input["naming_revision"],
        queue::naming_revision(&saved, sid(1)).unwrap()
    );
}

/// The profiles change before the meeting: a name that is not saved gives
/// back the previous owner's sample, its own and the profile it created.
#[test]
fn a_name_that_is_not_saved_leaves_the_profiles_as_they_were() {
    let (_tmp, lib) = setup(
        vec![(Person::new(pid(BIA), "Bia Example"), Vec::new())],
        vec![meeting(MA, 1, vec![spk(1, Some(basis(0)))])],
    );
    let name = |person: &str| {
        with_index(&lib, |tx, index| {
            name_and_queue(tx, index, &mid(MA), sid(1), person, MODEL)
        })
    };
    name(BIA).unwrap();
    let (saved, voice) = (
        lib.load_meeting(&mid(MA)).unwrap(),
        lib.load_voiceprints(&pid(BIA)).unwrap(),
    );
    assert_eq!(voice.embeddings.len(), 1);
    block_meeting_md(&lib, MA);
    assert!(name("Cai Example").is_err());
    assert_eq!(lib.load_meeting(&mid(MA)).unwrap(), saved);
    assert_eq!(lib.load_voiceprints(&pid(BIA)).unwrap(), voice);
    let folders = fs::read_dir(lib.people_dir()).unwrap();
    assert_eq!(folders.count(), 1, "no folder of the new profile stays");
    let (people, _) = Index::read_people(&lib, || Ok(())).unwrap();
    assert_eq!(people.len(), 1, "nor does the index know it");
}

#[test]
fn precomputed_sample_and_duplicate_norms_stay_bit_exact_and_reject_zero_means() {
    let a = vec![1.0f32, 3.0];
    let b = vec![-0.128_916_58f32, 0.991_655_47];
    let tiny = vec![1e-40f32, 2e-40];
    let opposite_a = vec![1.0f32, 0.0];
    let opposite_b = vec![-1.0f32, 0.0];

    let m = meeting(
        MA,
        1,
        vec![spk(1, Some(a.clone())), spk(2, Some(tiny.clone()))],
    );
    let (_tmp, lib) = setup(
        vec![
            (Person::new(pid(ANA), "Ana Example"), vec![a.clone()]),
            (Person::new(pid(BIA), "Bia Example"), vec![b.clone()]),
            (Person::new(pid(CAI), "Cai Example"), vec![tiny.clone()]),
            // Opposite samples cancel in `mean_normalized` -> zero mean must be excluded.
            (
                Person::new(pid(DAN), "Dan Example"),
                vec![opposite_a, opposite_b],
            ),
        ],
        vec![m.clone()],
    );

    // Loaded PeopleSamples precomputes exact norms matching `identity::cosine`.
    let people = load_person_samples(&lib, MODEL).unwrap();
    let expected_s1 = identity::rank(&a, &people.for_meeting(&m.id), &[], None, None);
    let actual_s1 = voice_matches(&people, &m, sid(1), None, None, MODEL, 10).unwrap();
    assert_eq!(actual_s1.len(), expected_s1.len());
    for (got, want) in actual_s1.iter().zip(&expected_s1) {
        assert_eq!(got.person_id, want.person_id);
        assert_eq!(got.score.to_bits(), want.score.to_bits());
    }
    let bench = people.for_benchmark(&mid(MB));
    let bench_s2 = voice_matches(&bench, &m, sid(2), None, None, MODEL, 10).unwrap();
    assert_eq!(
        bench_s2[0].score.to_bits(),
        identity::cosine(&tiny, &tiny).to_bits()
    );

    // Duplicate detection uses precomputed norms bit-identically at the 0.90 floor
    // and rejects the cancelling zero-mean profile at DuplicateVoice creation.
    let pairs = person_duplicates(&lib, MODEL, None).unwrap();
    let ab = pairs
        .iter()
        .find(|p| p.pair == PersonPair::new(pid(ANA), pid(BIA)))
        .expect("boundary pair at 0.90");
    let mean_a = identity::mean_normalized(&[a]).unwrap();
    let mean_b = identity::mean_normalized(&[b]).unwrap();
    assert!(ab.score >= 0.90_f32, "expected >= 0.90, got {}", ab.score);
    assert_eq!(
        ab.score.to_bits(),
        identity::cosine(&mean_a, &mean_b).to_bits()
    );
    let dan_prints = std::sync::Arc::new(lib.load_voiceprints(&pid(DAN)).unwrap());
    assert!(
        super::super::person_merge::duplicate_voice(pid(DAN), dan_prints, MODEL)
            .unwrap()
            .is_none(),
        "cancelling samples must yield no DuplicateVoice"
    );
    assert!(
        pairs
            .iter()
            .all(|p| p.pair.0 != pid(DAN) && p.pair.1 != pid(DAN)),
        "zero mean profile must never appear as a duplicate"
    );
}
