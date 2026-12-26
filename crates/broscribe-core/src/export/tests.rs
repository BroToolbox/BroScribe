use std::collections::BTreeMap;

use chrono::NaiveDate;

use super::*;
use crate::schema::tests::sample_meeting;
use crate::schema::{Decision, Enrichment, Person, Segment, StatusSource, Word};
use crate::{PersonId, SpeakerId};

const ANA: &str = "p-a1a1a1";
const BO: &str = "p-b2b2b2";
const CY: &str = "p-c3c3c3";

fn pid(s: &str) -> PersonId {
    PersonId::parse(s).unwrap()
}

fn people() -> PeopleLookup {
    PeopleLookup::new([
        Person::new(pid(ANA), "Ana Example"),
        Person::new(pid(BO), "Bo Invented"),
        Person::new(pid(CY), "Cy Made-Up"),
    ])
}

fn result(id: &str, name: &str, markdown: &str, p1: &str, stale: bool) -> TemplateResult {
    TemplateResult {
        template_id: id.into(),
        template_name: name.into(),
        instructions_sha256: "0".repeat(64),
        provider: "fake".into(),
        model: Some("model-x".into()),
        requested_model: None,
        model_reported: true,
        created_at: crate::schema::now(),
        revision: String::new(),
        attribution_revision: String::new(),
        line_people: BTreeMap::from([("P1".to_owned(), pid(p1))]),
        stale,
        markdown: markdown.into(),
    }
}

/// The sample meeting (speaker 1 is Ana; speaker 2 unnamed) with an
/// enrichment whose `P1` is Bo and two template results whose `P1` are Bo
/// and Cy respectively.
fn meeting() -> Meeting {
    let mut m = sample_meeting();
    m.enrichment = Some(Enrichment {
        provider: "fake".into(),
        model: None,
        requested_model: None,
        model_reported: false,
        created_at: crate::schema::now(),
        stale: false,
        revision: String::new(),
        attribution_revision: String::new(),
        line_people: BTreeMap::from([("P1".to_owned(), pid(BO))]),
        summary: "{{S1}} opened; {{P1}} agreed.".into(),
        topics: vec![],
        keywords: vec![],
        tags: vec![],
        decisions: vec![Decision {
            id: "d1".into(),
            text: "Ship the beta".into(),
            at_s: 30.0,
            by_speaker: Some(SpeakerId::new(1).unwrap()),
            by_name: None,
        }],
        actions: vec![
            Action {
                id: "a1".into(),
                text: "Draft notes | share them".into(),
                owner_speaker: None,
                owner_name: Some("P1".into()),
                due: NaiveDate::from_ymd_opt(2026, 11, 20),
                at_s: 61.0,
                status: ActionStatus::Open,
                status_source: StatusSource::Llm,
                status_updated_at: None,
                original_owner: None,
                due_user_set: false,
                stale: false,
            },
            Action {
                id: "a2".into(),
                text: "Book a room".into(),
                owner_speaker: Some(SpeakerId::new(2).unwrap()),
                owner_name: None,
                due: None,
                at_s: 90.0,
                status: ActionStatus::Done,
                status_source: StatusSource::User,
                status_updated_at: None,
                original_owner: None,
                due_user_set: false,
                stale: true,
            },
        ],
        instructions: None,
        template_id: None,
        template_name: None,
    });
    m.template_results = vec![
        result(
            "notes",
            "Meeting notes",
            "Lead: {{S1}}. Budget: {{P1}}.",
            BO,
            false,
        ),
        result("bant", "BANT insights", "Authority: {{P1}}.", CY, true),
    ];
    m
}

fn all() -> Vec<ExportSection> {
    available_sections(&meeting())
}

#[test]
fn sections_parse_and_name() {
    for s in [
        "transcript",
        "summary",
        "decisions",
        "actions",
        "notes",
        "template:bant",
    ] {
        assert_eq!(ExportSection::parse(s).unwrap().name(), s);
    }
    for bad in ["bookmarks", "template:", "template:Bad Id", ""] {
        assert_eq!(
            ExportSection::parse(bad).unwrap_err().code(),
            "invalid_input"
        );
    }
    assert_eq!(ExportFormat::parse("MD").unwrap(), ExportFormat::Markdown);
    assert_eq!(ExportFormat::parse("txt").unwrap().extension(), "txt");
    assert_eq!(ExportFormat::parse("json").unwrap(), ExportFormat::Json);
    assert_eq!(
        ExportFormat::parse("pdf").unwrap_err().code(),
        "invalid_input"
    );
    assert_eq!(
        all().iter().map(ExportSection::name).collect::<Vec<_>>(),
        [
            "summary",
            "decisions",
            "actions",
            "template:notes",
            "template:bant",
            "transcript"
        ]
    );
}

#[test]
fn markdown_export_substitutes_names_per_result() {
    let doc = render_export(&meeting(), &people(), &all(), ExportFormat::Markdown, true).unwrap();
    let md = &doc.content;
    assert!(md.starts_with("# Roadmap review\n"), "{md}");
    assert!(md.contains("## Summary\n\nAna Example opened; Bo Invented agreed."));
    assert!(md.contains("- [00:00:30] Ship the beta (Ana Example)"));
    // Each result's P1 resolves through its own map.
    assert!(md.contains("## Meeting notes\n\nLead: Ana Example. Budget: Bo Invented."));
    assert!(
        md.contains(
            "## BANT insights\n\n*(predates transcript changes)*\n\nAuthority: Cy Made-Up."
        )
    );
    // Only the stale result is marked.
    assert_eq!(md.matches(STALE_MARK).count(), 1);
    assert!(md.contains("[00:00:01] Ana Example: Hello there. Shall we start?"));
    assert!(!md.contains("{{"), "{md}");
    assert!(doc.omitted.is_empty());
    assert_eq!(doc.sections.len(), 6);
}

#[test]
fn actions_render_as_a_table() {
    let table = actions_table(&meeting(), &people(), true);
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines[0], "| Status | Action | Owner | Due | At |");
    assert_eq!(lines[1], "|---|---|---|---|---|");
    assert_eq!(
        lines[2],
        "| Open | Draft notes \\| share them | Bo Invented | 2026-11-20 | 00:01:01 |"
    );
    assert_eq!(
        lines[3],
        "| Done | Book a room (no longer in the latest summary) | Voice 2 |  | 00:01:30 |"
    );
    let mut bare = meeting();
    bare.enrichment = None;
    assert_eq!(actions_table(&bare, &people(), true), "");
}

#[test]
fn timestamps_can_be_left_out() {
    let doc = render_export(&meeting(), &people(), &all(), ExportFormat::Markdown, false).unwrap();
    assert!(doc.content.contains("| Status | Action | Owner | Due |\n"));
    assert!(
        doc.content
            .contains("\nAna Example: Hello there. Shall we start?")
    );
    assert!(doc.content.contains("- Ship the beta (Ana Example)"));
    assert!(!doc.content.contains("[00:00:01]"));
}

#[test]
fn human_and_json_exports_use_their_own_unnamed_speaker_labels() {
    let mut m = meeting();
    let parts = [ExportSection::Transcript];
    for (track, displayed, json_label) in [
        ("audio", "Voice 2", "Speaker 2"),
        ("mic", "Voice 2 (mic)", "Unknown (mic)"),
    ] {
        m.speaker_mut(SpeakerId::new(2).unwrap()).unwrap().track = track.into();
        for format in [ExportFormat::Markdown, ExportFormat::Text] {
            let export = render_export(&m, &people(), &parts, format, true).unwrap();
            assert!(
                export.content.contains(&format!("{displayed}: Yes.")),
                "{}",
                export.content
            );
        }
        let export = render_export(&m, &people(), &parts, ExportFormat::Json, true).unwrap();
        let json: serde_json::Value = serde_json::from_str(&export.content).unwrap();
        assert_eq!(json["transcript"][1]["speaker"], json_label);
    }

    let mut renamed = meeting();
    let person = crate::schema::Person::new(PersonId::parse("p-00000a").unwrap(), "Voice 2");
    let speaker = renamed.speaker_mut(SpeakerId::new(2).unwrap()).unwrap();
    speaker.person_id = Some(person.id.clone());
    speaker.assignment = crate::schema::Assignment::Confirmed;
    let people = PeopleLookup::new([person]);
    let export = render_export(&renamed, &people, &parts, ExportFormat::Json, true).unwrap();
    let json: serde_json::Value = serde_json::from_str(&export.content).unwrap();
    assert_eq!(json["transcript"][1]["speaker"], "Voice 2");
}

#[test]
fn text_and_json_exports() {
    let txt = render_export(&meeting(), &people(), &all(), ExportFormat::Text, true)
        .unwrap()
        .content;
    assert!(txt.contains("SUMMARY\n=======\n\nAna Example opened"));
    assert!(
        txt.contains("- Draft notes | share them (Open, Bo Invented, due 2026-11-20, at 00:01:01)")
    );
    assert!(txt.contains("BANT INSIGHTS\n=============\n\n(predates transcript changes)"));
    assert!(!txt.contains("| Status"));

    let json = render_export(&meeting(), &people(), &all(), ExportFormat::Json, true)
        .unwrap()
        .content;
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["meeting"]["title"], "Roadmap review");
    assert_eq!(
        v["summary"]["text"],
        "Ana Example opened; Bo Invented agreed."
    );
    assert_eq!(v["summary"]["stale"], false);
    assert_eq!(v["actions"]["items"][0]["owner"], "Bo Invented");
    assert_eq!(v["actions"]["items"][1]["owner"], "Speaker 2");
    assert_eq!(v["actions"]["items"][1]["no_longer_in_summary"], true);
    assert_eq!(
        v["templates"][0]["markdown"],
        "Lead: Ana Example. Budget: Bo Invented."
    );
    assert_eq!(v["templates"][1]["markdown"], "Authority: Cy Made-Up.");
    assert_eq!(v["templates"][1]["stale"], true);
    assert_eq!(v["transcript"][0]["speaker"], "Ana Example");
    assert_eq!(v["transcript"][0]["start_s"], 1.0);
    let bare = render_export(&meeting(), &people(), &all(), ExportFormat::Json, false)
        .unwrap()
        .content;
    let v: serde_json::Value = serde_json::from_str(&bare).unwrap();
    assert!(v["transcript"][0].get("start_s").is_none());
}

#[test]
fn a_stale_enrichment_marks_its_sections() {
    let mut m = meeting();
    m.enrichment.as_mut().unwrap().stale = true;
    let md = render_export(&m, &people(), &all(), ExportFormat::Markdown, true)
        .unwrap()
        .content;
    // Summary, decisions, actions and the stale template.
    assert_eq!(md.matches(STALE_MARK).count(), 4);
}

#[test]
fn an_export_hashes_the_transcript_once_for_all_its_results() {
    use crate::index::windows::{meeting_window_revision, window_revisions};

    let mut m = meeting();
    let revision = meeting_window_revision(&m);
    m.enrichment.as_mut().unwrap().revision = revision.clone();
    for result in &mut m.template_results {
        result.revision = revision.clone();
    }
    for format in [
        ExportFormat::Markdown,
        ExportFormat::Text,
        ExportFormat::Json,
    ] {
        let before = window_revisions();
        render_export(&m, &people(), &all(), format, true).unwrap();
        assert_eq!(window_revisions() - before, 1, "{format:?}");
    }
}

#[test]
fn absent_sections_are_omitted_and_reported() {
    // A template result without any enrichment still exports, names resolved.
    let mut m = meeting();
    m.enrichment = None;
    let wanted = [
        ExportSection::Summary,
        ExportSection::Template("notes".into()),
        ExportSection::Template("gone".into()),
        ExportSection::Template("notes".into()),
    ];
    let doc = render_export(&m, &people(), &wanted, ExportFormat::Markdown, true).unwrap();
    assert_eq!(doc.sections, ["template:notes"]);
    assert_eq!(doc.omitted, ["summary", "template:gone"]);
    assert!(
        doc.content
            .contains("Lead: Ana Example. Budget: Bo Invented.")
    );
    assert!(!doc.content.contains("## Summary"));
}

#[test]
fn parity_export_includes_detected_app_and_the_summarys_own_instructions() {
    let mut m = meeting();
    m.app = Some("synthetic-app".into());
    m.tags = vec!["indexed".into()];
    let e = m.enrichment.as_mut().unwrap();
    e.instructions = Some("Include only synthetic examples.".into());
    e.tags = vec!["generated".into()];
    let doc = render_export(
        &m,
        &people(),
        &[ExportSection::Summary],
        ExportFormat::Json,
        false,
    )
    .unwrap();
    let v: Value = serde_json::from_str(&doc.content).unwrap();
    assert_eq!(v["meeting"]["app"], "synthetic-app");
    assert_eq!(v["meeting"]["summary_tags"][0], "generated");
    assert_eq!(v["meeting"]["user_tags"][0], "indexed");
    assert_eq!(
        v["summary"]["instructions"],
        "Include only synthetic examples."
    );
    // Documents for people keep their shape; the instructions are data in JSON.
    let md = render_export(
        &m,
        &people(),
        &[ExportSection::Summary],
        ExportFormat::Markdown,
        false,
    )
    .unwrap();
    assert!(!md.content.contains("Include only synthetic examples"));
}

#[test]
fn json_export_is_compact_single_line() {
    let m = meeting();
    let doc = render_export(&m, &people(), &all(), ExportFormat::Json, true).unwrap();
    assert!(doc.content.ends_with('\n'));
    assert_eq!(doc.content.lines().count(), 1, "JSON export is compact");
    let parsed: Value = serde_json::from_str(&doc.content).unwrap();
    assert_eq!(parsed["meeting"]["id"], m.id.as_str());
}

fn srt(m: &Meeting) -> String {
    render_export(
        m,
        &people(),
        &[ExportSection::Transcript],
        ExportFormat::Srt,
        true,
    )
    .unwrap()
    .content
}

fn segment(id: u32, speaker: u32, start: f64, end: f64, text: &str, words: Vec<Word>) -> Segment {
    Segment {
        original_text: None,
        speech_overlap: Vec::new(),
        id,
        track: "t0".into(),
        speaker: Some(SpeakerId::new(speaker).unwrap()),
        start,
        end,
        text: text.into(),
        words,
    }
}

/// `count` words, one per `step` seconds from `start`, named `w0 w1 …`.
fn timed_words(start: f64, step: f64, count: usize) -> (String, Vec<Word>) {
    let words: Vec<Word> = (0..count)
        .map(|i| Word {
            text: format!("w{i}"),
            start: start + step * i as f64,
            end: start + step * (i as f64 + 0.9),
        })
        .collect();
    let text = words
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    (text, words)
}

/// Every cue of `srt` as (start ms, end ms, lines), checking the framing.
fn cues(srt: &str) -> Vec<(u64, u64, Vec<String>)> {
    fn ms(t: &str) -> u64 {
        let (hms, millis) = t.split_once(',').unwrap();
        let mut parts = hms.split(':').map(|p| p.parse::<u64>().unwrap());
        let (h, m, s) = (
            parts.next().unwrap(),
            parts.next().unwrap(),
            parts.next().unwrap(),
        );
        assert_eq!(millis.len(), 3);
        ((h * 60 + m) * 60 + s) * 1000 + millis.parse::<u64>().unwrap()
    }
    assert!(srt.is_empty() || srt.ends_with("\n\n"));
    srt.split("\n\n")
        .filter(|block| !block.is_empty())
        .enumerate()
        .map(|(i, block)| {
            let mut lines = block.lines();
            assert_eq!(lines.next().unwrap(), (i + 1).to_string());
            let (from, to) = lines.next().unwrap().split_once(" --> ").unwrap();
            let text: Vec<String> = lines.map(str::to_owned).collect();
            assert!(!text.is_empty() && text.iter().all(|l| !l.trim().is_empty()));
            (ms(from), ms(to), text)
        })
        .collect()
}

#[test]
fn srt_is_the_transcript_as_timed_cues() {
    let doc = render_export(&meeting(), &people(), &all(), ExportFormat::Srt, false).unwrap();
    assert_eq!(ExportFormat::parse("SRT").unwrap(), ExportFormat::Srt);
    assert_eq!(ExportFormat::Srt.extension(), "srt");
    assert_eq!(doc.sections, ["transcript"]);
    assert_eq!(
        doc.omitted,
        [
            "summary",
            "decisions",
            "actions",
            "template:notes",
            "template:bant"
        ]
    );
    assert!(!doc.content.starts_with('\u{feff}'));
    assert_eq!(
        doc.content,
        "1\n00:00:01,000 --> 00:00:02,500\nAna Example: Hello there.\n\n\
         2\n00:00:03,000 --> 00:00:04,000\nAna Example: Shall we start?\n\n\
         3\n01:01:01,000 --> 01:01:03,000\nVoice 2: Yes.\n\n"
    );
}

/// Saves `lines` as the pt-BR translation of `m`'s segments.
fn translate(m: &mut Meeting, lines: &[&str]) {
    use crate::schema::{TranscriptTranslation, TranslatedSegment, sha256_hex};
    let segments = std::iter::zip(&m.segments, lines)
        .map(|(s, text)| TranslatedSegment {
            segment_id: s.id,
            track: s.track.clone(),
            start: s.start,
            end: s.end,
            source_text_sha256: sha256_hex(s.text.as_bytes()),
            text: (*text).into(),
        })
        .collect();
    let translation = TranscriptTranslation {
        target_lang: "pt-BR".into(),
        provider: "fake".into(),
        destination: None,
        model: None,
        translated_at: crate::schema::now(),
        source_fingerprint: crate::translation::source_fingerprint(m),
        segments,
    };
    m.translations.insert("pt-BR".into(), translation);
}

#[test]
fn a_saved_translation_replaces_every_line_or_refuses() {
    let mut m = meeting();
    // Speech that starts and ends inside its line.
    m.segments[0].words[0].start = 1.3;
    m.segments[0].words[1].end = 2.2;
    // A corrected line and a current summary: both are tied to the original text.
    let line = crate::ops::segment_fingerprint(&m.segments[1]);
    m.utterance_people.push(crate::schema::UtterancePerson {
        track: line.track,
        start: line.start,
        end: line.end,
        text_sha256: line.text_sha256,
        person_id: pid(BO),
        at: crate::schema::now(),
        live_decision: None,
    });
    let (revision, attribution) = (
        crate::index::meeting_window_revision(&m),
        crate::ops::attribution_revision(&m),
    );
    let summary = m.enrichment.as_mut().unwrap();
    (summary.revision, summary.attribution_revision) = (revision, attribution);
    let export = |m: &Meeting, format, lang| {
        let sections = [ExportSection::Summary, ExportSection::Transcript];
        render_export_in(m, &people(), &sections, format, true, lang)
    };
    let original = export(&m, ExportFormat::Srt, None).unwrap().content;

    // Two words again: their times must not come from the original's words.
    translate(&mut m, &["Oi, gente.", "Vamos?", "Sim."]);
    assert_eq!(
        export(&m, ExportFormat::Srt, None).unwrap().content,
        original
    );
    let srt = export(&m, ExportFormat::Srt, Some("PT-br")).unwrap();
    assert_eq!(
        srt.content,
        "1\n00:00:01,000 --> 00:00:02,500\nAna Example: Oi, gente.\n\n\
         2\n00:00:03,000 --> 00:00:04,000\nBo Invented: Vamos?\n\n\
         3\n01:01:01,000 --> 01:01:03,000\nVoice 2: Sim.\n\n"
    );
    let md = export(&m, ExportFormat::Markdown, Some("pt-BR")).unwrap();
    assert!(md.content.contains("Bo Invented: Vamos?"), "{}", md.content);
    assert!(!md.content.contains("Shall we start?"), "{}", md.content);
    assert!(!md.content.contains(STALE_MARK), "{}", md.content);

    let refused = |m: &Meeting, format, lang| export(m, format, Some(lang)).unwrap_err();
    assert_eq!(
        refused(&m, ExportFormat::Json, "pt-BR").code(),
        "invalid_input"
    );
    assert_eq!(refused(&m, ExportFormat::Srt, "fr").code(), "not_found");
    let summary = [ExportSection::Summary];
    let md = ExportFormat::Markdown;
    let error = render_export_in(&m, &people(), &summary, md, true, Some("pt-BR")).unwrap_err();
    assert!(error.to_string().contains("transcript"), "{error}");
    // One line edited since, one translated to nothing.
    m.segments[0].text = "Hello everyone.".into();
    m.translations.get_mut("pt-BR").unwrap().segments[2].text = " ".into();
    for format in [ExportFormat::Srt, ExportFormat::Markdown] {
        let error = refused(&m, format, "pt-BR");
        assert_eq!(error.code(), "invalid_input");
        assert!(error.to_string().contains("2 transcript line"), "{error}");
    }
}

#[test]
fn srt_without_a_transcript_is_empty_and_reports_it() {
    let mut m = meeting();
    for segment in &mut m.segments {
        segment.text = "  ".into();
    }
    let doc = render_export(
        &m,
        &people(),
        &[ExportSection::Transcript],
        ExportFormat::Srt,
        true,
    )
    .unwrap();
    assert_eq!(doc.content, "");
    assert!(doc.sections.is_empty());
    assert_eq!(doc.omitted, ["transcript"]);
}

#[test]
fn srt_skips_empty_segments_and_numbers_the_cues_in_order() {
    let mut m = meeting();
    m.segments = vec![
        segment(0, 1, 9.0, 10.0, "later", vec![]),
        segment(1, 1, 2.0, 3.0, "   ", vec![]),
        segment(2, 1, 1.0, 2.0, "first", vec![]),
    ];
    let found = cues(&srt(&m));
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].2, ["Ana Example: first"]);
    assert_eq!(found[1].2, ["Ana Example: later"]);
}

#[test]
fn srt_cues_never_overlap_when_segments_do() {
    let mut m = meeting();
    m.segments = vec![
        segment(0, 1, 0.0, 6.0, "long one", vec![]),
        segment(1, 2, 4.0, 9.0, "overlapping", vec![]),
        segment(2, 1, 5.0, 5.0, "empty span", vec![]),
        segment(3, 1, f64::NAN, 1.0, "bad time", vec![]),
    ];
    let found = cues(&srt(&m));
    assert_eq!(found.len(), 4);
    let mut previous_end = 0;
    for (start, end, _) in &found {
        assert!(*start >= previous_end && end > start, "{found:?}");
        previous_end = *end;
    }
    // The overlapping segment stays on time by clamping the preceding cue's end.
    let long = found.iter().find(|c| c.2[0].ends_with("long one")).unwrap();
    assert_eq!((long.0, long.1), (1_000, 4_000));
    let over = found
        .iter()
        .find(|c| c.2[0].ends_with("overlapping"))
        .unwrap();
    assert_eq!((over.0, over.1), (4_000, 5_000));
}

#[test]
fn srt_tied_cues_keep_the_next_distinct_start() {
    let mut m = meeting();
    m.segments = vec![
        segment(0, 1, 0.0, 6.0, "One.", vec![]),
        segment(1, 2, 0.0, 6.0, "Two.", vec![]),
        segment(2, 1, 1.0, 2.0, "Later.", vec![]),
    ];
    let times = |m: &Meeting| {
        cues(&srt(m))
            .into_iter()
            .map(|(start, end, _)| (start, end))
            .collect::<Vec<_>>()
    };
    assert_eq!(times(&m), [(0, 500), (500, 1000), (1000, 2000)]);

    m.segments[2].start = 0.002;
    assert_eq!(times(&m), [(0, 1), (1, 2), (2, 2000)]);

    m.segments[2].start = 0.001;
    assert_eq!(times(&m), [(0, 1), (1, 2), (2, 2000)]);
}

#[test]
fn srt_clamps_long_segment_cue_for_overlapping_short_interjection() {
    let mut m = meeting();
    let (text, words) = timed_words(0.0, 1.0, 30);
    m.segments = vec![
        segment(0, 1, 0.0, 30.0, &text, words),
        segment(1, 2, 10.0, 10.8, "Yeah.", vec![]),
    ];
    let found = cues(&srt(&m));
    let mut previous_end = 0;
    for (start, end, _) in &found {
        assert!(*start >= previous_end && end > start, "{found:?}");
        previous_end = *end;
    }
    let yeah_idx = found
        .iter()
        .position(|c| c.2.iter().any(|l| l.contains("Yeah.")))
        .unwrap();
    assert_eq!((found[yeah_idx].0, found[yeah_idx].1), (10_000, 10_800));
    assert_eq!(found[yeah_idx - 1].1, 10_000);
}

#[test]
fn srt_never_emits_orphan_label_cue_for_slow_first_word_or_long_speaker_name() {
    let mut m = meeting();
    m.segments = vec![segment(0, 1, 10.0, 18.0, "Hello.", vec![])];
    let found = cues(&srt(&m));
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!((found[0].0, found[0].1), (10_000, 18_000));
    assert_eq!(found[0].2, ["Ana Example: Hello."]);

    // Multi-word speaker name wider than 42 chars must be truncated to <=42 chars
    // with its `…:` suffix and stay attached to its spoken text.
    let long_id = PersonId::parse("p-c3c3c3").unwrap();
    let long_person = Person::new(
        long_id.clone(),
        "Prof. Dr. Bartholomew-Wellington-Smythe-Jones",
    );
    let mut m2 = meeting();
    m2.speakers[0].person_id = Some(long_id);
    m2.speakers[0].assignment = crate::schema::Assignment::Confirmed;
    m2.segments = vec![segment(0, 1, 1.0, 3.0, "Hello. World.", vec![])];
    let doc = crate::export::render_export(
        &m2,
        &PeopleLookup::new([long_person]),
        &[crate::export::ExportSection::Transcript],
        crate::export::ExportFormat::Srt,
        true,
    )
    .unwrap()
    .content;
    let found2 = cues(&doc);
    assert_eq!(found2.len(), 1, "{found2:?}");
    for (_, _, lines) in &found2 {
        assert!(lines.iter().all(|l| l.chars().count() <= 42), "{lines:?}");
    }
    assert!(found2[0].2[0].ends_with("…:"), "{:?}", found2[0].2);
    assert_eq!(found2[0].2[0].chars().count(), 42);
    assert_eq!(found2[0].2[1], "Hello. World.");

    // Boundary check: 41-char label (42 with `:`) is kept whole; 42-char label truncates.
    for (len, expect_truncated) in [(41, false), (42, true)] {
        let exact_id = PersonId::parse("p-d4d4d4").unwrap();
        let exact_name = "A".repeat(len);
        let exact_person = Person::new(exact_id.clone(), &exact_name);
        let mut m3 = meeting();
        m3.speakers[0].person_id = Some(exact_id);
        m3.speakers[0].assignment = crate::schema::Assignment::Confirmed;
        m3.segments = vec![segment(0, 1, 1.0, 3.0, "Hi.", vec![])];
        let doc3 = crate::export::render_export(
            &m3,
            &PeopleLookup::new([exact_person]),
            &[crate::export::ExportSection::Transcript],
            crate::export::ExportFormat::Srt,
            true,
        )
        .unwrap()
        .content;
        let found3 = cues(&doc3);
        assert_eq!(found3.len(), 1, "{found3:?}");
        for (_, _, lines) in &found3 {
            assert!(lines.iter().all(|l| l.chars().count() <= 42), "{lines:?}");
        }
        assert_eq!(found3[0].2[0].ends_with("…:"), expect_truncated);
    }
}

#[test]
fn srt_subdivides_oversized_ascii_and_unspaced_cjk_tokens() {
    // 100-char unbroken ASCII token over 20s must split across <=7s cues and <=42-char lines.
    let mut m = meeting();
    let ascii = "x".repeat(100);
    m.segments = vec![segment(0, 1, 0.0, 20.0, &ascii, vec![])];
    let found = cues(&srt(&m));
    assert!(found.len() >= 2, "{found:?}");
    assert!(found[0].2.join(" ").contains(&ascii[..20]), "{found:?}");
    for (start, end, lines) in &found {
        assert!(*end - *start <= 7_000, "{start}..{end} {lines:?}");
        assert!(lines.len() <= 2);
        assert!(lines.iter().all(|l| l.chars().count() <= 42), "{lines:?}");
    }
    let joined_ascii: String = found
        .iter()
        .flat_map(|c| c.2.iter())
        .map(|l| {
            l.strip_prefix("Ana Example:")
                .map(str::trim_start)
                .unwrap_or(l)
        })
        .collect::<Vec<_>>()
        .concat();
    assert_eq!(joined_ascii, ascii);

    // 90-char unspaced CJK sentence over 12s stays Unicode-safe and within limits.
    let cjk = "今日議論された計画来週月曜日までに各担当者が確認して共有する予定です".repeat(3);
    assert!(cjk.chars().count() > 90);
    let mut m2 = meeting();
    m2.segments = vec![segment(0, 1, 0.0, 12.0, &cjk, vec![])];
    let found_cjk = cues(&srt(&m2));
    assert!(found_cjk.len() >= 2, "{found_cjk:?}");
    for (start, end, lines) in &found_cjk {
        assert!(*end - *start <= 7_000, "{start}..{end} {lines:?}");
        assert!(lines.len() <= 2);
        assert!(lines.iter().all(|l| l.chars().count() <= 42), "{lines:?}");
    }
    let joined_cjk: String = found_cjk
        .iter()
        .flat_map(|c| c.2.iter())
        .map(|l| {
            l.strip_prefix("Ana Example:")
                .map(str::trim_start)
                .unwrap_or(l)
        })
        .collect::<Vec<_>>()
        .concat();
    assert_eq!(joined_cjk, cjk);
}

#[test]
fn srt_splits_long_segments_at_words_by_duration() {
    let mut m = meeting();
    // 20 words, 1 s apart: seven seconds per cue at most.
    let (text, words) = timed_words(100.0, 1.0, 20);
    m.segments = vec![segment(0, 1, 100.0, 120.0, &text, words)];
    let found = cues(&srt(&m));
    assert!(found.len() >= 3, "{found:?}");
    for (start, end, lines) in &found {
        assert!(end - start <= 7_000, "{start}..{end}");
        assert!(lines.len() <= 2);
        assert!(lines.iter().all(|l| l.chars().count() <= 42));
    }
    assert_eq!(found[0].0, 100_000);
    assert!(found[0].2[0].starts_with("Ana Example: w0 "));
    // Later cues carry no label, and every word appears once, in order.
    let all: Vec<&str> = found
        .iter()
        .flat_map(|c| c.2.iter())
        .flat_map(|l| l.split(' '))
        .filter(|w| w.starts_with('w') && w[1..].chars().all(|c| c.is_ascii_digit()))
        .collect();
    let expected: Vec<String> = (0..20).map(|i| format!("w{i}")).collect();
    assert_eq!(all, expected.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(!found[1].2[0].contains("Ana"));
    // A cue starts at its first word.
    let second = found[1].2[0].split(' ').next().unwrap();
    let index: u64 = second[1..].parse().unwrap();
    assert_eq!(found[1].0, 100_000 + index * 1000);
}

#[test]
fn srt_wraps_to_two_lines_of_42_characters_then_starts_a_cue() {
    let mut m = meeting();
    let text = vec!["abcdefghi"; 30].join(" ");
    let words: Vec<Word> = (0..30)
        .map(|i| Word {
            text: "abcdefghi".into(),
            start: 10.0 + 0.1 * i as f64,
            end: 10.0 + 0.1 * i as f64 + 0.09,
        })
        .collect();
    m.segments = vec![segment(0, 1, 10.0, 13.0, &text, words)];
    let found = cues(&srt(&m));
    assert!(found.len() >= 3, "{found:?}");
    for (_, _, lines) in &found {
        assert!(lines.len() <= 2);
        assert!(lines.iter().all(|l| l.chars().count() <= 42), "{lines:?}");
    }
    // The first line holds the label and as many words as fit.
    assert_eq!(found[0].2[0], "Ana Example: abcdefghi abcdefghi abcdefghi");
}

#[test]
fn srt_without_word_timings_uses_the_segment_bounds() {
    let mut m = meeting();
    m.segments = vec![
        segment(0, 1, 5.0, 8.25, "no timings here", vec![]),
        // Timings that do not match the words are not trusted either.
        segment(
            1,
            1,
            20.0,
            22.0,
            "three words here",
            vec![Word {
                text: "three".into(),
                start: 0.0,
                end: 90.0,
            }],
        ),
    ];
    let found = cues(&srt(&m));
    assert_eq!(found.len(), 2);
    assert_eq!((found[0].0, found[0].1), (5_000, 8_250));
    assert_eq!((found[1].0, found[1].1), (20_000, 22_000));

    // A long segment without words still splits, inside its bounds.
    let text = vec!["word"; 80].join(" ");
    m.segments = vec![segment(0, 1, 0.0, 30.0, &text, vec![])];
    let found = cues(&srt(&m));
    assert!(found.len() > 4);
    assert_eq!(found[0].0, 0);
    assert_eq!(found.last().unwrap().1, 30_000);
    assert!(found.iter().all(|c| c.1 - c.0 <= 7_000));
}

#[test]
fn srt_uses_the_labels_of_the_clean_transcript() {
    let mut m = meeting();
    m.speaker_mut(SpeakerId::new(2).unwrap()).unwrap().track = "mic".into();
    m.segments[2].speech_overlap = vec![[3661.0, 3662.0]];
    let overlapped = srt(&m);
    assert!(
        overlapped.contains("Overlapping speech: Yes."),
        "{overlapped}"
    );
    m.segments[2].speech_overlap.clear();
    assert!(srt(&m).contains("Voice 2 (mic): Yes."));
}

#[test]
fn saved_notes_join_the_notes_section_of_every_format() {
    let mut m = meeting();
    m.notes_body = Some("Follow up with *finance*.\nSecond line".into());
    assert!(available_sections(&m).contains(&ExportSection::Notes));
    let only = [ExportSection::Notes];

    let md = render_export(&m, &people(), &only, ExportFormat::Markdown, true).unwrap();
    assert!(
        md.content
            .contains("## Saved notes\n\nFollow up with *finance*.\nSecond line\n")
    );
    assert!(!md.content.contains("## Bookmarks and notes"));
    let txt = render_export(&m, &people(), &only, ExportFormat::Text, true).unwrap();
    assert!(
        txt.content
            .contains("SAVED NOTES\n===========\n\nFollow up with *finance*.\nSecond line\n")
    );
    let json = render_export(&m, &people(), &only, ExportFormat::Json, true).unwrap();
    let value: serde_json::Value = serde_json::from_str(&json.content).unwrap();
    assert_eq!(
        value["notes_body"],
        "Follow up with *finance*.\nSecond line"
    );
    assert!(value["notes"].as_array().unwrap().is_empty());

    // Alongside the timed notes both appear; without them the key is absent.
    m.notes.push(crate::schema::Note {
        at_s: 5.0,
        text: "timed".into(),
    });
    let md = render_export(&m, &people(), &only, ExportFormat::Markdown, true).unwrap();
    assert!(
        md.content
            .contains("## Bookmarks and notes\n\n- 00:05 · Note · timed\n\n## Saved notes")
    );
    m.notes_body = None;
    let json = render_export(&m, &people(), &only, ExportFormat::Json, true).unwrap();
    assert!(!json.content.contains("notes_body"));
    assert!(srt(&meeting()).contains("Ana Example"));
}

#[test]
fn render_export_omits_saved_notes_when_notes_section_is_excluded() {
    // `render_export` omits `notes_body` whenever `ExportSection::Notes` is not requested;
    // CLI/MCP default empty-`include` omission is tested in `broscribe-cli`.
    let mut m = meeting();
    m.notes_body = Some("PRIVATE_SAVED_NOTE_BODY".into());
    let rendered = render_export(
        &m,
        &people(),
        &[ExportSection::Transcript],
        ExportFormat::Markdown,
        true,
    )
    .unwrap();
    assert!(!rendered.content.contains("PRIVATE_SAVED_NOTE_BODY"));
}

#[test]
fn follow_up_keeps_only_current_open_tasks_and_never_includes_private_notes() {
    use crate::follow_up::FollowUp;
    let mut m = meeting();
    m.notes_body = Some("Synthetic private edit".into());
    let now = chrono::Utc::now();
    let revision = crate::ops::attribution_revision(&m);
    m.enrichment.as_mut().unwrap().attribution_revision = revision;
    let draft = FollowUp::from_meeting(&m, &people(), now).unwrap();
    assert!(!draft.summary_stale);
    assert_eq!(draft.tasks.len(), 1);
    assert_eq!(draft.tasks[0].owner.as_deref(), Some("Bo Invented"));
    assert!(
        !serde_json::to_string(&draft)
            .unwrap()
            .contains("Synthetic private edit")
    );
    m.enrichment.as_mut().unwrap().stale = true;
    let stale = FollowUp::from_meeting(&m, &people(), now).unwrap();
    assert!(stale.summary_stale && stale.tasks.is_empty());
    assert!(stale.mail.body.is_empty() && stale.invite.agenda.is_empty());
}

#[test]
fn f27_batch_export_filename_is_dated_slugged_and_unique_by_id() {
    let started = chrono::DateTime::parse_from_rfc3339("2026-11-13T14:05:00-03:00").unwrap();
    let id = MeetingId::parse("m-7f3a2c").unwrap();
    assert_eq!(
        batch_export_filename(
            &started,
            Some("Q4 Roadmap: Client X!"),
            &id,
            ExportFormat::Markdown
        ),
        "2026-11-13-q4-roadmap-client-x-m-7f3a2c.md"
    );
    assert_eq!(
        batch_export_filename(&started, None, &id, ExportFormat::Json),
        "2026-11-13-untitled-m-7f3a2c.json"
    );
    assert_eq!(
        batch_export_filename(&started, Some("会議"), &id, ExportFormat::Text),
        "2026-11-13-untitled-m-7f3a2c.txt"
    );
}

#[test]
fn f27_checked_export_dir_guards_roots_noclobber_mode_and_toctou_swap() {
    use crate::cleanup::CheckedExportDir;
    use std::ffi::OsStr;

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let lib = tmp.path().join("lib");
    let out = tmp.path().join("exports");
    std::fs::create_dir_all(lib.join("nested")).unwrap();
    std::fs::create_dir_all(data.join("nested")).unwrap();
    std::fs::create_dir_all(&out).unwrap();
    let plain_file = tmp.path().join("not-a-dir.md");
    std::fs::write(&plain_file, b"existing").unwrap();

    // Rejects library, data_dir, nested subdirectories, missing paths, empty path, and files.
    for bad in [
        lib.clone(),
        lib.join("nested"),
        data.clone(),
        data.join("nested"),
        tmp.path().join("does-not-exist"),
        PathBuf::new(),
        plain_file,
    ] {
        assert_eq!(
            CheckedExportDir::open_outside(&data, &lib, &bad)
                .err()
                .expect("should refuse protected or invalid export dir")
                .code(),
            "invalid_input",
            "{}",
            bad.display()
        );
    }

    #[cfg(unix)]
    {
        let link_to_lib = tmp.path().join("link-to-lib");
        std::os::unix::fs::symlink(&lib, &link_to_lib).unwrap();
        assert_eq!(
            CheckedExportDir::open_outside(&data, &lib, &link_to_lib)
                .err()
                .expect("symlink into library must be refused")
                .code(),
            "invalid_input"
        );
        let link_to_data = tmp.path().join("link-to-data");
        std::os::unix::fs::symlink(&data, &link_to_data).unwrap();
        assert_eq!(
            CheckedExportDir::open_outside(&data, &lib, &link_to_data)
                .err()
                .expect("symlink into data dir must be refused")
                .code(),
            "invalid_input"
        );
    }

    let checked = CheckedExportDir::open_outside(&data, &lib, &out).unwrap();
    assert_eq!(
        checked.path().canonicalize().unwrap(),
        out.canonicalize().unwrap()
    );

    // Invalid filenames refused before touching disk.
    for bad_name in [
        "",
        ".",
        "..",
        "../escape.md",
        "sub/file.md",
        "file.md/",
        "bad\0name.md",
    ] {
        assert_eq!(
            checked
                .write_new_private_file(OsStr::new(bad_name), b"x")
                .unwrap_err()
                .code(),
            "invalid_input",
            "{bad_name}"
        );
        assert_eq!(
            checked
                .entry_exists(OsStr::new(bad_name))
                .unwrap_err()
                .code(),
            "invalid_input",
            "{bad_name}"
        );
    }

    #[cfg(windows)]
    for bad_name in ["bad:name.md", r"bad\name.md"] {
        assert_eq!(
            checked
                .write_new_private_file(OsStr::new(bad_name), b"x")
                .unwrap_err()
                .code(),
            "invalid_input",
            "{bad_name}"
        );
        assert_eq!(
            checked
                .entry_exists(OsStr::new(bad_name))
                .unwrap_err()
                .code(),
            "invalid_input",
            "{bad_name}"
        );
    }

    // Valid Unix clip filenames with colons write cleanly through CheckedExportDir.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let colon_name = OsStr::new("Standup 10:30.wav");
        checked
            .write_new_private_file(colon_name, b"clip-bytes")
            .unwrap();
        assert!(checked.entry_exists(colon_name).unwrap());
        assert_eq!(std::fs::read(out.join(colon_name)).unwrap(), b"clip-bytes");
        let mode = std::fs::metadata(out.join(colon_name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "Unix colon export file must be mode 0600");
        std::fs::remove_file(out.join(colon_name)).unwrap();
    }

    // Multi-file exclusive writes succeed, refuse to clobber, and leave ZERO
    // hidden scratch/temporary files behind (including dotfiles).
    let names = [
        "2026-11-13-sync-m-0000a1.md",
        "2026-11-13-sync-m-0000a2.md",
        "2026-11-13-sync-m-0000a3.md",
    ];
    for (idx, file_name) in names.iter().enumerate() {
        let name = OsStr::new(file_name);
        assert!(!checked.entry_exists(name).unwrap());
        checked
            .write_new_private_file(name, format!("version-{idx}").as_bytes())
            .unwrap();
        assert!(checked.entry_exists(name).unwrap());
        assert_eq!(
            std::fs::read_to_string(out.join(name)).unwrap(),
            format!("version-{idx}")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(out.join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "batch export file must be mode 0600");
        }
    }

    let clobber = checked
        .write_new_private_file(OsStr::new(names[0]), b"overwrite attempt")
        .unwrap_err();
    assert_eq!(clobber.code(), "already_exists");
    assert_eq!(std::fs::read(out.join(names[0])).unwrap(), b"version-0");

    let mut entries: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(
        entries, names,
        "export directory must hold only the visible exported files (no leftover dotfiles)"
    );
    for file_name in names {
        std::fs::remove_file(out.join(file_name)).unwrap();
    }
    assert_eq!(
        std::fs::read_dir(&out).unwrap().count(),
        0,
        "removing visible exported files must leave the directory completely empty"
    );

    // Moving the verified folder into `library` or `data_dir` mid-batch fails
    // closed with `destination_changed` without writing inside protected roots.
    // On Windows NTFS the pinned open directory handle already prevents renaming
    // an open folder out from under `CheckedExportDir`.
    #[cfg(unix)]
    for (label, protected_parent) in [("library", &lib), ("data_dir", &data)] {
        let batch_dir = tmp.path().join(format!("move-to-{label}"));
        std::fs::create_dir_all(&batch_dir).unwrap();
        let checked_dir = CheckedExportDir::open_outside(&data, &lib, &batch_dir).unwrap();
        let moved_inside = protected_parent.join(format!("moved-{label}"));
        std::fs::rename(&batch_dir, &moved_inside).unwrap();
        let err = checked_dir
            .write_new_private_file(OsStr::new("2026-11-13-moved-m-0000a4.md"), b"secret")
            .unwrap_err();
        assert_eq!(err.code(), "destination_changed", "{label}: {err}");
        assert!(
            !moved_inside.join("2026-11-13-moved-m-0000a4.md").exists(),
            "must never write inside {label} after directory move"
        );
    }

    // Swapping the verified folder with a symlink into `library` fails closed
    // with `destination_changed` (writing neither into `library` nor into the moved folder).
    #[cfg(unix)]
    {
        let swap_dir = tmp.path().join("swap-export");
        std::fs::create_dir_all(&swap_dir).unwrap();
        let checked_swap = CheckedExportDir::open_outside(&data, &lib, &swap_dir).unwrap();
        let moved = tmp.path().join("swap-export-original");
        std::fs::rename(&swap_dir, &moved).unwrap();
        std::os::unix::fs::symlink(&lib, &swap_dir).unwrap();
        let second = OsStr::new("2026-11-13-after-swap-m-0000a5.md");
        let err = checked_swap
            .write_new_private_file(second, b"bound write")
            .unwrap_err();
        assert_eq!(err.code(), "destination_changed", "{err}");
        assert!(!lib.join(second).exists());
        assert!(!moved.join(second).exists());
    }

    // Equal-path replacement changes the directory's physical identity (drop the
    // first handle before renaming so NTFS allows the cross-process directory swap,
    // while keeping `old_path` on disk so the volume cannot recycle its file ID).
    let replace_dir = tmp.path().join("replace-empty");
    std::fs::create_dir_all(&replace_dir).unwrap();
    let first_checked = CheckedExportDir::open_outside(&data, &lib, &replace_dir).unwrap();
    let first_identity = first_checked.identity();
    drop(first_checked);
    let old_path = tmp.path().join("replace-empty-old");
    std::fs::rename(&replace_dir, &old_path).unwrap();
    std::fs::create_dir_all(&replace_dir).unwrap();
    let second_checked = CheckedExportDir::open_outside(&data, &lib, &replace_dir).unwrap();
    assert_ne!(
        first_identity,
        second_checked.identity(),
        "replacing an empty directory at the same path must produce a new identity"
    );
}

#[test]
fn checked_export_dir_write_private_file_replaces_atomically_and_blocks_parent_swap() {
    use crate::cleanup::CheckedExportDir;
    use std::ffi::OsStr;

    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let lib = tmp.path().join("lib");
    let out = tmp.path().join("exports");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::create_dir_all(&out).unwrap();

    let checked = CheckedExportDir::open_outside(&data, &lib, &out).unwrap();
    let name = OsStr::new("meeting.md");
    checked.write_private_file(name, b"first version").unwrap();
    assert_eq!(std::fs::read(out.join(name)).unwrap(), b"first version");

    // Replacing an existing file overwrites atomically, keeps mode 0600, and
    // leaves no hidden scratch files behind.
    checked.write_private_file(name, b"second version").unwrap();
    assert_eq!(std::fs::read(out.join(name)).unwrap(), b"second version");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(out.join(name))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let entries: Vec<_> = std::fs::read_dir(&out)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![name.to_os_string()]);

    // Replacing a symlink at the destination leaf replaces the link itself
    // rather than following it into a protected folder.
    #[cfg(unix)]
    {
        let protected = lib.join("meeting.json");
        std::fs::write(&protected, b"protected").unwrap();
        let link = OsStr::new("link.md");
        std::os::unix::fs::symlink(&protected, out.join(link)).unwrap();
        checked.write_private_file(link, b"export bytes").unwrap();
        assert_eq!(std::fs::read(&protected).unwrap(), b"protected");
        assert!(
            std::fs::symlink_metadata(out.join(link))
                .unwrap()
                .file_type()
                .is_file()
        );
        assert_eq!(std::fs::read(out.join(link)).unwrap(), b"export bytes");
    }

    // Swapping the validated parent to a symlink into library or data_dir fails
    // closed with `destination_changed` and leaves both protected roots untouched.
    #[cfg(unix)]
    for (label, protected_root) in [("library", &lib), ("data_dir", &data)] {
        let swap_dir = tmp.path().join(format!("swap-replace-{label}"));
        std::fs::create_dir_all(&swap_dir).unwrap();
        let pinned = CheckedExportDir::open_outside(&data, &lib, &swap_dir).unwrap();
        let moved = tmp.path().join(format!("swap-replace-{label}-orig"));
        std::fs::rename(&swap_dir, &moved).unwrap();
        std::os::unix::fs::symlink(protected_root, &swap_dir).unwrap();
        let leaf = OsStr::new("redirected.md");
        let err = pinned.write_private_file(leaf, b"private").unwrap_err();
        assert_eq!(err.code(), "destination_changed", "{label}: {err}");
        assert!(!protected_root.join(leaf).exists());
        assert!(!moved.join(leaf).exists());
    }

    // On Windows, `CheckedExportDir::open` refuses leaf and ancestor junctions
    // while permitting non-name-surrogate cloud folders, and `write_private_file`
    // atomically replaces open regular files (including 1-char names) while
    // refusing pre-existing file symlinks.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const SHARE_ALL: u32 = 1 | 2 | 4;

        let target = out.join("open-leaf.md");
        checked
            .write_private_file(OsStr::new("open-leaf.md"), b"before open")
            .unwrap();
        let _reader = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(SHARE_ALL)
            .open(&target)
            .unwrap();
        checked
            .write_private_file(OsStr::new("open-leaf.md"), b"after open")
            .unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"after open");

        // 1-code-unit filename must satisfy NT's minimum FILE_RENAME_INFORMATION length.
        checked
            .write_private_file(OsStr::new("x"), b"single-char")
            .unwrap();
        assert_eq!(std::fs::read(out.join("x")).unwrap(), b"single-char");

        let protected = lib.join("meeting.json");
        std::fs::write(&protected, b"protected").unwrap();
        let link_leaf = out.join("reparse-leaf.md");
        if std::os::windows::fs::symlink_file(&protected, &link_leaf).is_ok() {
            assert!(
                checked
                    .write_private_file(OsStr::new("reparse-leaf.md"), b"blocked")
                    .is_err()
            );
            assert!(
                std::fs::symlink_metadata(&link_leaf)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
            assert_eq!(std::fs::read(&protected).unwrap(), b"protected");
        }

        std::fs::create_dir_all(out.join("nested")).unwrap();
        let junction = tmp.path().join("export-junction");
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                out.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        if status.success() {
            assert!(
                CheckedExportDir::open(junction.clone()).is_err(),
                "CheckedExportDir::open must reject a leaf Windows directory junction"
            );
            assert!(
                CheckedExportDir::open(junction.join("nested")).is_err(),
                "CheckedExportDir::open must reject an intermediate ancestor junction"
            );
            let _ = std::fs::remove_dir(&junction);
        }
    }
}
