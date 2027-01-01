//! Listening candidates, not corrections. Work on one immutable meeting and
//! only the speech evidence obtained for this request.
use std::collections::BTreeMap;

use broscribe_core::intervals::IntervalIndex;
use broscribe_core::ops;
use broscribe_core::passages::{
    Passage, PassageReason, PassageReport, PassageSource, UncheckedReason,
};
use broscribe_core::schema::{Meeting, ProcessingStatus, Segment, TrackRole};

use crate::ranges::{self, Range};

/// Fill a fresh report. A plain read supplies no speech map. An absent
/// track is unevaluated, never evidence of silence.
pub fn review_passages(
    mut report: PassageReport,
    meeting: &Meeting,
    speech: Option<&BTreeMap<String, Vec<[f64; 2]>>>,
) -> PassageReport {
    let mut tracks = BTreeMap::<&str, Vec<usize>>::new();
    for track in &meeting.tracks {
        tracks.entry(&track.id).or_default();
    }
    if meeting.tracks.is_empty() && meeting.segments.is_empty() && meeting.recording.is_some() {
        // Same legacy fallback as audio::meeting_tracks.
        tracks.entry("t0").or_default();
    }
    for (index, segment) in meeting.segments.iter().enumerate() {
        if segment.start.is_finite() && segment.end.is_finite() && segment.end > segment.start {
            tracks.entry(&segment.track).or_default().push(index);
        }
    }
    let attribution = ops::effective_attribution(meeting);
    let voice_changed = |a: usize, b: usize| {
        if let (Some(a), Some(b)) = (&attribution[a].person_id, &attribution[b].person_id) {
            return a != b;
        }
        let speaker = |i: usize| {
            meeting.segments[i]
                .speaker
                .map(|s| ops::effective_speaker(meeting, s))
        };
        // A line-only correction can split an otherwise unnamed voice.
        matches!((speaker(a), speaker(b)), (Some(x), Some(y))
            if x != y || attribution[a].person_id != attribution[b].person_id)
    };
    let mut candidates = Vec::new();
    for (track, mut indices) in tracks {
        let track_start = candidates.len();
        indices.sort_by(|&a, &b| {
            meeting.segments[a]
                .start
                .total_cmp(&meeting.segments[b].start)
        });
        let role = crate::reprocess::track_role(meeting, track);
        let mut unavailable = outages(meeting, role);
        let lines = indices.iter().map(|&i| &meeting.segments[i]);
        let overlaps = ranges::union(lines.clone().flat_map(|line| {
            line.speech_overlap
                .iter()
                .map(|&[a, b]| (a.max(line.start), b.min(line.end)))
        }));
        let mut add = |(start, end): Range, reason, source| {
            candidates.push(Passage {
                track: track.to_owned(),
                start,
                end,
                reason,
                source,
                segment_ids: Vec::new(),
            });
        };
        for &span in &unavailable {
            add(span, PassageReason::Unavailable, PassageSource::DevicePause);
        }
        for gap in meeting
            .processing
            .missing_audio_gaps
            .iter()
            .filter(|g| g.track == role)
        {
            // A checkpoint is a lower bound, never a measured end. Keep the
            // marker at the known start, even for an open chunk past the tail.
            add(
                (gap.at_s, gap.at_s),
                PassageReason::Unavailable,
                PassageSource::MissingChunk,
            );
            if let Some(duration) = gap.known_min_duration_s {
                unavailable.push((gap.at_s, gap.at_s + duration));
            }
        }
        for span in ranges::subtract(&overlaps, &unavailable) {
            add(span, PassageReason::Overlap, PassageSource::SavedOverlap);
        }
        // A brief answer matters even if it is only a single word. Don't
        // count a touching boundary as overlap or flag the same episode twice.
        let mask = ranges::union(unavailable.iter().chain(&overlaps).copied());
        let spoken: Vec<_> = indices
            .iter()
            .copied()
            .filter(|&i| has_text(&meeting.segments[i]))
            .collect();
        for (index, pair) in spoken.windows(2).enumerate() {
            let (i, j) = (pair[0], pair[1]);
            let (a, b) = (&meeting.segments[i], &meeting.segments[j]);
            // A tied reply may have no speaker. Only call that a change
            // when two distinct nearby voices bracket it on this track.
            let between_voices = || {
                b.speaker.is_none()
                    && !attribution[j].line
                    && spoken.get(index + 2).is_some_and(|&k| {
                        (0.0..=1.0).contains(&(meeting.segments[k].start - b.end))
                            && voice_changed(i, k)
                    })
            };
            if (0.0..=1.0).contains(&(b.start - a.end))
                && b.end - b.start <= 1.5
                && (voice_changed(i, j) || between_voices())
                && mask
                    .get(mask.partition_point(|&(_, end)| end <= b.start))
                    .is_none_or(|&(start, _)| start >= b.end)
            {
                add(
                    (b.start, b.end),
                    PassageReason::ShortReply,
                    PassageSource::SpeakerChange,
                );
            }
        }
        if report.audio_available
            && let Some(observed) = speech.and_then(|s| s.get(track))
        {
            report.checked_tracks.push(track.to_owned());
            // Per-word times may have been interpolated by an edit. Use
            // whole utterances rather than manufacturing gaps between words.
            let covered = lines.filter(|s| has_text(s)).map(|s| (s.start, s.end));
            let blocked = ranges::union(covered.chain(unavailable));
            let observed: Vec<_> = observed
                .iter()
                .map(|&[a, b]| (a.max(0.), b.min(meeting.duration_s)))
                .collect();
            for span in ranges::subtract_merged(&observed, &blocked) {
                // Ignore small differences at detector / ASR boundaries,
                // but keep an isolated short answer in full.
                let adjacent = blocked.partition_point(|&(_, end)| end < span.0);
                if span.1 - span.0 >= 0.16
                    || blocked
                        .get(adjacent)
                        .is_none_or(|&(start, _)| start > span.1)
                {
                    add(
                        span,
                        PassageReason::PossibleOmission,
                        PassageSource::LocalVad,
                    );
                }
            }
        } else {
            let reason = if !report.audio_available {
                UncheckedReason::AudioUnavailable
            } else if !matches!(
                meeting.processing.status,
                ProcessingStatus::Done | ProcessingStatus::Analyzed
            ) {
                UncheckedReason::MeetingNotReady
            } else if meeting
                .models
                .vad
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
            {
                UncheckedReason::UnknownDetector
            } else if speech.is_none() {
                UncheckedReason::NotRequested
            } else if super::possible_echo(meeting, role) {
                UncheckedReason::PossibleEcho
            } else {
                UncheckedReason::IncompleteAudio
            };
            report.unchecked_tracks.insert(track.to_owned(), reason);
        }
        if role != TrackRole::Participant && !super::possible_echo(meeting, role) {
            // A punctuation cue is weaker than any of the evidence above.
            // Keep the original warning if it already covers this exchange.
            let mut stronger = None;
            let track_end = candidates.len();
            let mut previous: Option<&Segment> = None;
            for i in spoken {
                let line = &meeting.segments[i];
                if line.speaker.is_none() || attribution[i].line || line.original_text.is_some() {
                    previous = None;
                    continue;
                }
                // Raw IDs matter: two different voices merged by the user
                // or shown under one name are not a missed diarizer turn.
                let before = previous
                    .filter(|s| s.speaker == line.speaker && s.end <= line.start + SAMPLE_S);
                reply_cues(line, before, |(from, end), (start, to)| {
                    if !(-SAMPLE_S..=1.0 + SAMPLE_S).contains(&(start - end)) || to - start > 1.5 {
                        return;
                    }
                    // A sub-sample overlap with the preceding segment would
                    // otherwise give its ID to this reply as well.
                    let start = before.map_or(start, |s| start.max(s.end));
                    if start >= to {
                        return;
                    }
                    let evidence = stronger.get_or_insert_with(|| {
                        IntervalIndex::new(
                            candidates[track_start..track_end]
                                .iter()
                                .map(|p| (p.start, p.end, ()))
                                .chain(mask.iter().map(|&(a, b)| (a, b, ())))
                                .collect(),
                        )
                    });
                    // A long preceding turn may have an unrelated overlap
                    // outside the two seconds heard before this reply.
                    let from = from.max(start - 2.);
                    if evidence
                        .touching(from, to)
                        .any(|&(a, b, _)| a < to && (b > from || a == from))
                    {
                        return;
                    }
                    candidates.push(Passage {
                        track: track.to_owned(),
                        start,
                        end: to,
                        reason: PassageReason::PossibleSpeakerChange,
                        source: PassageSource::ReplyCue,
                        segment_ids: Vec::new(),
                    });
                });
                previous = Some(line);
            }
        }
    }
    report.speech_checked = !report.checked_tracks.is_empty();
    select_passages(report, meeting, candidates)
}

// Token times can disagree by fractions of a sample after f32 conversion.
const SAMPLE_S: f64 = 1.0 / super::TARGET_RATE as f64;

/// After a statement require an explicitly punctuated affirmative. Reserve
/// negatives and bare replies for questions. "No further changes" is neither.
fn reply_length<'a>(before: &str, words: impl Iterator<Item = &'a str>) -> Option<usize> {
    let before = before.trim_end();
    if !before.ends_with(['?', '.', '!']) || !before.chars().any(char::is_alphanumeric) {
        return None;
    }
    let mut words = words.peekable();
    let first = words.next()?;
    let head = first.strip_suffix([',', '.', '!']).unwrap_or(first);
    let yes = ["yes", "yeah", "yep"]
        .iter()
        .any(|w| head.eq_ignore_ascii_case(w));
    let no = head.eq_ignore_ascii_case("no") || head.eq_ignore_ascii_case("nope");
    if !(yes || no && before.ends_with('?')) {
        return None;
    }
    if !first.ends_with(',') {
        return (first.ends_with(['.', '!']) || before.ends_with('?') && words.peek().is_none())
            .then_some(1);
    }
    // Include a brief qualification ("No, Monday, not Friday."). In a longer sentence
    // take only the timed affirmative interjection.
    for n in 2..=4 {
        let Some(word) = words.next() else { break };
        if word.contains('?') || !word.chars().any(char::is_alphanumeric) {
            return None;
        }
        if word.ends_with(['.', '!']) || (words.peek().is_none() && !word.ends_with(',')) {
            return Some(n);
        }
    }
    yes.then_some(1)
}

/// One diarizer turn can contain both sides of an exchange. Only localize
/// a fragment when the saved words match the text and have ordered times.
fn reply_cues(line: &Segment, before: Option<&Segment>, mut emit: impl FnMut(Range, Range)) {
    if line.words.is_empty() {
        if let Some(q) = before
            && let Some(n) = reply_length(&q.text, line.text.split_whitespace())
            && line.text.split_whitespace().count() == n
        {
            emit((q.start, q.end), (line.start, line.end));
        }
        return;
    }
    let mut last = line.start;
    if !line.words.iter().all(|w| {
        let ordered = last <= w.start + SAMPLE_S && w.start < w.end && w.end <= line.end;
        last = w.end;
        ordered
    }) || !line
        .words
        .iter()
        .map(|w| w.text.as_str())
        .eq(line.text.split_whitespace())
    {
        return;
    }
    let mut previous = before.map(|s| (s.text.as_str(), (s.start, s.end)));
    for (i, word) in line.words.iter().enumerate() {
        if let Some((text, span)) = previous
            && let Some(n) = reply_length(text, line.words[i..].iter().map(|w| w.text.as_str()))
        {
            emit(span, (word.start, line.words[i + n - 1].end));
        }
        previous = Some((&word.text, (word.start, word.end)));
    }
}

fn select_passages(
    mut report: PassageReport,
    meeting: &Meeting,
    candidates: Vec<Passage>,
) -> PassageReport {
    // Give each signal a chance before a frequent one fills all five slots.
    let mut groups = BTreeMap::<_, Vec<Passage>>::new();
    for passage in candidates {
        let reason = passage.reason;
        *report
            .counts
            .entry(passage.track.clone())
            .or_default()
            .entry(reason)
            .or_default() += 1;
        groups.entry(reason).or_default().push(passage);
    }
    // Start with a long signal, then spread the five listens across the
    // meeting. Measure from the nearest selected interval, not its start.
    while !groups.is_empty() && report.passages.len() < 5 {
        for group in groups.values_mut() {
            let distance = |p: &Passage| {
                report
                    .passages
                    .iter()
                    .map(|q| (q.start - p.end).max(p.start - q.end).max(0.))
                    .fold(f64::INFINITY, f64::min)
            };
            let next = group
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| {
                    distance(a)
                        .total_cmp(&distance(b))
                        .then_with(|| (a.end - a.start).total_cmp(&(b.end - b.start)))
                        .then_with(|| b.start.total_cmp(&a.start))
                })
                .expect("nonempty reason group")
                .0;
            report.passages.push(group.remove(next));
            if report.passages.len() == 5 {
                break;
            }
        }
        groups.retain(|_, group| !group.is_empty());
    }
    report.passages.sort_by(|a, b| a.start.total_cmp(&b.start));
    let index = IntervalIndex::new(
        meeting
            .segments
            .iter()
            .map(|s| (s.start, s.end, s))
            .collect(),
    );
    for passage in &mut report.passages {
        if passage.start < passage.end {
            passage.segment_ids = index
                .touching(passage.start, passage.end)
                .filter(|(a, b, s)| {
                    s.track == passage.track && a.max(passage.start) < b.min(passage.end)
                })
                .map(|(_, _, s)| s.id)
                .collect();
        }
    }
    report
}

fn has_text(s: &Segment) -> bool {
    !s.text.trim().is_empty() || s.words.iter().any(|w| !w.text.trim().is_empty())
}

fn outages(meeting: &Meeting, role: TrackRole) -> Vec<Range> {
    ranges::union(
        meeting
            .track_pauses
            .iter()
            .filter(|p| p.track == role)
            .map(|p| {
                (
                    p.from_s.max(0.0),
                    p.to_s.unwrap_or(meeting.duration_s).min(meeting.duration_s),
                )
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::schema::{
        self, GroupOrigin, MissingAudioGap, Source, SpeakerGroup, Track, TrackPause,
    };
    use broscribe_core::{MeetingId, SpeakerId};

    fn meeting() -> Meeting {
        let mut m = Meeting::new(MeetingId::random(), Source::Recording, schema::now());
        m.duration_s = 25.0;
        m.tracks = vec![
            Track {
                id: "local".into(),
                role: TrackRole::Mic,
            },
            Track {
                id: "remote".into(),
                role: TrackRole::System,
            },
        ];
        m
    }

    fn review(m: &Meeting, observed: &[[f64; 2]]) -> PassageReport {
        let r = PassageReport::new(std::path::Path::new("."), m, true).unwrap();
        review_passages(
            r,
            m,
            Some(&BTreeMap::from([("remote".to_string(), observed.to_vec())])),
        )
    }

    fn exchange() -> Meeting {
        let mut m = meeting();
        let voice = Some(SpeakerId::new(1).unwrap());
        m.segments = vec![
            Segment::new(1, "remote", voice, 1., 3., "Can you start on Friday?"),
            Segment::new(2, "remote", voice, 3.25, 4., "No, Monday."),
        ];
        m
    }

    #[test]
    fn a_question_and_answer_under_one_speaker_suggest_only_the_answer() {
        let mut m = exchange();
        m.segments.reverse();
        let report = PassageReport::new(std::path::Path::new("."), &m, false).unwrap();
        let report = review_passages(report, &m, None);
        assert!(!report.speech_checked);
        assert_eq!(
            report.counts["remote"][&PassageReason::PossibleSpeakerChange],
            1
        );
        assert_eq!(
            report.passages,
            [Passage {
                track: "remote".into(),
                start: 3.25,
                end: 4.,
                reason: PassageReason::PossibleSpeakerChange,
                source: PassageSource::ReplyCue,
                segment_ids: vec![2],
            }]
        );
    }

    #[test]
    fn a_merged_exchange_requires_matching_unedited_word_times() {
        let mut m = meeting();
        let text = "Ready? YES! Good. Yeah, we are on time.";
        let mut line = Segment::new(7, "remote", Some(SpeakerId::new(1).unwrap()), 1., 9., text);
        line.words = text
            .split_whitespace()
            .enumerate()
            .map(|(i, text)| {
                let start = 1. + i as f64;
                schema::Word {
                    text: text.into(),
                    start,
                    end: start + 1.,
                }
            })
            .collect();
        line.words[2].end += 0.000_000_3;
        m.segments.push(line);
        let report = review(&m, &[]);
        assert_eq!(report.passages.len(), 2);
        for (answer, span) in report.passages.iter().zip([(2., 3.), (4., 5.)]) {
            assert_eq!(answer.reason, PassageReason::PossibleSpeakerChange);
            assert_eq!(answer.segment_ids, [7]);
            assert_eq!((answer.start, answer.end), span);
        }
        m.segments[0].original_text = Some("Ready? Next item.".into());
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[0].original_text = None;
        m.segments[0].words[1].start = 1.99;
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[0].words[1].start = 2.;
        m.segments[0].words[1].text = "No.".into();
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[0].words.clear();
        assert!(review(&m, &[]).passages.is_empty());
    }

    #[test]
    fn same_speaker_hints_require_a_brief_complete_exchange_on_a_shared_track() {
        let mut m = exchange();
        for reply in [
            "No?",
            "No further changes.",
            "Yes, that was the plan.",
            "Yes. Next.",
            "Maybe.",
        ] {
            m.segments[1].text = reply.into();
            assert!(review(&m, &[]).passages.is_empty(), "{reply}");
        }
        m.segments[1].text = "No, Monday, not Friday.".into();
        assert_eq!(review(&m, &[]).passages.len(), 1);
        m.segments[1].text = "Yeah".into();
        m.segments[1].start = 4.;
        m.segments[1].end = 5.5;
        assert_eq!(review(&m, &[]).passages.len(), 1);
        m.segments[1].end = 5.51;
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[1].start = 4.01;
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[1].start = 4.;
        m.segments[1].end = 5.;
        m.segments[1].track = "local".into();
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[0].track = "local".into();
        assert!(review(&m, &[]).passages.is_empty());
        m.tracks[0].role = TrackRole::Participant;
        assert!(review(&m, &[]).passages.is_empty());
        m.tracks[0].role = TrackRole::Mixed;
        assert_eq!(review(&m, &[]).passages.len(), 1);
        m.segments[0].text = "Start on Friday.".into();
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[1].text = "Yeah.".into();
        m.segments[1].start = 3. - 0.000_000_3;
        m.segments[1].end = 3.5;
        let report = review(&m, &[]);
        assert_eq!(report.passages.len(), 1);
        assert_eq!(report.passages[0].segment_ids, [2]);
        assert_eq!(report.passages[0].start, 3.);
        m.segments[1].text = "No.".into();
        assert!(review(&m, &[]).passages.is_empty());
    }

    #[test]
    fn stronger_evidence_takes_precedence_over_a_same_speaker_hint() {
        let mut m = exchange();
        let only = |m: &Meeting, speech: &[[f64; 2]], reason| {
            let report = review(m, speech);
            assert_eq!(report.passages.len(), 1);
            assert_eq!(report.passages[0].reason, reason);
        };
        only(&m, &[[3., 3.25]], PassageReason::PossibleOmission);
        m.segments[1].speech_overlap.push([3.5, 3.8]);
        only(&m, &[], PassageReason::Overlap);
        m.segments[1].speech_overlap.clear();
        m.processing.missing_audio_gaps.push(MissingAudioGap {
            track: TrackRole::System,
            seq: 2,
            at_s: 3.1,
            at_end: false,
            known_min_duration_s: None,
        });
        only(&m, &[], PassageReason::Unavailable);
        m.processing.missing_audio_gaps.clear();
        m.segments[1].speaker = Some(SpeakerId::new(2).unwrap());
        only(&m, &[], PassageReason::ShortReply);
        m.speaker_groups.push(SpeakerGroup::new(
            SpeakerId::new(1).unwrap(),
            [SpeakerId::new(2).unwrap()],
            GroupOrigin::User,
        ));
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[1].speaker = None;
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[1].speaker = m.segments[0].speaker;
        let person_id = broscribe_core::PersonId::random();
        for line in &m.segments {
            m.utterance_people.push(schema::UtterancePerson {
                track: line.track.clone(),
                start: line.start,
                end: line.end,
                text_sha256: schema::sha256_hex(line.text.as_bytes()),
                person_id: person_id.clone(),
                at: schema::now(),
                live_decision: None,
            });
        }
        assert!(review(&m, &[]).passages.is_empty());
    }

    #[test]
    fn only_observed_speech_without_same_track_text_or_a_capture_outage_is_a_candidate() {
        let mut m = meeting();
        m.models.vad = Some("local-detector".into());
        m.processing.status = ProcessingStatus::Done;
        m.segments = vec![
            Segment::new(1, "remote", None, 1.0, 3.0, "Friday?"),
            Segment::new(2, "local", None, 3.0, 4.0, "Okay"),
            Segment::new(3, "remote", None, 4.0, 6.0, "Monday"),
        ];
        m.track_pauses.push(TrackPause {
            track: TrackRole::System,
            from_s: 3.5,
            to_s: Some(4.0),
        });
        m.processing.missing_audio_gaps.push(MissingAudioGap {
            track: TrackRole::Mic,
            seq: 5,
            at_s: 25.0,
            at_end: true,
            known_min_duration_s: None,
        });
        let saved = review(&m, &[]);
        assert_eq!(saved.passages.len(), 2);
        let checked = review(&m, &[[1.0, 3.0], [3.2, 4.0], [5.0, 6.0]]);
        assert_eq!(checked.checked_tracks, ["remote"]);
        assert_eq!(
            checked.unchecked_tracks["local"],
            UncheckedReason::PossibleEcho
        );
        let items = checked.passages;
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].reason, PassageReason::PossibleOmission);
        assert_eq!((items[0].start, items[0].end), (3.2, 3.5));
        assert!(items[0].segment_ids.is_empty());
        assert_eq!(items[1].source, PassageSource::DevicePause);
        assert_eq!(items[2].source, PassageSource::MissingChunk);
        assert_eq!((items[2].start, items[2].end), (25., 25.));
        m.track_pauses.clear();
        assert!(!saved.matches(&m));
    }

    #[test]
    fn short_response_respects_speaker_corrections_and_touching_boundaries() {
        let mut m = meeting();
        let a = SpeakerId::new(1).unwrap();
        let b = SpeakerId::new(2).unwrap();
        let mut question = Segment::new(1, "remote", Some(a), 1.0, 4.0, "Friday?");
        question.speech_overlap = vec![[3., 3.9], [3.8, 4.]];
        m.segments = vec![
            Segment::new(2, "remote", Some(b), 4.0, 4.3, "No"),
            question,
            Segment::new(3, "local", None, 3.0, 4.5, "Right"),
        ];
        let report = review(&m, &[]);
        assert_eq!(report.passages.len(), 2);
        assert_eq!(report.passages[0].segment_ids, [1]);
        assert_eq!(report.passages[1].reason, PassageReason::ShortReply);
        assert_eq!(report.passages[1].segment_ids, [2]);
        m.speaker_groups
            .push(SpeakerGroup::new(a, [b], GroupOrigin::User));
        assert!(!report.matches(&m));
        assert_eq!(review(&m, &[]).passages.len(), 1);
        m.utterance_people.push(schema::UtterancePerson {
            track: "remote".into(),
            start: 4.,
            end: 4.3,
            text_sha256: schema::sha256_hex(b"No"),
            person_id: broscribe_core::PersonId::random(),
            at: schema::now(),
            live_decision: None,
        });
        assert_eq!(
            review(&m, &[]).passages[1].reason,
            PassageReason::ShortReply
        );
    }

    #[test]
    fn an_unassigned_brief_reply_requires_two_distinct_nearby_voices_on_its_track() {
        let mut m = meeting();
        let a = SpeakerId::new(1).unwrap();
        let b = SpeakerId::new(2).unwrap();
        m.segments = vec![
            Segment::new(1, "remote", Some(a), 1., 3., "Monday?"),
            Segment::new(2, "remote", None, 3.25, 3.75, "No"),
            Segment::new(3, "local", Some(b), 3.8, 6., "Tuesday"),
        ];
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[2].track = "remote".into();
        let report = review(&m, &[]);
        assert_eq!(report.passages.len(), 1);
        assert_eq!(report.passages[0].reason, PassageReason::ShortReply);
        assert_eq!(report.passages[0].segment_ids, [2]);
        m.segments[2].speaker = Some(a);
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[2].speaker = Some(b);
        m.segments[2].start = 5.;
        assert!(review(&m, &[]).passages.is_empty());
        m.segments[2].start = 3.8;
        m.segments[1].speech_overlap = vec![[3.25, 3.75]];
        let report = review(&m, &[]);
        assert_eq!(report.passages.len(), 1);
        assert_eq!(report.passages[0].reason, PassageReason::Overlap);
    }

    #[test]
    fn a_frequent_signal_cannot_hide_a_later_omission_or_distort_the_totals() {
        let mut m = meeting();
        let mut line = Segment::new(0, "remote", None, 0., 10., "No, no.");
        line.speech_overlap = (0..8).map(|i| [i as f64, i as f64 + 0.5]).collect();
        m.segments.push(line);
        let report = review(&m, &[[9.8, 10.1], [23., 23.12]]);
        assert_eq!(report.counts["remote"][&PassageReason::Overlap], 8);
        assert_eq!(report.counts["remote"][&PassageReason::PossibleOmission], 1);
        assert_eq!(report.passages.len(), 5);
        assert_eq!(report.passages[0].start, 0.);
        assert_eq!(report.passages[3].start, 7.);
        assert_eq!(report.passages.last().unwrap().start, 23.);
    }
}
