//! The one transcript projection (CL06): order, labels, provenance, merged
//! lines and filters exactly as the CLI, MCP and the app read them.

use super::*;
use crate::render::{NameStyle, PeopleLookup, format_hms};
use crate::schema::{GroupOrigin, SpeakerGroup, UtterancePerson};
use crate::transcript::{
    AttributionSource, TranscriptFilter, Who, format_line, line_fingerprints, merge_lines,
    resolve_who, transcript,
};

fn at(id: u32, track: &str, speaker: Option<u32>, start: f64, text: &str) -> Segment {
    Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id,
        track: track.into(),
        speaker: speaker.map(sid),
        start,
        end: start + 2.0,
        text: text.into(),
        words: Vec::new(),
    }
}

const BIA_NAME: &str = "Bia <Admin>*";

fn people() -> Vec<Person> {
    vec![
        Person::new(pid(ANA), "Ana Example"),
        Person::new(pid(BIA), BIA_NAME),
    ]
}

/// S1 is Ana (confirmed), S2 unnamed with member S4 merged into it, S3 the
/// unnamed microphone; one S2 line was corrected to Bia by live decision 7;
/// one segment is blank and one has no speaker. Segments are stored out of
/// order.
fn sample() -> Meeting {
    let mut ana = Speaker::new(sid(1), "t0");
    ana.person_id = Some(pid(ANA));
    ana.assignment = Assignment::Confirmed;
    let mut m = meeting(MA, 1, Vec::new());
    m.speakers = vec![
        ana,
        Speaker::new(sid(2), "t0"),
        Speaker::new(sid(3), "mic"),
        Speaker::new(sid(4), "t0"),
    ];
    m.speaker_groups = vec![SpeakerGroup::new(sid(2), [sid(4)], GroupOrigin::User)];
    m.segments = vec![
        at(6, "t0", Some(2), 10.0, "corrected line"),
        at(0, "t0", Some(1), 0.0, "Hello there"),
        at(2, "t0", Some(2), 4.0, "pricing"),
        at(1, "t0", Some(1), 2.0, "  second  "),
        at(5, "t0", Some(1), 1.0, "   "),
        at(3, "t0", Some(4), 6.0, "member says"),
        at(4, "mic", Some(3), 8.0, "from the mic"),
        at(7, "t0", None, 12.0, "nobody"),
    ];
    let corrected = segment_fingerprint(&m.segments[0]);
    m.utterance_people.push(UtterancePerson {
        track: corrected.track,
        start: corrected.start,
        end: corrected.end,
        text_sha256: corrected.text_sha256,
        person_id: pid(BIA),
        at: schema::now(),
        live_decision: Some(7),
    });
    m
}

fn ids(segments: &[crate::transcript::TranscriptSegment<'_>]) -> Vec<u32> {
    segments.iter().map(|s| s.segment_id).collect()
}

#[test]
fn every_front_end_reads_one_order_label_and_provenance() {
    let m = sample();
    let people = PeopleLookup::new(people());
    let rows = transcript(&m, &people, &TranscriptFilter::default());

    assert_eq!(
        ids(&rows),
        vec![0, 1, 2, 3, 4, 6, 7],
        "blank dropped, by start"
    );
    let labels: Vec<&str> = rows.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(
        labels,
        vec![
            "Ana Example",
            "Ana Example",
            "Voice 2",
            "Voice 2",
            "Unknown (mic)",
            BIA_NAME,
            "Unknown"
        ]
    );
    assert_eq!(rows[1].text, "second");

    let member = &rows[3];
    assert_eq!(member.speaker, Some(sid(2)));
    assert_eq!(member.original_speaker, Some(sid(4)));
    assert_eq!(member.diarized_speaker(), Some(sid(4)));
    assert_eq!(rows[2].original_speaker, None);

    let ana = &rows[0];
    assert_eq!(ana.attribution, AttributionSource::Speaker);
    assert_eq!(ana.assignment, Some(Assignment::Confirmed));
    assert_eq!(ana.person_id, Some(pid(ANA)));
    assert_eq!(ana.person_name.as_deref(), Some("Ana Example"));

    let corrected = &rows[5];
    assert_eq!(corrected.attribution, AttributionSource::Line);
    assert_eq!(corrected.attribution.as_str(), "line");
    assert_eq!(corrected.line_person(), Some(&pid(BIA)));
    assert_eq!(corrected.live_decision, Some(7));
    assert_eq!(
        corrected.speaker_label, "Voice 2",
        "the speaker is untouched"
    );

    let nobody = &rows[6];
    assert_eq!((nobody.speaker, nobody.assignment), (None, None));
}

#[test]
fn lines_merge_one_speaker_and_split_at_a_correction() {
    let m = sample();
    let people = PeopleLookup::new(people());
    let lines = merge_lines(&transcript(&m, &people, &TranscriptFilter::default()));
    let shape: Vec<(Vec<u32>, &str)> = lines
        .iter()
        .map(|l| (l.segment_ids.clone(), l.label.as_str()))
        .collect();
    assert_eq!(
        shape,
        vec![
            (vec![0, 1], "Ana Example"),
            (vec![2, 3], "Voice 2"),
            (vec![4], "Unknown (mic)"),
            (vec![6], BIA_NAME),
            (vec![7], "Unknown"),
        ]
    );
    assert_eq!(lines[0].text, "Hello there second");
    assert_eq!(lines[1].end, 8.0);
    assert_eq!(lines[3].line_person, Some(pid(BIA)));
    assert_eq!(lines[3].person_id, Some(pid(BIA)));

    let fps = line_fingerprints(&m, &lines[1].segment_ids).unwrap();
    assert_eq!(fps.len(), 2);
    assert_eq!(fps[1], segment_fingerprint(&m.segments[5]));
    assert!(line_fingerprints(&m, &[2, 99]).is_none());
}

#[test]
fn overlap_is_visible_without_losing_the_words_or_assigning_a_name() {
    let mut m = sample();
    let mut overlap = at(8, "t0", None, 14.0, "Two voices here.");
    overlap.speech_overlap.push([14.5, 15.0]);
    m.segments.push(overlap);
    let m: Meeting = serde_json::from_value(serde_json::to_value(m).unwrap()).unwrap();
    let people = PeopleLookup::new(people());
    let rows = transcript(&m, &people, &TranscriptFilter::default());
    let row = rows.last().unwrap();
    assert!(row.overlapping_speech);
    assert_eq!((row.speaker, &row.person_id), (None, &None));
    assert_eq!(row.text, "Two voices here.");
    let lines = merge_lines(&rows);
    assert_eq!(lines[lines.len() - 2].label, "Unknown");
    assert_eq!(lines.last().unwrap().label, "Overlapping speech");
    assert!(
        crate::render::render_meeting_md(&m, &people)
            .unwrap()
            .contains("[00:00:14] Overlapping speech: Two voices here.")
    );
}

#[test]
fn names_are_raw_until_written_in_a_style() {
    let m = sample();
    let people = PeopleLookup::new(people());
    let lines = merge_lines(&transcript(&m, &people, &TranscriptFilter::default()));
    let bia = &lines[3];
    assert_eq!(bia.label, BIA_NAME, "the projection keeps the stored name");
    let stamp = format_hms(10.0);
    assert_eq!(
        bia.display(NameStyle::Markdown),
        format!("[{stamp}] Bia \\<Admin\\>\\*: corrected line")
    );
    assert_eq!(
        format_line(bia.start, &bia.label, &bia.text, NameStyle::Raw),
        format!("[{stamp}] {BIA_NAME}: corrected line")
    );
}

#[test]
fn one_filter_rule_for_speakers_people_labels_and_times() {
    let m = sample();
    let (_tmp, lib) = setup(people().into_iter().map(|p| (p, vec![])).collect(), vec![]);
    let people = PeopleLookup::new(lib.list_people().unwrap());
    let pick = |reference: &str| -> Vec<u32> {
        let who = resolve_who(&lib, &m, &people, reference).unwrap();
        let filter = TranscriptFilter {
            who: Some(who),
            ..TranscriptFilter::default()
        };
        ids(&transcript(&m, &people, &filter))
    };

    assert_eq!(pick("S2"), vec![2, 3, 6], "a group's lines, as shown");
    assert_eq!(pick("S4"), vec![3], "a member's own lines");
    assert_eq!(pick("ana example"), vec![0, 1]);
    assert_eq!(pick(BIA_NAME), vec![6], "lines corrected to her");
    assert_eq!(pick(&pid(ANA).to_string()), vec![0, 1]);
    assert_eq!(pick(" voice 2 "), vec![2, 3], "a shown label");
    assert_eq!(pick(" speaker 2 "), vec![2, 3], "legacy unnamed label");
    assert_eq!(pick("Unknown (mic)"), vec![4]);
    assert_eq!(pick("Voice 3 (mic)"), vec![4]);
    assert!(matches!(
        resolve_who(&lib, &m, &people, "S9"),
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        resolve_who(&lib, &m, &people, "Nobody Here"),
        Err(Error::NotFound(_))
    ));
    assert_eq!(
        resolve_who(&lib, &m, &people, "S4").unwrap(),
        Who::Speaker {
            id: sid(4),
            own_lines_only: true
        }
    );

    let window = TranscriptFilter {
        who: None,
        from_s: Some(5.0),
        to_s: Some(9.0),
    };
    assert_eq!(ids(&transcript(&m, &people, &window)), vec![2, 3, 4]);
}

#[test]
fn an_uncertain_overlap_is_in_nobodys_lines() {
    let mut m = sample();
    // Two overlapping lines of Ana's voice; the user gave the second to Bia.
    for (id, start) in [(8, 14.0), (9, 16.0)] {
        let mut overlap = at(id, "t0", Some(1), start, "Two voices here.");
        overlap.speech_overlap.push([start, start + 0.5]);
        m.segments.push(overlap);
    }
    let corrected = segment_fingerprint(m.segments.last().unwrap());
    m.utterance_people.push(UtterancePerson {
        track: corrected.track,
        start: corrected.start,
        end: corrected.end,
        text_sha256: corrected.text_sha256,
        person_id: pid(BIA),
        at: schema::now(),
        live_decision: None,
    });
    let (_tmp, lib) = setup(people().into_iter().map(|p| (p, vec![])).collect(), vec![]);
    let people = PeopleLookup::new(lib.list_people().unwrap());
    for (reference, lines) in [
        ("S1", vec![0, 1, 9]),
        ("Ana Example", vec![0, 1]),
        (BIA_NAME, vec![6, 9]),
        ("Overlapping speech", vec![8]),
    ] {
        let filter = TranscriptFilter {
            who: Some(resolve_who(&lib, &m, &people, reference).unwrap()),
            ..TranscriptFilter::default()
        };
        assert_eq!(ids(&transcript(&m, &people, &filter)), lines, "{reference}");
    }
    let rows = transcript(&m, &people, &TranscriptFilter::default());
    let uncertain = rows.iter().find(|s| s.segment_id == 8).unwrap();
    assert_eq!(
        (&uncertain.person_id, &uncertain.person_name),
        (&None, &None)
    );
}

#[test]
fn equal_start_segments_and_tied_markers_keep_one_order_across_outputs() {
    use crate::export::{ExportFormat, ExportSection, render_export, transcript_lines};
    use crate::render::NameStyle;
    use crate::schema::{Bookmark, Note};

    let mut m = sample();
    // Simulate a split inserting a higher-ID segment before an older segment
    // on another speaker that starts at the exact same timestamp (4.0s).
    // Ordering (start, id) puts id 2 (Voice 2) before id 20 (Ana Example),
    // which also prevents id 2 from merging with id 3 (6.0s, Voice 2).
    let pos = m.segments.iter().position(|s| s.id == 2).unwrap();
    m.segments
        .insert(pos, at(20, "mic", Some(1), 4.0, "Split right half."));
    // Tied markers at 4.0s: bookmarks (unlabelled + labelled) and two notes.
    m.bookmarks = vec![
        Bookmark {
            at_s: 4.0,
            label: None,
        },
        Bookmark {
            at_s: 4.0,
            label: Some("Decision point".into()),
        },
    ];
    m.notes = vec![
        Note {
            at_s: 4.0,
            text: "First note".into(),
        },
        Note {
            at_s: 4.0,
            text: "Second note".into(),
        },
    ];

    let people = PeopleLookup::new(people());
    let merged = merge_lines(&transcript(&m, &people, &TranscriptFilter::default()));
    let pos_merged_old = merged
        .iter()
        .position(|l| l.segment_ids.contains(&2))
        .unwrap();
    let pos_merged_new = merged
        .iter()
        .position(|l| l.segment_ids.contains(&20))
        .unwrap();
    assert!(
        pos_merged_old < pos_merged_new,
        "merged transcript orders lower ID first at equal start times"
    );
    assert_eq!(merged[pos_merged_old].segment_ids, vec![2]);

    let md = crate::render::render_meeting_md(&m, &people).unwrap();
    let exported_md = render_export(
        &m,
        &people,
        &[ExportSection::Notes, ExportSection::Transcript],
        ExportFormat::Markdown,
        true,
    )
    .unwrap()
    .content;
    let plain_lines = transcript_lines(&m, &people, true, NameStyle::Plain);

    // Transcript turns in meeting.md, Markdown export, and plain export all
    // match the editor's (start, id) order: segment 2 ("pricing") before 20.
    let md_old = md.find("Voice 2: pricing").unwrap();
    let md_new = md.find("Ana Example: Split right half.").unwrap();
    assert!(
        md_old < md_new,
        "meeting.md must match editor order at equal start times:\n{md}"
    );
    assert!(
        !md.contains("Voice 2: pricing member says"),
        "equal-start split must not merge segment 2 with segment 3:\n{md}"
    );

    let exp_old = exported_md.find("Voice 2: pricing").unwrap();
    let exp_new = exported_md.find("Ana Example: Split right half.").unwrap();
    assert!(
        exp_old < exp_new,
        "Markdown export must match editor order at equal start times:\n{exported_md}"
    );

    let plain_old = plain_lines
        .iter()
        .position(|l| l.contains("Voice 2: pricing"))
        .unwrap();
    let plain_new = plain_lines
        .iter()
        .position(|l| l.contains("Ana Example: Split right half."))
        .unwrap();
    assert!(
        plain_old < plain_new,
        "plain transcript export must match editor order at equal start times: {plain_lines:?}"
    );

    // Tied markers at 4.0s: bookmarks first, then notes in original order,
    // agreeing between meeting.md and Markdown export.
    let md_notes = md
        .split("## Notes\n\n")
        .nth(1)
        .unwrap()
        .split("\n\n## ")
        .next()
        .unwrap();
    let md_marker_lines: Vec<&str> = md_notes.lines().collect();
    assert_eq!(
        md_marker_lines,
        vec![
            "- [00:00:04] Bookmark",
            "- [00:00:04] Bookmark: Decision point",
            "- [00:00:04] First note",
            "- [00:00:04] Second note",
        ]
    );
    let exp_notes = exported_md
        .split("## Bookmarks and notes\n\n")
        .nth(1)
        .unwrap()
        .split("\n\n## ")
        .next()
        .unwrap();
    let exp_marker_lines: Vec<&str> = exp_notes.lines().collect();
    assert_eq!(
        exp_marker_lines,
        vec![
            "- 00:04 · Bookmark",
            "- 00:04 · Bookmark · Decision point",
            "- 00:04 · Note · First note",
            "- 00:04 · Note · Second note",
        ]
    );
}

#[test]
fn segment_positions_and_span_lookup_handle_duplicates_equal_spans_and_long_turns() {
    use crate::SpeakerId;
    use crate::ops::{
        SegmentTextEdit, SplitSpeakerTarget, edit_transcript_text, line_word_slots,
        line_word_slots_at, plan_line_restore_fingerprints, plan_line_split, plan_line_text_edits,
        record_review_edit, restore_transcript_text, segment_fingerprint, split_transcript_line,
        with_index,
    };
    use crate::schema::{Meeting, ProcessingStatus, Segment, Source, Speaker, now};

    // 1) Duplicate segment IDs keep first-match semantics across both small (<=2)
    // and indexed (>2) batches; missing IDs return None for line_fingerprints
    // and are skipped by line_word_slots; reordered IDs preserve requested order.
    let dir = tempfile::tempdir().unwrap();
    let lib = crate::Library::open(dir.path()).unwrap();
    let mut dup = Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, now());
    dup.processing.status = ProcessingStatus::Done;
    dup.speakers
        .push(Speaker::new(SpeakerId::new(1).unwrap(), "system"));
    let mk = |id, start, end, text: &str| Segment {
        id,
        track: "system".into(),
        start,
        end,
        text: text.into(),
        original_text: None,
        speaker: Some(SpeakerId::new(1).unwrap()),
        words: Vec::new(),
        speech_overlap: Vec::new(),
    };
    dup.segments = vec![
        mk(1, 0.0, 1.0, "first-one"),
        mk(1, 1.0, 2.0, "shadow-one"),
        mk(2, 2.0, 3.0, "two"),
        mk(3, 3.0, 4.0, "three"),
    ];
    let first_fp = segment_fingerprint(&dup.segments[0]);
    let two_fp = segment_fingerprint(&dup.segments[2]);
    let three_fp = segment_fingerprint(&dup.segments[3]);
    assert_eq!(line_fingerprints(&dup, &[1]), Some(vec![first_fp.clone()]));
    assert_eq!(
        line_fingerprints(&dup, &[3, 1, 2]),
        Some(vec![three_fp.clone(), first_fp.clone(), two_fp.clone()])
    );
    assert_eq!(line_fingerprints(&dup, &[1, 2, 99]), None);
    let slot_words: Vec<String> = line_word_slots(&dup, &[3, 99, 1, 2])
        .into_iter()
        .map(|s| s.text)
        .collect();
    assert_eq!(slot_words, vec!["three", "first-one", "two"]);
    let indexed_words: Vec<String> = line_word_slots_at(&dup, &[3, 0, 2])
        .into_iter()
        .map(|s| s.text)
        .collect();
    assert_eq!(indexed_words, vec!["three", "first-one", "two"]);

    // 2) Equal spans with different text across >2 edits resolve each distinct
    // segment via span-bucketed hashing and still reject duplicate targets.
    let mut equal_span = Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, now());
    equal_span.processing.status = ProcessingStatus::Done;
    equal_span
        .speakers
        .push(Speaker::new(SpeakerId::new(1).unwrap(), "system"));
    equal_span.segments = vec![
        mk(1, 5.0, 7.0, "Alpha text"),
        mk(2, 5.0, 7.0, "Bravo text"),
        mk(3, 5.0, 7.0, "Charlie text"),
    ];
    let eq_id = equal_span.id.clone();
    with_index(&lib, |tx, index| {
        tx.create_meeting_dir(&equal_span)?;
        tx.save_meeting(&equal_span)?;
        index.upsert_meeting(tx, &equal_span)
    })
    .unwrap();
    let eq_edits: Vec<SegmentTextEdit> = equal_span
        .segments
        .iter()
        .map(|seg| SegmentTextEdit {
            fingerprint: segment_fingerprint(seg),
            text: format!("{} edited", seg.text),
        })
        .collect();
    // Duplicate target must be rejected.
    let dup_err = with_index(&lib, |tx, index| {
        edit_transcript_text(
            tx,
            index,
            &eq_id,
            &[
                eq_edits[0].clone(),
                eq_edits[1].clone(),
                eq_edits[0].clone(),
            ],
            None,
            None,
        )
    })
    .unwrap_err();
    assert!(
        dup_err.to_string().contains("duplicate segment"),
        "{dup_err}"
    );
    with_index(&lib, |tx, index| {
        edit_transcript_text(tx, index, &eq_id, &eq_edits, None, None)
    })
    .unwrap();
    let after_eq = lib.load_meeting(&eq_id).unwrap();
    let texts: Vec<&str> = after_eq.segments.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(
        texts,
        vec![
            "Alpha text edited",
            "Bravo text edited",
            "Charlie text edited"
        ]
    );

    // 3) Long merged turn (120 segments): fingerprint, edit, restore, split, and Undo/Redo.
    let mut long = Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, now());
    long.processing.status = ProcessingStatus::Done;
    long.speakers
        .push(Speaker::new(SpeakerId::new(1).unwrap(), "system"));
    long.segments = (1..=120u32)
        .map(|i| {
            mk(
                i,
                f64::from(i) * 2.0,
                f64::from(i) * 2.0 + 1.5,
                &format!("word{i}"),
            )
        })
        .collect();
    let long_id = long.id.clone();
    let all_ids: Vec<u32> = (1..=120u32).collect();
    with_index(&lib, |tx, index| {
        tx.create_meeting_dir(&long)?;
        tx.save_meeting(&long)?;
        index.upsert_meeting(tx, &long)
    })
    .unwrap();

    let fps = line_fingerprints(&long, &all_ids).unwrap();
    assert_eq!(fps.len(), 120);
    // Missing final ID must fail cleanly.
    let mut with_missing = all_ids.clone();
    with_missing.push(999);
    assert!(line_fingerprints(&long, &with_missing).is_none());

    // Edit every segment of the 120-segment merged line.
    let edited_text: String = (1..=120u32)
        .map(|i| format!("updated{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let planned = plan_line_text_edits(&long, &all_ids, &edited_text).unwrap();
    assert_eq!(planned.len(), 120);
    with_index(&lib, |tx, index| {
        edit_transcript_text(tx, index, &long_id, &planned, None, None)
    })
    .unwrap();
    let after_edit = lib.load_meeting(&long_id).unwrap();
    assert_eq!(after_edit.segments[0].text, "updated1");
    assert_eq!(after_edit.segments[119].text, "updated120");

    // Restore all 120 segments via indexed span lookup.
    let restore_fps = plan_line_restore_fingerprints(&after_edit, &all_ids).unwrap();
    assert_eq!(restore_fps.len(), 120);
    with_index(&lib, |tx, index| {
        restore_transcript_text(tx, index, &long_id, &restore_fps, None, None)
    })
    .unwrap();
    let after_restore = lib.load_meeting(&long_id).unwrap();
    assert_eq!(after_restore.segments[0].text, "word1");
    assert_eq!(after_restore.segments[119].text, "word120");

    // Split in the middle of the 120-segment line (60 trailing fingerprints) and Undo.
    let spec =
        plan_line_split(&after_restore, &all_ids, 60, SplitSpeakerTarget::NewSpeaker).unwrap();
    assert_eq!(spec.trailing_fingerprints.len(), 60);
    let (split_out, receipt) = with_index(&lib, |tx, index| {
        record_review_edit(tx, index, "test-model", |tx, index| {
            split_transcript_line(tx, index, &long_id, &spec, "test-model")
        })
    })
    .unwrap();
    assert_eq!(split_out.right_segment_ids.len(), 60);
    let after_split = lib.load_meeting(&long_id).unwrap();
    assert_eq!(after_split.speakers.len(), 2);
    assert_eq!(
        after_split.segments[60].speaker,
        Some(split_out.new_speaker)
    );
    let mut receipt = receipt.expect("split records an undoable review edit");
    receipt.replay(&lib, false).unwrap();
    let after_undo = lib.load_meeting(&long_id).unwrap();
    assert_eq!(after_undo.speakers.len(), 1);
    assert_eq!(
        after_undo.segments[60].speaker,
        Some(SpeakerId::new(1).unwrap())
    );
}

fn shared_span(named: &[u32]) -> (TempDir, Library, Meeting) {
    let mut m = meeting(MA, 1, vec![spk(1, None)]);
    m.speakers[0].clean_speech = vec![[0.0, 2.0]];
    m.segments = vec![
        at(1, "t0", Some(1), 0.0, "Alpha"),
        at(2, "t0", Some(1), 0.0, "Bravo"),
    ];
    let (tmp, lib) = setup(vec![(Person::new(pid(BIA), BIA_NAME), vec![])], vec![m]);
    let m = attribute(&lib, named, Some(BIA)).unwrap();
    (tmp, lib, m)
}

#[test]
fn edits_at_one_span_rekey_the_original_name_once_and_reject_collisions() {
    let (_tmp, lib, m) = shared_span(&[1]);
    let edit = |i: usize, text: &str| SegmentTextEdit {
        fingerprint: segment_fingerprint(&m.segments[i]),
        text: text.into(),
    };
    let apply = |edits: &[SegmentTextEdit]| {
        with_index(&lib, |tx, index| {
            edit_transcript_text(tx, index, &m.id, edits, None, None)
        })
    };
    for edits in [
        vec![edit(0, "Bravo")],
        vec![edit(0, "Charlie"), edit(1, "Charlie")],
    ] {
        assert_eq!(apply(&edits).unwrap_err().code(), "invalid_input");
        assert_eq!(lib.load_meeting(&m.id).unwrap().segments, m.segments);
    }
    apply(&[edit(0, "Bravo"), edit(1, "Charlie")]).unwrap();
    let saved = lib.load_meeting(&m.id).unwrap();
    assert_eq!(saved.segments[0].text, "Bravo");
    assert_eq!(saved.segments[1].text, "Charlie");
    let names = effective_attribution(&saved);
    assert_eq!(names[0].line_person(), Some(&pid(BIA)));
    assert_eq!(names[1].line_person(), None);
}

fn edit_segment(lib: &Library, m: &Meeting, i: usize, text: &str) -> Result<ReviewEdit> {
    let change = SegmentTextEdit {
        fingerprint: segment_fingerprint(&m.segments[i]),
        text: text.into(),
    };
    let (_, edit) = with_index(lib, |tx, index| {
        record_review_edit(tx, index, MODEL, |tx, index| {
            edit_transcript_text(tx, index, &m.id, &[change], None, None)
        })
    })?;
    Ok(edit.expect("a changed segment records history"))
}

#[test]
fn spelling_edits_refuse_indistinguishable_segments() {
    let mut m = meeting(MA, 1, vec![spk(1, None)]);
    m.segments = vec![seg(1, 1, 0.0, "Same"), seg(2, 1, 0.0, "Same")];
    m.segments[1].original_text = Some("Original".into());
    let (_tmp, lib) = setup(vec![], vec![m.clone()]);
    assert!(matches!(
        edit_segment(&lib, &m, 1, "Second"),
        Err(Error::InvalidInput(_))
    ));
    let fp = segment_fingerprint(&m.segments[1]);
    let restore = with_index(&lib, |tx, index| {
        restore_transcript_text(tx, index, &m.id, &[fp], None, None)
    });
    assert!(matches!(restore, Err(Error::InvalidInput(_))));
    assert_eq!(lib.load_meeting(&m.id).unwrap().segments, m.segments);
}

fn three_sentences(named: &[u32]) -> (TempDir, Library, Meeting) {
    let mut m = meeting(MA, 1, vec![spk(1, None)]);
    m.segments = vec![
        seg(1, 1, 0.0, "Alpha"),
        seg(2, 1, 2.0, "Bravo"),
        seg(3, 1, 4.0, "Charlie"),
    ];
    let (tmp, lib) = setup(vec![(Person::new(pid(BIA), BIA_NAME), vec![])], vec![m]);
    let m = attribute(&lib, named, Some(BIA)).unwrap();
    (tmp, lib, m)
}

#[test]
fn clearing_the_middle_sentence_does_not_split_a_named_line() {
    let (_tmp, lib, m) = three_sentences(&[1, 2, 3]);
    edit_segment(&lib, &m, 1, "").unwrap();
    let mut first = edit_segment(&lib, &m, 0, "").unwrap();
    first.replay(&lib, false).unwrap();
    first.replay(&lib, true).unwrap();
    let saved = lib.load_meeting(&m.id).unwrap();
    assert_eq!(saved.segments[0].text, "");
    assert_eq!(saved.segments[2].text, "Charlie");
    assert_eq!(
        effective_attribution(&saved)[2].line_person(),
        Some(&pid(BIA))
    );
}

#[test]
fn silent_other_turn_cannot_carry_a_deleted_sentence() {
    let mut m = meeting(MA, 1, vec![spk(1, None), spk(2, None)]);
    m.segments = vec![
        seg(1, 1, 0.0, "Alpha"),
        seg(2, 2, 2.0, " "),
        seg(3, 1, 4.0, "Charlie"),
    ];
    let (_tmp, lib) = setup(vec![], vec![m.clone()]);
    assert!(matches!(
        edit_segment(&lib, &m, 0, ""),
        Err(Error::InvalidInput(_))
    ));
    assert_eq!(lib.load_meeting(&m.id).unwrap().segments, m.segments);
}

#[test]
fn history_cannot_empty_a_line_after_its_remaining_words_were_edited_away() {
    for redo in [false, true] {
        let (_tmp, lib, m) = three_sentences(&[3]);
        let mut history = edit_segment(&lib, &m, 0, "").unwrap();
        if redo {
            history.replay(&lib, false).unwrap();
        } else {
            let cleared = lib.load_meeting(&m.id).unwrap();
            history = edit_segment(&lib, &cleared, 0, "Alpha").unwrap();
        }
        edit_segment(&lib, &m, 1, "").unwrap();
        let before = lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            history.replay(&lib, redo).unwrap_err().code(),
            "identity_edit_changed"
        );
        assert_eq!(lib.load_meeting(&m.id).unwrap().segments, before.segments);
    }
}

#[test]
fn spelling_history_refuses_a_name_collision_after_an_independent_edit() {
    for redo in [false, true] {
        let (_tmp, lib, m) = shared_span(&[1]);
        let mut history = edit_segment(&lib, &m, 0, "Charlie").unwrap();
        if redo {
            history.replay(&lib, false).unwrap();
        }
        edit_segment(&lib, &m, 1, if redo { "Charlie" } else { "Alpha" }).unwrap();
        let before = lib.load_meeting(&m.id).unwrap();
        assert_eq!(
            history.replay(&lib, redo).unwrap_err().code(),
            "identity_edit_changed"
        );
        let after = lib.load_meeting(&m.id).unwrap();
        assert_eq!(after.segments, before.segments);
        assert_eq!(after.utterance_people, before.utterance_people);
    }
}

#[test]
fn history_moves_each_kept_sample_with_its_segment_at_a_shared_span() {
    let person = pid(BIA);
    let (_tmp, lib, m) = shared_span(&[1, 2]);
    assert_eq!(m.utterance_people[0].at, m.utterance_people[1].at);
    let samples = |meeting: &Meeting| {
        let mut prints = Vec::new();
        let mut kept = identity_checks::Kept::new();
        for (i, segment) in meeting.segments.iter().enumerate() {
            let mut print = new_voiceprint(
                &person,
                MODEL,
                meeting,
                &basis(i),
                0.0,
                2.0,
                VoiceprintKind::Confirmation,
                Strength::Confirmed,
            );
            print.source.line = Some(segment_fingerprint(segment));
            print.id = print.source.id_for(
                &person,
                MODEL,
                schema::VoiceprintOrigin::of_meeting(meeting),
            );
            kept.extend([identity_checks::saved_voice_entry(&print, &i.to_string())]);
            prints.push(print);
        }
        (prints, kept)
    };
    let (prints, kept) = samples(&m);
    lib.write(|tx| {
        tx.upsert_voiceprints(&person, prints)?;
        identity_checks::write_kept(tx, &person, &kept)
    })
    .unwrap();
    let mut edits = ["Bravo", ""]
        .into_iter()
        .enumerate()
        .map(|(i, text)| SegmentTextEdit {
            fingerprint: segment_fingerprint(&m.segments[i]),
            text: text.into(),
        })
        .collect::<Vec<_>>();
    let apply = |edits: &[SegmentTextEdit]| {
        with_index(&lib, |tx, index| {
            record_review_edit(tx, index, MODEL, |tx, index| {
                edit_transcript_text(tx, index, &m.id, edits, None, None)
            })
        })
    };
    let before = lib.load_voiceprints(&person).unwrap().embeddings;
    assert!(matches!(apply(&edits), Err(Error::InvalidInput(_))));
    assert_eq!(lib.load_meeting(&m.id).unwrap().segments, m.segments);
    assert_eq!(lib.load_voiceprints(&person).unwrap().embeddings, before);
    assert_eq!(identity_checks::read_kept(&lib, &person).unwrap(), kept);

    edits[1].text = "Charlie".into();
    let (_, edit) = apply(&edits).unwrap();
    let mut edit = edit.unwrap();
    for redo in [false, true] {
        edit.replay(&lib, redo).unwrap();
        let saved = lib.load_meeting(&m.id).unwrap();
        assert_eq!(saved.segments[0].text, if redo { "Bravo" } else { "Alpha" });
        let (expected, kept) = samples(&saved);
        let actual = lib.load_voiceprints(&person).unwrap().embeddings;
        assert_eq!(actual.len(), 2);
        for print in expected {
            let found = actual.iter().find(|p| p.id == print.id).unwrap();
            assert_eq!(found.vector_b64, print.vector_b64);
            assert_eq!(found.source.line, print.source.line);
        }
        assert_eq!(identity_checks::read_kept(&lib, &person).unwrap(), kept);
    }
}

#[test]
fn duplicate_segment_ids_rejected_by_transcript_mutation_planners_and_ops() {
    use crate::SpeakerId;
    use crate::ops::{
        MergeKeep, SegmentSplitPoint, SplitSpeakerTarget, plan_line_merge,
        plan_line_restore_fingerprints, plan_line_split, plan_line_text_edits, segment_fingerprint,
    };
    use crate::schema::{Meeting, ProcessingStatus, Segment, Source, Speaker, now};

    let dir = tempfile::tempdir().unwrap();
    let lib = crate::Library::open(dir.path()).unwrap();
    let s1 = SpeakerId::new(1).unwrap();
    let s2 = SpeakerId::new(2).unwrap();
    let mut m = Meeting::new(lib.new_meeting_id().unwrap(), Source::Import, now());
    m.processing.status = ProcessingStatus::Done;
    m.speakers.push(Speaker::new(s1, "system"));
    m.speakers.push(Speaker::new(s2, "system"));
    let mk = |id, speaker, start, end, text: &str, orig: Option<&str>| Segment {
        id,
        track: "system".into(),
        start,
        end,
        text: text.into(),
        original_text: orig.map(str::to_owned),
        speaker: Some(speaker),
        words: Vec::new(),
        speech_overlap: Vec::new(),
    };
    // Three-segment duplicate-ID fixture: S1 ID 7 "Alpha", S2 ID 7 "Bravo two", S2 ID 8 "tail".
    m.segments = vec![
        mk(7, s1, 1.0, 2.0, "Alpha", Some("Original Alpha")),
        mk(7, s2, 3.0, 4.0, "Bravo two", Some("Original Bravo")),
        mk(8, s2, 4.0, 5.0, "tail", None),
    ];

    // Reads still keep first-match semantics.
    assert_eq!(
        line_fingerprints(&m, &[7]),
        Some(vec![segment_fingerprint(&m.segments[0])])
    );

    // Every mutation planner must reject the ambiguous duplicate segment ID.
    assert_dup_err(
        plan_meeting_replacement(&m, "Alpha", "Delta", true),
        "plan_meeting_replacement",
    );
    assert!(
        plan_line_text_edits(&m, &[7, 8], "Charlie tail").is_err(),
        "plan_line_text_edits must reject ambiguous duplicate segment ID 7"
    );
    assert!(
        plan_line_split(&m, &[7, 8], 1, SplitSpeakerTarget::NewSpeaker).is_err(),
        "plan_line_split must reject ambiguous duplicate segment ID 7"
    );
    assert!(
        plan_line_merge(&m, &[7], MergeKeep::First).is_err(),
        "plan_line_merge must reject ambiguous duplicate segment ID 7"
    );
    assert!(
        plan_line_restore_fingerprints(&m, &[7, 8]).is_err(),
        "plan_line_restore_fingerprints must reject duplicate target ID 7"
    );

    // Emptied attachment carrying a duplicate ID must also be rejected.
    let mut attached = m.clone();
    attached.segments = vec![
        mk(7, s1, 1.0, 2.0, "Alpha", Some("Original Alpha")),
        mk(8, s2, 3.0, 4.0, "Bravo", None),
        mk(7, s2, 4.0, 5.0, "", Some("Emptied Bravo")),
    ];
    assert!(
        plan_line_restore_fingerprints(&attached, &[8]).is_err(),
        "plan_line_restore_fingerprints must reject duplicate-ID emptied attachment"
    );

    // Locked mutation ops also reject duplicate target segment IDs on the fresh snapshot.
    crate::ops::with_index(&lib, |tx, idx| {
        tx.create_meeting_dir(&m)?;
        tx.save_meeting(&m)?;
        idx.upsert_meeting(tx, &m)
    })
    .unwrap();
    let fp0 = segment_fingerprint(&m.segments[0]);
    let fp1 = segment_fingerprint(&m.segments[1]);
    let fp2 = segment_fingerprint(&m.segments[2]);
    fn assert_dup_err<T: std::fmt::Debug>(res: crate::Result<T>, op: &str) {
        let msg = res.unwrap_err().to_string();
        assert!(
            msg.contains("duplicate segment ID"),
            "{op} must fail specifically on duplicate segment ID, got: {msg}"
        );
    }
    let edit_err = crate::ops::with_index(&lib, |tx, idx| {
        crate::ops::edit_transcript_text(
            tx,
            idx,
            &m.id,
            &[crate::ops::SegmentTextEdit {
                fingerprint: fp0.clone(),
                text: "Mutated Alpha".into(),
            }],
            None,
            None,
        )
    });
    assert_dup_err(edit_err, "edit_transcript_text");
    let restore_err = crate::ops::with_index(&lib, |tx, idx| {
        crate::ops::restore_transcript_text(tx, idx, &m.id, std::slice::from_ref(&fp0), None, None)
    });
    assert_dup_err(restore_err, "restore_transcript_text");
    // Valid mid-segment split ("Bravo | two tail") that would succeed without duplicate-ID guard.
    let split_err = crate::ops::with_index(&lib, |tx, idx| {
        let spec = crate::ops::SplitSegmentSpec {
            split_segment: Some(SegmentSplitPoint {
                fingerprint: fp1.clone(),
                word_index: 1,
                split_at_s: None,
            }),
            trailing_fingerprints: vec![fp2.clone()],
            target: SplitSpeakerTarget::NewSpeaker,
            fence: None,
        };
        crate::ops::split_transcript_line(tx, idx, &m.id, &spec, "synthetic-model")
    });
    assert_dup_err(split_err, "split_transcript_line");
    let merge_err = crate::ops::with_index(&lib, |tx, idx| {
        let spec = crate::ops::MergeLinesSpec {
            first: vec![fp0.clone()],
            second: vec![fp1.clone(), fp2.clone()],
            keep: MergeKeep::First,
            first_person: None,
            second_person: None,
            speaker_revisions: Default::default(),
            fence: None,
        };
        crate::ops::merge_transcript_lines(
            tx,
            idx,
            &m.id,
            &spec,
            "synthetic-model",
            &crate::config::LiveConfig::default(),
        )
    });
    assert_dup_err(merge_err, "merge_transcript_lines");
    let unchanged = lib.load_meeting(&m.id).unwrap();
    assert_eq!(unchanged.segments[0].text, "Alpha");
    assert_eq!(unchanged.segments[1].text, "Bravo two");
    assert_eq!(unchanged.segments[2].text, "tail");
}
