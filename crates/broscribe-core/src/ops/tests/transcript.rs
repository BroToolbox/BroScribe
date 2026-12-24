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
