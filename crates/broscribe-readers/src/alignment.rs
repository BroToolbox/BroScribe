//! Caption identity evidence. Recomputed from the latest revisions; one ASR
//! span is one vote, even if caption ids or display names change.
use crate::captions::{folded_name, normalize_name};
use crate::{CaptionEvent, RosterMember};
use broscribe_core::intervals::IntervalIndex;
use broscribe_core::schema::{
    Assignment, Person, Speaker, Strength, Voiceprint, VoiceprintKind, VoiceprintOrigin,
    VoiceprintSource, now, voiceprint_id,
};
use broscribe_core::{MeetingId, PersonId, SpeakerId};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Track {
    Mic,
    System,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setup {
    Headphones,
    Speakerphone,
    HybridRoom,
    InPerson,
}

#[derive(Clone, Debug)]
pub struct AsrSpan {
    /// Stable identity of this ASR turn/word span, never a caption id.
    pub id: String,
    pub speaker_id: SpeakerId,
    pub track: Track,
    pub start_s: f64,
    pub end_s: f64,
    pub text: String,
}
#[derive(Clone, Debug, PartialEq)]
pub struct CaptionNaming {
    pub speaker_id: SpeakerId,
    pub name: String,
    pub is_self: bool,
    pub distinct_spans: usize,
    pub purity: f64,
    pub start_s: f64,
    pub end_s: f64,
    /// The agreeing ASR spans, time-ordered: the speech the naming rests on.
    pub ranges: Vec<[f32; 2]>,
}

/// Latest revision per caption id, in id order so every evaluation visits
/// captions in the same order.
#[derive(Default)]
pub struct CaptionAligner {
    latest: BTreeMap<String, CaptionEvent>,
}
impl CaptionAligner {
    pub fn ingest(&mut self, caption: CaptionEvent) {
        if self
            .latest
            .get(&caption.caption_id)
            .is_none_or(|old| caption.revision > old.revision)
        {
            self.latest.insert(caption.caption_id.clone(), caption);
        }
    }
    pub fn names(&self, spans: &[AsrSpan], setup: Setup) -> Vec<CaptionNaming> {
        // Choose one best matching ASR span per caption, then newest evidence
        // per ASR span. This also withdraws a contradictory earlier revision.
        let mut votes: BTreeMap<(u8, &str), (&AsrSpan, &CaptionEvent, usize)> = BTreeMap::new();
        let mut conflicts = HashSet::new();
        // Lazily compute each ASR span's content word set at most once across
        // all captions instead of re-tokenizing O(C × S) times.
        let span_words: Vec<std::cell::OnceCell<HashSet<String>>> =
            vec![std::cell::OnceCell::new(); spans.len()];
        let index = IntervalIndex::new(
            spans
                .iter()
                .enumerate()
                .filter(|(_, s)| s.start_s.is_finite() && s.end_s.is_finite())
                .map(|(idx, s)| (s.start_s, s.end_s, idx))
                .collect(),
        );

        for caption in self.latest.values() {
            let words = content_words(&caption.text);
            if words.len() < 2 {
                continue;
            }
            let min_end = caption.start_s - 2.0;
            let max_start = caption.end_s + 2.0;

            let mut best: Option<(&AsrSpan, f64, f64)> = None;
            let mut tied_other_speaker = false;
            for &(_, _, span_idx) in index.touching(min_end, max_start) {
                let span = &spans[span_idx];
                if !eligible(caption.is_self, span.track, setup) {
                    continue;
                }
                let asr = span_words[span_idx].get_or_init(|| content_words(&span.text));
                let overlap = words.intersection(asr).count() as f64 / words.len() as f64;
                if overlap < 0.6 {
                    continue;
                }
                let time =
                    (span.end_s.min(caption.end_s) - span.start_s.max(caption.start_s)).max(0.0);
                match best {
                    None => {
                        best = Some((span, time, overlap));
                        tied_other_speaker = false;
                    }
                    Some((cur, cur_t, cur_o)) => {
                        let cmp = time
                            .total_cmp(&cur_t)
                            .then_with(|| overlap.total_cmp(&cur_o));
                        match cmp {
                            std::cmp::Ordering::Greater => {
                                best = Some((span, time, overlap));
                                tied_other_speaker = false;
                            }
                            std::cmp::Ordering::Equal => {
                                if span.speaker_id != cur.speaker_id {
                                    tied_other_speaker = true;
                                }
                                if span.id < cur.id {
                                    best = Some((span, time, overlap));
                                }
                            }
                            std::cmp::Ordering::Less => {}
                        }
                    }
                }
            }
            let Some((span, _, _)) = best else {
                continue;
            };
            if tied_other_speaker {
                continue;
            }
            let key = (
                if span.track == Track::Mic { 0 } else { 1 },
                span.id.as_str(),
            );
            if let Some((_, old, _)) = votes.get(&key)
                && caption.observed_s == old.observed_s
                && (caption.is_self != old.is_self
                    || folded_name(&caption.speaker_name) != folded_name(&old.speaker_name))
            {
                conflicts.insert(key);
                continue;
            }
            // Newest observation wins. Equal observations of one name are
            // the same evidence: the one with more content words (the
            // word gate below), then the smaller caption id, so the result
            // never depends on visiting order; only a newer observation
            // lifts a same-time conflict.
            let replace = votes.get(&key).is_none_or(|(_, old, old_words)| {
                caption.observed_s > old.observed_s
                    || (caption.observed_s == old.observed_s
                        && (words.len(), std::cmp::Reverse(&caption.caption_id))
                            > (*old_words, std::cmp::Reverse(&old.caption_id)))
            });
            if replace {
                if votes
                    .get(&key)
                    .is_none_or(|(_, old, _)| caption.observed_s > old.observed_s)
                {
                    conflicts.remove(&key);
                }
                votes.insert(key, (span, caption, words.len()));
            }
        }
        let mut by_speaker: BTreeMap<SpeakerId, Vec<(&AsrSpan, &CaptionEvent, usize)>> =
            BTreeMap::new();
        let mut totals = BTreeMap::<SpeakerId, usize>::new();
        for (key, vote) in votes {
            *totals.entry(vote.0.speaker_id).or_default() += 1;
            if !conflicts.contains(&key) {
                by_speaker.entry(vote.0.speaker_id).or_default().push(vote);
            }
        }
        let mut out = Vec::new();
        for (speaker_id, votes) in by_speaker {
            let mut names: BTreeMap<(bool, String), Vec<_>> = BTreeMap::new();
            for vote in &votes {
                names
                    .entry((vote.1.is_self, folded_name(&vote.1.speaker_name)))
                    .or_default()
                    .push(vote);
            }
            for ((is_self, _), agree) in names {
                let purity = agree.len() as f64 / totals[&speaker_id] as f64;
                if purity < 0.8 || !(agree.iter().any(|v| v.2 >= 4) || agree.len() >= 2) {
                    continue;
                }
                out.push(CaptionNaming {
                    speaker_id,
                    name: normalize_name(&agree[0].1.speaker_name),
                    is_self,
                    distinct_spans: agree.len(),
                    purity,
                    start_s: agree
                        .iter()
                        .map(|v| v.0.start_s)
                        .fold(f64::INFINITY, f64::min),
                    end_s: agree.iter().map(|v| v.0.end_s).fold(0.0, f64::max),
                    ranges: {
                        let mut ranges: Vec<[f32; 2]> = agree
                            .iter()
                            .map(|v| [v.0.start_s as f32, v.0.end_s as f32])
                            .collect();
                        ranges.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
                        ranges
                    },
                });
            }
        }
        out
    }
}
fn eligible(is_self: bool, track: Track, setup: Setup) -> bool {
    if is_self {
        track == Track::Mic
    } else {
        track == Track::System || matches!(setup, Setup::HybridRoom | Setup::InPerson)
    }
}
fn content_words(text: &str) -> HashSet<String> {
    folded_name(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| {
            !w.is_empty()
                && ![
                    "a", "an", "the", "and", "or", "is", "are", "to", "of", "in", "on", "it", "i",
                    "you", "we",
                ]
                .contains(w)
        })
        .map(str::to_owned)
        .collect()
}

/// Only an unknown name permits creating a profile or trying a weaker signal.
#[derive(Clone, Copy, Debug)]
pub enum Candidate<T> {
    Unknown,
    One(T),
    Ambiguous,
}

impl<T> Candidate<T> {
    pub fn unique(self) -> Option<T> {
        match self {
            Self::One(value) => Some(value),
            _ => None,
        }
    }

    pub(super) fn from_matches(mut matches: impl Iterator<Item = T>) -> Self {
        match matches.next() {
            None => Self::Unknown,
            Some(_) if matches.next().is_some() => Self::Ambiguous,
            Some(one) => Self::One(one),
        }
    }
}

/// Aliases, exact names and a matching roster address must agree. Never partial names.
/// Ambiguous matches are deliberately unresolved rather than merged, and
/// someone else's caption never matches the local user.
pub fn match_person<'a>(
    naming: &CaptionNaming,
    people: &'a [Person],
    roster: &[RosterMember],
) -> Option<&'a Person> {
    caption_candidate(naming, people, roster).unique()
}

pub fn caption_candidate<'a>(
    naming: &CaptionNaming,
    people: &'a [Person],
    roster: &[RosterMember],
) -> Candidate<&'a Person> {
    if naming.is_self {
        Candidate::from_matches(people.iter().filter(|p| p.is_self))
    } else {
        remote_candidate(&folded_name(&naming.name), people, roster)
    }
}

// Only an empty result permits activity matching to try the e-mail local part.
// Multiple exact matches stay ambiguous, even if a weaker cue is unique.
pub(super) fn remote_candidate<'a>(
    folded: &str,
    people: &'a [Person],
    roster: &[RosterMember],
) -> Candidate<&'a Person> {
    if folded.is_empty() {
        return Candidate::Ambiguous;
    }
    // A name alone cannot tell apart two remote roster entries with
    // different addresses, even if only one of them has a profile.
    let mut emails = roster
        .iter()
        .filter(|r| !r.is_self && folded_name(&r.name) == folded)
        .filter_map(|r| r.email.as_deref())
        .map(str::trim)
        .filter(|e| !e.is_empty());
    let address = emails.next();
    if let Some(first) = address
        && emails.any(|e| !e.eq_ignore_ascii_case(first))
    {
        return Candidate::Ambiguous;
    }
    // Count each person once. An address pointing to a different profile
    // from the exact name is a conflict, not a tie breaker.
    Candidate::from_matches(people.iter().filter(|p| {
        !p.is_self
            && (folded_name(&p.name) == folded
                || p.aliases.iter().any(|a| folded_name(a) == folded)
                || address
                    .is_some_and(|e| p.emails.iter().any(|a| a.trim().eq_ignore_ascii_case(e))))
    }))
}

/// Does not override confirmed assignments or remembered rejections.
pub fn apply_naming(speaker: &mut Speaker, person: &Person, naming: &CaptionNaming) -> bool {
    if speaker.id != naming.speaker_id
        || speaker.assignment == Assignment::Confirmed
        || speaker.rejected_person_ids.contains(&person.id)
    {
        return false;
    }
    speaker.person_id = Some(person.id.clone());
    speaker.assignment = Assignment::Auto;
    speaker.auto_source = Some(broscribe_core::schema::AutoNameSource::Captions);
    speaker.score = None;
    speaker.suggestion = None;
    true
}

pub(crate) fn intersect_clean_ranges(
    speaker: &Speaker,
    agreed: &[[f32; 2]],
    fallback_when_no_clean: bool,
) -> Vec<[f32; 2]> {
    let clean = speaker
        .centroid
        .as_ref()
        .map(|c| c.ranges.as_slice())
        .unwrap_or_default();
    if clean.is_empty() {
        return if fallback_when_no_clean {
            agreed.to_vec()
        } else {
            Vec::new()
        };
    }
    let mut agreed_sorted: Vec<[f32; 2]> = agreed.iter().copied().filter(|&[a, b]| b > a).collect();
    let mut clean_sorted: Vec<[f32; 2]> = clean.iter().copied().filter(|&[c, d]| d > c).collect();
    if agreed_sorted.is_empty() || clean_sorted.is_empty() {
        return Vec::new();
    }
    agreed_sorted.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    clean_sorted.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    let mut out = Vec::new();
    let mut j_start = 0usize;
    for &[a, b] in &agreed_sorted {
        while j_start < clean_sorted.len() && clean_sorted[j_start][1] <= a {
            j_start += 1;
        }
        for &[c, d] in &clean_sorted[j_start..] {
            if c >= b {
                break;
            }
            let (start, end) = (a.max(c), b.min(d));
            if end > start {
                out.push([start, end]);
            }
        }
    }
    out.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    out.dedup();
    out
}

/// The speech a caption sample of `speaker` stands for: the caption-agreeing
/// ASR spans of `naming` cut to the speaker's clean turns (its centroid
/// ranges), time-ordered. A centroid without recorded ranges (older
/// analyses) leaves the agreeing spans as they are.
pub fn agreed_clean_ranges(speaker: &Speaker, naming: &CaptionNaming) -> Vec<[f32; 2]> {
    intersect_clean_ranges(speaker, &naming.ranges, true)
}

#[inline]
fn range_key(range: [f32; 2]) -> Option<[u32; 2]> {
    if range[0].is_nan() || range[1].is_nan() {
        return None;
    }
    let norm = |v: f32| if v == 0.0 { 0u32 } else { v.to_bits() };
    Some([norm(range[0]), norm(range[1])])
}

/// Speaker embeddings of single audio ranges of one meeting (one model),
/// keyed by track and meeting-time range. Computed from the audio outside
/// the library lock, then combined into caption samples under it.
#[derive(Clone, Debug, Default)]
pub struct RangeEmbeddings {
    model: String,
    entries: std::collections::HashMap<String, std::collections::HashMap<[u32; 2], Vec<f32>>>,
}

impl RangeEmbeddings {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            entries: std::collections::HashMap::new(),
        }
    }

    pub fn model(&self) -> &str {
        &self.model
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Records the embedding of `range` on `track` (replacing an earlier one).
    pub fn insert(&mut self, track: &str, range: [f32; 2], vector: Vec<f32>) {
        let Some(key) = range_key(range) else {
            return;
        };
        if let Some(by_range) = self.entries.get_mut(track) {
            by_range.insert(key, vector);
        } else {
            let mut by_range = std::collections::HashMap::new();
            by_range.insert(key, vector);
            self.entries.insert(track.to_owned(), by_range);
        }
    }

    pub fn get(&self, track: &str, range: [f32; 2]) -> Option<&[f32]> {
        let key = range_key(range)?;
        self.entries
            .get(track)
            .and_then(|by_range| by_range.get(&key))
            .map(Vec::as_slice)
    }
}

pub(crate) fn enroll_reader_voiceprint(
    speaker: &Speaker,
    person: &PersonId,
    meeting: &MeetingId,
    speaker_namespace: &str,
    agreed_ranges: Vec<[f32; 2]>,
    kind: VoiceprintKind,
    embeddings: &RangeEmbeddings,
) -> Option<Voiceprint> {
    if speaker.named_person() != Some(person) || speaker.rejected_person_ids.contains(person) {
        return None;
    }
    let (ranges, vectors): (Vec<[f32; 2]>, Vec<&[f32]>) = agreed_ranges
        .into_iter()
        .filter_map(|r| embeddings.get(&speaker.track, r).map(|v| (r, v)))
        .unzip();
    let vector = broscribe_core::identity::mean_normalized(&vectors)?;
    let start = f64::from(ranges.first()?[0]);
    let end = ranges.iter().map(|r| f64::from(r[1])).fold(start, f64::max);
    Some(Voiceprint {
        id: voiceprint_id(
            person,
            embeddings.model(),
            VoiceprintOrigin::Meeting { id: meeting },
            start,
            end,
            kind,
        ),
        model: embeddings.model().to_owned(),
        dim: vector.len(),
        vector_b64: broscribe_core::schema::encode_vector(&vector),
        source: VoiceprintSource {
            kind,
            meeting_id: Some(meeting.clone()),
            sha256: None,
            start,
            end,
            ranges,
            speaker_id: Some(speaker.id),
            speaker_track: Some(speaker.track.clone()),
            speaker_namespace: speaker_namespace.to_owned(),
            line: None,
        },
        device: None,
        strength: Strength::Weak,
        created_at: now(),
    })
}

/// Enroll only an already accepted naming; weak forever until explicit
/// confirmation or the core's second-meeting relative hint-agreement gate.
/// `speaker_namespace` is the meeting's current one (`Meeting::speaker_namespace`).
///
/// The sample is the normalized mean of the `embeddings` of the speaker's
/// [`agreed_clean_ranges`], and records exactly the ranges it averaged, so
/// re-embedding those ranges reconstructs it. `None` when none of them has
/// an embedding (too short to embed, or no audio was available).
pub fn caption_voiceprint(
    speaker: &Speaker,
    person: &PersonId,
    meeting: &MeetingId,
    speaker_namespace: &str,
    naming: &CaptionNaming,
    embeddings: &RangeEmbeddings,
) -> Option<Voiceprint> {
    enroll_reader_voiceprint(
        speaker,
        person,
        meeting,
        speaker_namespace,
        agreed_clean_ranges(speaker, naming),
        VoiceprintKind::Captions,
        embeddings,
    )
}

pub(crate) fn promote_reader_voiceprints(
    prints: &mut [Voiceprint],
    model: &str,
    kind: VoiceprintKind,
    between: &[Vec<f32>],
    user_confirmed: bool,
) -> broscribe_core::Result<usize> {
    let indices: Vec<_> = prints
        .iter()
        .enumerate()
        .filter(|(_, p)| p.model == model && p.source.kind == kind)
        .map(|(i, _)| i)
        .collect();
    let mut promote = indices.clone();
    if !user_confirmed {
        let meetings: HashSet<_> = indices
            .iter()
            .filter_map(|&i| prints[i].source.meeting_id.as_ref())
            .collect();
        if meetings.len() < 2 {
            return Ok(0);
        }
        let vectors = indices
            .iter()
            .map(|&i| prints[i].vector())
            .collect::<broscribe_core::Result<Vec<_>>>()?;
        let agreement = broscribe_core::identity::hint_agreement(&vectors, between);
        if !agreement.enrolled {
            return Ok(0);
        }
        promote = agreement.kept.iter().map(|&i| indices[i]).collect();
        let kept_meetings: HashSet<_> = promote
            .iter()
            .filter_map(|&i| prints[i].source.meeting_id.as_ref())
            .collect();
        if kept_meetings.len() < 2 {
            return Ok(0);
        }
    }
    let mut count = 0;
    for i in promote {
        if prints[i].strength == Strength::Weak {
            prints[i].strength = Strength::Confirmed;
            count += 1;
        }
    }
    Ok(count)
}

/// Promote caption samples for one person/model. `between` contains only
/// other known people's vectors from the same model. Without explicit user
/// confirmation, at least two distinct meetings must survive the relative
/// hint-agreement gate; never promote merely because two spans agree.
pub fn promote_captions(
    prints: &mut [Voiceprint],
    model: &str,
    between: &[Vec<f32>],
    user_confirmed: bool,
) -> broscribe_core::Result<usize> {
    promote_reader_voiceprints(
        prints,
        model,
        VoiceprintKind::Captions,
        between,
        user_confirmed,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cap(id: &str, revision: u64, name: &str, text: &str, at: f64) -> CaptionEvent {
        CaptionEvent {
            caption_id: id.into(),
            revision,
            speaker_name: name.into(),
            is_self: name == "You",
            text: text.into(),
            observed_s: at,
            start_s: at - 1.0,
            end_s: at,
        }
    }
    fn span(id: &str, speaker: u32, track: Track, text: &str, at: f64) -> AsrSpan {
        AsrSpan {
            id: id.into(),
            speaker_id: SpeakerId::new(speaker).unwrap(),
            track,
            text: text.into(),
            start_s: at - 1.0,
            end_s: at,
        }
    }
    #[test]
    fn third_tied_span_with_another_speaker_blocks_caption_vote() {
        let mut aligner = CaptionAligner::default();
        let words = "purple rockets deliver fresh parcels";
        aligner.ingest(cap("caption", 1, "Niko", words, 3.0));
        let spans = [
            span("a", 1, Track::System, words, 3.0),
            span("b", 1, Track::System, words, 3.0),
            span("c", 2, Track::System, words, 3.0),
        ];
        assert_eq!(aligner.names(&spans[..2], Setup::Headphones).len(), 1);
        assert!(aligner.names(&spans, Setup::Headphones).is_empty());
    }

    #[test]
    fn one_good_alignment_and_hybrid_routing_include_local_and_remote() {
        let mut a = CaptionAligner::default();
        let words = "purple rockets deliver fresh parcels";
        a.ingest(cap("remote", 1, "Niko", words, 3.0));
        a.ingest(cap(
            "local",
            1,
            "Daria",
            "silver bicycles carry green boxes",
            7.0,
        ));
        a.ingest(cap(
            "self",
            1,
            "You",
            "orange trains travel beyond hills",
            11.0,
        ));
        let spans = [
            span("r", 1, Track::System, words, 3.0),
            span("l", 2, Track::Mic, "silver bicycles carry green boxes", 7.0),
            span(
                "me",
                3,
                Track::Mic,
                "orange trains travel beyond hills",
                11.0,
            ),
            span(
                "echo",
                4,
                Track::System,
                "orange trains travel beyond hills",
                11.0,
            ),
        ];
        assert_eq!(a.names(&spans, Setup::HybridRoom).len(), 3);
        let names = a.names(&spans, Setup::Headphones);
        assert_eq!(names.len(), 2);
        assert!(
            names
                .iter()
                .all(|n| n.speaker_id != SpeakerId::new(4).unwrap())
        );
    }
    #[test]
    fn revisions_ids_and_display_names_cannot_multiply_span_evidence() {
        let mut a = CaptionAligner::default();
        let spans = [span("turn", 1, Track::System, "purple rockets", 3.0)];
        a.ingest(cap("x", 1, "Daria", "purple rockets", 3.0));
        a.ingest(cap("y", 1, "Daria (Guest)", "purple rockets", 4.0));
        assert!(a.names(&spans, Setup::Headphones).is_empty());
        a.ingest(cap("y", 2, "Niko", "purple rockets", 5.0));
        let more = [
            spans[0].clone(),
            span("turn2", 1, Track::System, "fresh parcels", 7.0),
        ];
        a.ingest(cap("z", 1, "Niko", "fresh parcels", 7.0));
        let names = a.names(&more, Setup::Headphones);
        assert_eq!(names[0].name, "Niko");
        assert_eq!(names[0].distinct_spans, 2);
        assert_eq!(names[0].purity, 1.0);
    }
    #[test]
    fn contradictory_revision_withdraws_old_alignment_and_purity_is_required() {
        let mut a = CaptionAligner::default();
        let spans = [
            span(
                "a",
                1,
                Track::System,
                "purple rockets deliver fresh parcels",
                3.0,
            ),
            span(
                "b",
                1,
                Track::System,
                "silver bicycles carry green boxes",
                7.0,
            ),
        ];
        a.ingest(cap("x", 1, "Daria", &spans[0].text, 3.0));
        a.ingest(cap("y", 1, "Niko", &spans[1].text, 7.0));
        assert!(a.names(&spans, Setup::Headphones).is_empty());
        a.ingest(cap("x", 2, "Niko", &spans[0].text, 4.0));
        assert_eq!(a.names(&spans, Setup::Headphones)[0].name, "Niko");
        a.ingest(cap("x", 3, "Niko", "unrelated revised words", 5.0));
        assert_eq!(a.names(&spans, Setup::Headphones)[0].distinct_spans, 1);
    }
    #[test]
    fn rejections_confirmation_and_weak_voiceprints() {
        let mut a = CaptionAligner::default();
        a.ingest(cap(
            "x",
            1,
            "Daria",
            "purple rockets deliver fresh parcels",
            3.0,
        ));
        let n = a
            .names(
                &[span(
                    "a",
                    1,
                    Track::System,
                    "purple rockets deliver fresh parcels",
                    3.0,
                )],
                Setup::Headphones,
            )
            .remove(0);
        let p = Person::new(PersonId::parse("p-abcdef").unwrap(), "Daria");
        let mut s = Speaker::new(n.speaker_id, "system");
        s.rejected_person_ids.push(p.id.clone());
        assert!(!apply_naming(&mut s, &p, &n));
        s.rejected_person_ids.clear();
        s.assignment = Assignment::Confirmed;
        assert!(!apply_naming(&mut s, &p, &n));
        s.assignment = Assignment::Auto;
        s.auto_source = Some(broscribe_core::schema::AutoNameSource::Voice);
        s.person_id = Some(PersonId::parse("p-fedcba").unwrap());
        s.score = Some(0.92);
        s.centroid = Some(broscribe_core::schema::Centroid::new(
            "synthetic",
            &[1.0, 0.0],
            1,
        ));
        assert!(apply_naming(&mut s, &p, &n));
        assert_eq!(s.person_id.as_ref(), Some(&p.id));
        assert_eq!(s.score, None);
        let mut embeddings = RangeEmbeddings::new("synthetic");
        embeddings.insert("system", n.ranges[0], vec![1.0, 0.0]);
        let meeting = MeetingId::parse("m-abcdef").unwrap();
        let vp = caption_voiceprint(&s, &p.id, &meeting, "", &n, &embeddings).unwrap();
        assert_eq!(vp.source.speaker_track.as_deref(), Some("system"));
        assert!(
            caption_voiceprint(&s, &p.id, &meeting, "", &n, &RangeEmbeddings::default()).is_none(),
            "no embedded audio, no sample"
        );
        assert_eq!(vp.strength, Strength::Weak);
        assert_eq!(vp.source.kind, VoiceprintKind::Captions);
    }
    #[test]
    fn caption_voiceprint_keeps_only_agreeing_spans_of_interleaved_turns() {
        let mut a = CaptionAligner::default();
        let alex = [
            "purple rockets deliver parcels",
            "silver bicycles carry boxes",
        ];
        let bob = "orange trains travel beyond hills";
        a.ingest(cap("x", 1, "Alex Example", alex[0], 3.0));
        a.ingest(cap("y", 1, "Bob Example", bob, 6.0));
        a.ingest(cap("z", 1, "Alex Example", alex[1], 9.0));
        let spans = [
            span("a1", 1, Track::System, alex[0], 3.0),
            span("b", 2, Track::System, bob, 6.0),
            span("a2", 1, Track::System, alex[1], 9.0),
        ];
        let n = a
            .names(&spans, Setup::Headphones)
            .into_iter()
            .find(|n| n.name == "Alex Example")
            .unwrap();
        assert_eq!(n.ranges, vec![[2.0, 3.0], [8.0, 9.0]]);
        let p = Person::new(PersonId::parse("p-abcdef").unwrap(), "Alex Example");
        let mut s = Speaker::new(n.speaker_id, "system");
        // Clean turns cover only part of the agreeing speech, plus speech the
        // captions never agreed with.
        let mut centroid = broscribe_core::schema::Centroid::new("synthetic", &[0.6, 0.8], 3);
        centroid.ranges = vec![[1.0, 3.0], [5.0, 7.0], [8.5, 9.5]];
        s.centroid = Some(centroid);
        assert!(apply_naming(&mut s, &p, &n));
        assert_eq!(agreed_clean_ranges(&s, &n), vec![[2.0, 3.0], [8.5, 9.0]]);
        let mut embeddings = RangeEmbeddings::new("synthetic");
        embeddings.insert("system", [2.0, 3.0], vec![1.0, 0.0]);
        embeddings.insert("system", [5.0, 7.0], vec![-1.0, 0.0]);
        embeddings.insert("system", [8.5, 9.0], vec![0.0, 1.0]);
        embeddings.insert("mic", [8.5, 9.0], vec![-1.0, 0.0]);
        let vp = caption_voiceprint(
            &s,
            &p.id,
            &MeetingId::parse("m-abcdef").unwrap(),
            "current-analysis",
            &n,
            &embeddings,
        )
        .unwrap();
        // The sample is the agreed clean speech, not the cluster centroid,
        // and records exactly those ranges, so re-embedding them rebuilds it.
        assert_eq!(vp.source.ranges, vec![[2.0, 3.0], [8.5, 9.0]]);
        assert_eq!((vp.source.start, vp.source.end), (2.0, 9.0));
        let rebuilt = broscribe_core::identity::mean_normalized(
            &vp.source
                .ranges
                .iter()
                .map(|&r| embeddings.get("system", r).unwrap())
                .collect::<Vec<_>>(),
        )
        .unwrap();
        assert_eq!(vp.vector().unwrap(), rebuilt);
        let h = std::f32::consts::FRAC_1_SQRT_2;
        assert!(
            vp.vector()
                .unwrap()
                .iter()
                .zip([h, h])
                .all(|(a, b)| (a - b).abs() < 1e-6)
        );
        assert_eq!(vp.source.speaker_id, Some(n.speaker_id));
        assert_eq!(vp.source.speaker_namespace, "current-analysis");
    }

    fn naming(name: &str, is_self: bool) -> CaptionNaming {
        CaptionNaming {
            speaker_id: SpeakerId::new(1).unwrap(),
            name: name.into(),
            is_self,
            distinct_spans: 1,
            purity: 1.0,
            start_s: 0.0,
            end_s: 1.0,
            ranges: vec![[0.0, 1.0]],
        }
    }

    #[test]
    fn exact_alias_and_roster_email_never_partial_names() {
        let people = [Person {
            aliases: vec!["Daria".into()],
            emails: vec!["invented@example.invalid".into()],
            ..Person::new(PersonId::parse("p-abcdef").unwrap(), "Daria Solis")
        }];
        let alias = naming("Dária", false);
        assert_eq!(match_person(&alias, &people, &[]).unwrap().id, people[0].id);
        let other = naming("New Label", false);
        assert!(match_person(&other, &people, &[]).is_none());
        assert!(
            match_person(
                &other,
                &people,
                &[RosterMember {
                    name: "New Label".into(),
                    email: Some("invented@example.invalid".into()),
                    is_self: false
                }]
            )
            .is_some()
        );
    }
    #[test]
    fn a_label_with_two_remote_roster_addresses_is_not_a_unique_profile() {
        let label = naming("Alex Example", false);
        let row = |email: &str| RosterMember {
            name: "Example, Álex (Guest)".into(),
            email: Some(email.into()),
            is_self: false,
        };
        let alex = Person {
            emails: vec!["a@example.invalid".into()],
            ..Person::new(PersonId::parse("p-aaaaaa").unwrap(), &label.name)
        };
        let mut people = vec![alex];
        let repeated = [row("a@example.invalid"), row(" A@example.invalid ")];
        assert!(match_person(&label, &people, &repeated).is_some());
        let rival = row("b@example.invalid");
        assert!(match_person(&label, &people, &[repeated[0].clone(), rival.clone()]).is_none());
        people.push(Person {
            emails: vec![rival.email.clone().unwrap()],
            ..Person::new(PersonId::parse("p-bbbbbb").unwrap(), "Other Name")
        });
        assert!(match_person(&label, &people, &[rival]).is_none());
    }

    #[test]
    fn someone_elses_caption_never_matches_the_local_user() {
        let person = |id: &str, name: &str, is_self| Person {
            is_self,
            aliases: vec!["Alex Example".into()],
            emails: vec![format!("{id}@example.invalid")],
            ..Person::new(PersonId::parse(id).unwrap(), name)
        };
        let me = person("p-aaaaaa", "Morgan Example", true);
        let remote = person("p-bbbbbb", "Daria Solis", false);
        let row = |of: &Person, is_self| RosterMember {
            name: "New Label".into(),
            email: of.emails.first().cloned(),
            is_self,
        };
        let only_me = [me.clone()];
        assert!(match_person(&naming("Alex Example", false), &only_me, &[]).is_none());
        let label = naming("New Label", false);
        assert!(match_person(&label, &only_me, &[row(&me, false)]).is_none());
        let both = [me.clone(), remote.clone()];
        assert!(match_person(&label, &both, &[row(&remote, true)]).is_none());
        // The remote person who shares the name is still found, and so is
        // the user by their own caption.
        let found = |naming: &CaptionNaming| match_person(naming, &both, &[]).map(|p| &p.id);
        assert_eq!(found(&naming("Alex Example", false)), Some(&remote.id));
        assert_eq!(found(&naming("You", true)), Some(&me.id));
    }
    #[test]
    fn simultaneous_conflicting_caption_ids_do_not_arbitrarily_name() {
        let mut a = CaptionAligner::default();
        let words = "purple rockets deliver fresh parcels";
        a.ingest(cap("a", 1, "Daria", words, 3.0));
        a.ingest(cap("b", 8, "Niko", words, 3.0));
        let spans = [span("turn", 1, Track::System, words, 3.0)];
        assert!(a.names(&spans, Setup::Headphones).is_empty());
    }
    #[test]
    fn same_time_same_name_tie_keeps_the_fuller_caption_in_every_order() {
        let full = "purple rockets deliver fresh parcels";
        let spans = [span("turn", 1, Track::System, full, 3.0)];
        // Ids in both orders, ingested in both orders: the two-word view
        // alone would fail the word gate, the full one passes it.
        for (short_id, full_id) in [("a", "b"), ("b", "a")] {
            for short_first in [true, false] {
                let mut a = CaptionAligner::default();
                let short = cap(short_id, 1, "Daria", "purple rockets", 3.0);
                let long = cap(full_id, 1, "Daria", full, 3.0);
                let (first, second) = if short_first {
                    (short, long)
                } else {
                    (long, short)
                };
                a.ingest(first);
                a.ingest(second);
                let names = a.names(&spans, Setup::Headphones);
                assert_eq!(names.len(), 1, "{short_id}/{full_id} {short_first}");
                assert_eq!(names[0].name, "Daria");
            }
        }
    }
    #[test]
    fn same_time_conflict_survives_every_visiting_order() {
        let words = "purple rockets deliver fresh parcels";
        let spans = [span("turn", 1, Track::System, words, 3.0)];
        let captions = [
            ("a", "Daria", "purple rockets deliver"),
            ("b", "Niko", words),
            ("c", "Daria", words),
        ];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut a = CaptionAligner::default();
            for i in order {
                let (id, name, text) = captions[i];
                a.ingest(cap(id, 1, name, text, 3.0));
            }
            assert!(a.names(&spans, Setup::Headphones).is_empty(), "{order:?}");
            // A newer observation settles it.
            a.ingest(cap("d", 1, "Niko", words, 4.0));
            let names = a.names(&spans, Setup::Headphones);
            assert_eq!(names.len(), 1, "{order:?}");
            assert_eq!(names[0].name, "Niko");
        }
    }
    #[test]
    fn caption_promotion_requires_second_meeting_and_relative_agreement() {
        let person = PersonId::parse("p-abcdef").unwrap();
        let first = MeetingId::parse("m-abcdef").unwrap();
        let second = MeetingId::parse("m-fedcba").unwrap();
        let mut speaker = Speaker::new(SpeakerId::new(1).unwrap(), "system");
        speaker.person_id = Some(person.clone());
        speaker.assignment = Assignment::Auto;
        speaker.centroid = Some(broscribe_core::schema::Centroid::new(
            "synthetic",
            &[1.0, 0.0],
            1,
        ));
        let naming = CaptionNaming {
            speaker_id: speaker.id,
            name: "Daria".into(),
            is_self: false,
            distinct_spans: 1,
            purity: 1.0,
            start_s: 0.0,
            end_s: 2.0,
            ranges: vec![[0.0, 2.0]],
        };
        let mut embeddings = RangeEmbeddings::new("synthetic");
        embeddings.insert("system", [0.0, 2.0], vec![1.0, 0.0]);
        let print =
            caption_voiceprint(&speaker, &person, &first, "", &naming, &embeddings).unwrap();
        let mut prints = vec![print.clone(), print];
        assert_eq!(
            promote_captions(&mut prints, "synthetic", &[vec![0.0, 1.0]], false).unwrap(),
            0
        );
        prints[1].source.meeting_id = Some(second);
        assert_eq!(
            promote_captions(&mut prints, "synthetic", &[], false).unwrap(),
            0
        );
        assert_eq!(
            promote_captions(&mut prints, "synthetic", &[vec![0.0, 1.0]], false).unwrap(),
            2
        );
        prints[0].strength = Strength::Weak;
        assert_eq!(
            promote_captions(&mut prints, "synthetic", &[], true).unwrap(),
            1
        );
    }
}
