//! Word scoring on independently checked English references. This module
//! owns no library state. Only the aggregate types below reach results.

use super::alignment::{Token, pairs, tied};
use super::evidence::{Evidence, HypWord, Timing, View};
use super::metrics::{Metric, WordErrors, assignment};
use crate::ranges::{self, Range};
use broscribe_core::{PersonId, SpeakerId};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceWord {
    pub track: String,
    pub word: String,
    pub start: f64,
    pub end: f64,
    /// Stable anonymous label within the recording. Never a system suggestion.
    #[serde(default)]
    pub speaker: Option<String>,
    #[serde(default)]
    pub uncertain: bool,
    #[serde(default)]
    pub overlap: bool,
    /// Optional independent truth for naming. An anonymous label alone
    /// says nothing about enrollment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<PersonId>,
    #[serde(default)]
    pub unregistered: bool,
}

impl ReferenceWord {
    pub(super) fn valid(&self, start: f64, end: f64) -> bool {
        !self.track.trim().is_empty()
            && self.word.split_whitespace().count() == 1
            && self.word.chars().any(char::is_alphanumeric)
            && start <= self.start
            && self.start < self.end
            && self.end <= end
            && (self.uncertain || self.speaker.as_ref().is_some_and(|s| !s.trim().is_empty()))
            && !(self.unregistered && self.person_id.is_some())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceCounts {
    pub correct: usize,
    pub wrong: usize,
    pub absent: usize,
    pub uncertain: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Names {
    pub correct: usize,
    pub wrong: usize,
    pub missing: usize,
    pub kept_anonymous: usize,
}

/// `recognized` partitions correct lexical matches. `human_time` covers
/// *all* reference words, including omissions, using reference intervals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Authorship {
    pub recognized: VoiceCounts,
    /// Inclusive bounds on correct aligned words if duration-optimal
    /// speaker mappings disagree. No individual choice is exposed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recognized_correct_range: Option<[usize; 2]>,
    pub human_time: VoiceCounts,
    pub near_switch: VoiceCounts,
    pub names: Option<Names>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WordCounts {
    pub edits: WordErrors,
    pub correct_text: usize,
    pub uncertain_reference: usize,
    pub overlap: usize,
    pub same_track_overlap: usize,
    pub cross_track_overlap: usize,
    pub estimated_time: usize,
    pub missing_time: usize,
    pub disjoint_time: usize,
    pub ambiguous_alignment: usize,
    pub raw: Authorship,
    pub calibration: Authorship,
    pub displayed: Option<Authorship>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WordScore {
    pub counts: WordCounts,
    pub wer: Metric,
    pub displayed_text_and_voice: Metric,
}

impl WordCounts {
    pub fn score(self) -> WordScore {
        let displayed_text_and_voice = match self.displayed {
            Some(d) if d.recognized_correct_range.is_some() => {
                Metric::unavailable("equally good speaker mappings give different word scores")
            }
            Some(d) if self.correct_text > 0 && d.recognized.uncertain == self.correct_text => {
                Metric::unavailable("no reliable aligned word attribution")
            }
            Some(d) => Metric::ratio(
                d.recognized.correct as f64,
                self.edits.reference_words as f64,
                "all annotated reference words",
                "no reference words",
            ),
            None => Metric::unavailable("displayed evidence unavailable"),
        };
        WordScore {
            wer: self.edits.wer(),
            displayed_text_and_voice,
            counts: self,
        }
    }
}

#[derive(Default)]
struct Context {
    same: bool,
    cross: bool,
    switch: bool,
}

/// Classify simultaneous speech on the original timeline before separating
/// tracks. The same speaker's adjacent words are not a speaker change.
fn contexts(words: &[ReferenceWord]) -> Vec<Context> {
    let mut flags: Vec<_> = words.iter().map(|_| Context::default()).collect();
    let mut order: Vec<_> = (0..words.len()).collect();
    order.sort_by(|&i, &j| words[i].start.total_cmp(&words[j].start));
    for (n, &i) in order.iter().enumerate() {
        let a = &words[i];
        for &j in &order[n + 1..] {
            let b = &words[j];
            // A decimal endpoint can round one float above the sum.
            if b.start > (a.end + 1.0).next_up() {
                break;
            }
            if a.track != b.track && b.start < a.end {
                flags[i].cross = true;
                flags[j].cross = true;
            }
            // Human labels span the recording. Recognizer groups stay local
            // to a track even when a reply comes from another track.
            if !a.uncertain && !b.uncertain && a.speaker != b.speaker {
                flags[i].switch = true;
                flags[j].switch = true;
                if a.track == b.track && b.start < a.end {
                    flags[i].same = true;
                    flags[j].same = true;
                }
            }
        }
    }
    flags
}

struct Track<'a> {
    reference: Vec<(&'a ReferenceWord, &'a Context)>,
    hypothesis: Vec<(&'a HypWord, Token)>,
    /// Intersections between each human interval and raw diarization.
    intersections: Vec<Vec<(SpeakerId, Range)>>,
}

#[derive(Clone, Copy)]
enum Voice {
    Absent,
    Uncertain,
    Group(SpeakerId),
}

/// Fit labels against the diarized timeline, never against the word's
/// assigned speaker. Swapping one word must not change its own ground truth.
struct Mapping<'a> {
    view: &'a View,
    people: BTreeMap<&'a str, usize>,
    groups: BTreeMap<SpeakerId, usize>,
    weights: Vec<Vec<f64>>,
}

impl<'a> Mapping<'a> {
    fn fit(track: &Track<'a>, view: &'a View) -> Self {
        let mut people = BTreeMap::new();
        let mut groups = BTreeMap::new();
        for ((word, _), spans) in track.reference.iter().zip(&track.intersections) {
            if word.uncertain {
                continue;
            }
            if let Some(person) = word.speaker.as_deref() {
                let next = people.len();
                people.entry(person).or_insert(next);
                for &(s, _) in spans {
                    let next = groups.len();
                    groups.entry(view.group(s)).or_insert(next);
                }
            }
        }
        // Simultaneous raw speakers can collapse into a single group.
        // Each person/group pair gets credit once per instant.
        let mut coverage: BTreeMap<_, Vec<Range>> = BTreeMap::new();
        for ((word, _), spans) in track.reference.iter().zip(&track.intersections) {
            if word.uncertain {
                continue;
            }
            if let Some(person) = word.speaker.as_deref() {
                for &(s, span) in spans {
                    let pair = (people[person], groups[&view.group(s)]);
                    coverage.entry(pair).or_default().push(span);
                }
            }
        }
        let mut weights = vec![vec![0.0; groups.len()]; people.len()];
        for ((i, j), spans) in coverage {
            weights[i][j] = ranges::total(&spans);
        }
        Self {
            view,
            people,
            groups,
            weights,
        }
    }

    /// The duration optimum may have many permutations. Minimise and
    /// maximise the number of correct words *within* that optimum, without
    /// assigning a particular word to an arbitrary person in a tie.
    fn count(
        &self,
        words: impl Iterator<Item = (&'a ReferenceWord, Voice)>,
    ) -> (VoiceCounts, Option<[usize; 2]>) {
        let mut counts = VoiceCounts::default();
        let mut votes = vec![vec![0usize; self.groups.len()]; self.people.len()];
        let mut grouped = 0;
        for (word, voice) in words {
            match (word.speaker.as_deref(), voice) {
                _ if word.uncertain => counts.uncertain += 1,
                (None, _) | (_, Voice::Uncertain) => counts.uncertain += 1,
                (_, Voice::Absent) => counts.absent += 1,
                (Some(person), Voice::Group(g)) => {
                    grouped += 1;
                    if let Some(&j) = self.groups.get(&g) {
                        votes[self.people[person]][j] += 1;
                    }
                }
            }
        }
        if grouped == 0 {
            return (counts, None);
        }
        // Round accumulated seconds once per cell. One nanosecond must
        // outweigh every possible vote. Zero-overlap pairs stay unmapped.
        let optimum = |bias: &dyn Fn(usize, usize) -> i128| {
            let weights: Vec<Vec<i128>> = self
                .weights
                .iter()
                .enumerate()
                .map(|(i, row)| {
                    row.iter()
                        .enumerate()
                        .map(|(j, &seconds)| {
                            let ns = (seconds * 1e9).round() as u64;
                            if ns == 0 {
                                0
                            } else {
                                i128::from(ns) * (grouped as i128 + 1) + bias(i, j)
                            }
                        })
                        .collect()
                })
                .collect();
            assignment(&weights, i128::MAX)
        };
        let correct = |mapping: &[Option<usize>], votes: &[Vec<usize>]| {
            mapping
                .iter()
                .zip(votes)
                .filter_map(|(&column, row)| column.map(|j| row[j]))
                .sum::<usize>()
        };
        let first = optimum(&|i, j| -(votes[i][j] as i128));
        let least = correct(&first, &votes);
        let mut other = optimum(&|i, j| votes[i][j] as i128);
        let most = correct(&other, &votes);
        if least == most {
            counts.correct = least;
            counts.wrong = grouped - least;
            return (counts, None);
        }

        // If the score varies, only count pairs whose status cannot change.
        // Each pass removes every disagreement found, then seeks a global
        // optimum differing from the first on any remaining vote.
        let mut variable = 0;
        loop {
            let before = variable;
            for (i, (&a, &b)) in first.iter().zip(&other).enumerate() {
                if a != b {
                    for j in [a, b].into_iter().flatten() {
                        variable += std::mem::take(&mut votes[i][j]);
                    }
                }
            }
            if variable == before || variable == grouped {
                break;
            }
            other = optimum(&|i, j| {
                let votes = votes[i][j] as i128;
                if first[i] == Some(j) { -votes } else { votes }
            });
        }
        counts.correct = correct(&first, &votes);
        counts.wrong = grouped - variable - counts.correct;
        counts.uncertain += variable;
        (counts, Some([least, most]))
    }

    fn human(&self, spans: &[(SpeakerId, Range)]) -> Voice {
        let mut groups = spans.iter().map(|&(s, _)| self.view.group(s));
        let Some(first) = groups.next() else {
            return Voice::Absent;
        };
        if groups.any(|s| s != first) {
            Voice::Uncertain
        } else {
            Voice::Group(first)
        }
    }

    fn score(&self, track: &Track<'a>, matches: &[(usize, Voice)], names: bool) -> Authorship {
        let (human_time, _) = self.count(
            track
                .reference
                .iter()
                .zip(&track.intersections)
                .map(|(&(word, _), spans)| (word, self.human(spans))),
        );
        let recognized = matches.iter().map(|&(i, voice)| {
            let (word, flags) = track.reference[i];
            let voice = match voice {
                Voice::Group(id) => Voice::Group(self.view.group(id)),
                other => other,
            };
            (word, voice, flags.switch)
        });
        let (recognized_counts, recognized_correct_range) =
            self.count(recognized.clone().map(|(r, v, _)| (r, v)));
        let (near_switch, _) = self.count(
            recognized
                .clone()
                .filter_map(|(r, v, near)| near.then_some((r, v))),
        );
        let mut out = Authorship {
            human_time,
            recognized: recognized_counts,
            recognized_correct_range,
            near_switch,
            names: None,
        };
        if names {
            for (word, voice, _) in recognized {
                if !word.uncertain
                    && let Voice::Group(group) = voice
                    && (word.unregistered || word.person_id.is_some())
                {
                    let counts = out.names.get_or_insert_default();
                    match self.view.named.get(&group) {
                        Some(id) if word.person_id.as_ref().is_some_and(|p| p.as_str() == id) => {
                            counts.correct += 1
                        }
                        Some(_) => counts.wrong += 1,
                        None if word.unregistered => counts.kept_anonymous += 1,
                        None => counts.missing += 1,
                    }
                }
            }
        }
        out
    }
}

impl Authorship {
    fn add(&mut self, other: Self) {
        if self.recognized_correct_range.is_some() || other.recognized_correct_range.is_some() {
            let bounds = |s: &Self| {
                s.recognized_correct_range
                    .unwrap_or([s.recognized.correct; 2])
            };
            let (a, b) = (bounds(self), bounds(&other));
            self.recognized_correct_range = Some([a[0] + b[0], a[1] + b[1]]);
        }
        for (sum, part) in [
            (&mut self.recognized, other.recognized),
            (&mut self.human_time, other.human_time),
            (&mut self.near_switch, other.near_switch),
        ] {
            sum.correct += part.correct;
            sum.wrong += part.wrong;
            sum.absent += part.absent;
            sum.uncertain += part.uncertain;
        }
        if let Some(part) = other.names {
            let sum = self.names.get_or_insert_default();
            sum.correct += part.correct;
            sum.wrong += part.wrong;
            sum.missing += part.missing;
            sum.kept_anonymous += part.kept_anonymous;
        }
    }
}

impl Track<'_> {
    fn score(&self, evidence: &Evidence, allow_names: bool, totals: &mut [&mut WordCounts]) {
        let reference: Vec<_> = self
            .reference
            .iter()
            .map(|(r, _)| Token::new(&r.word, r.start, r.end))
            .collect();
        let hypothesis: Vec<_> = self.hypothesis.iter().map(|(_, t)| t.clone()).collect();
        let aligned = pairs(&reference, &hypothesis);
        let insertions = hypothesis.len() - aligned.iter().flatten().count();
        let mut matches = Vec::new();
        for out in totals.iter_mut() {
            out.edits.reference_words += reference.len();
            out.edits.insertions += insertions;
        }
        for (i, &(r, flags)) in self.reference.iter().enumerate() {
            let matched = aligned[i].filter(|&j| reference[i].text == hypothesis[j].text);
            for out in totals.iter_mut() {
                out.uncertain_reference += usize::from(r.uncertain);
                out.same_track_overlap += usize::from(flags.same);
                out.cross_track_overlap += usize::from(flags.cross);
                out.overlap += usize::from(r.overlap || flags.same || flags.cross);
                out.edits.deletions += usize::from(aligned[i].is_none());
                out.edits.substitutions += usize::from(aligned[i].is_some() && matched.is_none());
            }
            let Some(j) = matched else {
                continue;
            };
            let (h, _) = &self.hypothesis[j];
            let disjoint = h.start >= r.end || h.end <= r.start;
            let ambiguous = tied(&reference, i, &hypothesis[j], |k| {
                self.reference[k].0.speaker != r.speaker
            }) || tied(&hypothesis, j, &reference[i], |k| {
                self.hypothesis[k].0.speaker != h.speaker
            });
            for out in totals.iter_mut() {
                out.correct_text += 1;
                out.estimated_time += usize::from(h.timing == Timing::Estimated);
                out.missing_time += usize::from(h.timing == Timing::Region);
                out.disjoint_time += usize::from(disjoint && h.timing == Timing::Measured);
                out.ambiguous_alignment += usize::from(ambiguous);
            }
            let voice = if disjoint || h.timing != Timing::Measured || ambiguous {
                Voice::Uncertain
            } else {
                h.speaker.map_or(Voice::Absent, Voice::Group)
            };
            matches.push((i, voice));
        }
        let raw = Mapping::fit(self, &View::default()).score(self, &matches, false);
        let calibration =
            Mapping::fit(self, &evidence.calibration).score(self, &matches, allow_names);
        let displayed = evidence
            .displayed
            .as_ref()
            .map(|v| Mapping::fit(self, v).score(self, &matches, allow_names));
        for out in totals {
            out.raw.add(raw);
            out.calibration.add(calibration);
            if let (Some(d), Some(score)) = (&mut out.displayed, displayed) {
                d.add(score);
            }
        }
    }
}

/// Emit track scores in source order without serializing track identifiers.
/// A checked annotation covers the entire excerpt, including silent tracks.
pub(super) fn evaluate(
    words: &[ReferenceWord],
    evidence: &Evidence,
    allow_names: bool,
    corpus: &mut Option<WordCounts>,
) -> Option<Vec<WordScore>> {
    if words.iter().any(|r| !evidence.sources.contains(&r.track)) {
        return None;
    }
    let flags = contexts(words);
    let initial = || WordCounts {
        displayed: evidence.displayed.as_ref().map(|_| Authorship::default()),
        ..WordCounts::default()
    };
    let corpus = corpus.get_or_insert_with(initial);
    if evidence.displayed.is_none() {
        corpus.displayed = None;
    }
    let mut scores = Vec::new();
    for track in &evidence.sources {
        let mut reference: Vec<_> = words
            .iter()
            .zip(&flags)
            .filter(|(r, _)| &r.track == track)
            .collect();
        reference.sort_by(|a, b| {
            a.0.start
                .total_cmp(&b.0.start)
                .then(a.0.end.total_cmp(&b.0.end))
        });
        let mut hypothesis = Vec::new();
        for h in evidence.words.iter().filter(|h| &h.track == track) {
            for part in h.text.split_whitespace() {
                let token = Token::new(part, h.start, h.end);
                if !token.text.is_empty() {
                    hypothesis.push((h, token));
                }
            }
        }
        hypothesis.sort_by(|a, b| {
            a.1.start
                .total_cmp(&b.1.start)
                .then(a.1.end.total_cmp(&b.1.end))
        });
        let turns: Vec<_> = evidence
            .turns
            .iter()
            .filter(|t| evidence.tracks.get(&t.speaker) == Some(track))
            .collect();
        let intersections = reference
            .iter()
            .map(|(r, _)| {
                turns
                    .iter()
                    .filter_map(|t| {
                        let (start, end) = (r.start.max(t.start), r.end.min(t.end));
                        (start < end).then_some((t.speaker, (start, end)))
                    })
                    .collect()
            })
            .collect();
        let mut counts = initial();
        Track {
            reference,
            hypothesis,
            intersections,
        }
        .score(evidence, allow_names, &mut [&mut counts, corpus]);
        scores.push(counts.score());
    }
    Some(scores)
}
