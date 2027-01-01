//! Single-track analysis of 16 kHz mono audio: VAD → ASR per speech segment
//! → words → diarization → word-to-speaker assignment → speakers with talk
//! time → clean turns → embeddings → centroids (design §6.3, plan §13.11).

use std::collections::BTreeMap;

use broscribe_core::identity::mean_normalized;
use broscribe_core::schema::{Centroid, LanguageSpan, Meeting, Segment, Speaker, Word};
use broscribe_core::{Error, Result, SpeakerId};
use broscribe_models::{
    Asr, AsrToken, DiarSegment, ModelSet, OfflineSpeech, SpeakerEmbedder, SpeechModels, Vad,
};
use serde::{Deserialize, Serialize};

use crate::audio::{Samples, TARGET_RATE, part_s};
use crate::ranges::{self, Range};
use crate::{ProgressSink, Recognition};

/// The single track of an imported file.
pub const TRACK_ID: &str = "t0";
/// Shortest clean turn embedded for a centroid or voiceprint.
pub use broscribe_core::ops::MIN_CLEAN_S;
/// Most clean source turns selected per speaker; model limits can subdivide them.
pub const MAX_CLEAN_TURNS: usize = 20;
/// A word with no overlapping turn goes to the nearest turn within this gap.
pub const NEAREST_TURN_S: f64 = 2.0;
/// Length given to the last word when its token has no duration.
pub const DEFAULT_WORD_S: f64 = 0.08;
/// ASR input limit; longer VAD regions are cut into equal pieces.
const MAX_ASR_S: f64 = 30.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnalyzeOptions {
    /// `false` skips VAD and ASR: speakers come from diarization only and
    /// `segments` stays empty (calibration).
    pub run_asr: bool,
}

impl Default for AnalyzeOptions {
    fn default() -> Self {
        Self { run_asr: true }
    }
}

/// A diarized turn with its meeting speaker ID.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Turn {
    pub start: f64,
    pub end: f64,
    pub speaker: SpeakerId,
}

/// Result of [`analyze`]. Speakers are unassigned (`assignment = none`).
#[derive(Clone, Debug, PartialEq)]
pub struct Analysis {
    pub segments: Vec<Segment>,
    /// Optional per-occurrence timing evidence. Lives only for this analysis.
    pub(crate) inferred_times: InferredTimes,
    pub speakers: Vec<Speaker>,
    /// Diarized turns, sorted by start.
    pub diar_segments: Vec<Turn>,
    pub duration_s: f64,
    /// The non-room mic bypassed voice verification. In-memory evidence only.
    pub(crate) paired_mic_without_me_verification: bool,
    /// `processing.echo_report` of a mic + system pair.
    pub echo_report: Option<serde_json::Value>,
}

/// One ASR region: its range, its words and the recognised text.
pub type AsrRegion = (Range, Vec<Word>, String);

/// Segment ID → which words have inferred boundaries. Segments with no
/// inferred words have no entry. The normal pipeline does not collect it.
pub(crate) type InferredTimes = BTreeMap<u32, Vec<bool>>;

#[derive(Default, Debug)]
pub(crate) struct Transcription {
    pub regions: Vec<AsrRegion>,
    inferred: Option<Vec<bool>>,
}

impl Transcription {
    pub fn finish(self, samples: &[f32], turns: Vec<Turn>, speakers: Vec<Speaker>) -> Analysis {
        let segments = segments_from(self.regions, &turns);
        let mut inferred_times = InferredTimes::new();
        if let Some(flags) = self.inferred {
            // Attribution splits runs without dropping or reordering words.
            let mut at = 0;
            for segment in &segments {
                let end = at + segment.words.len();
                let run = &flags[at..end];
                if run.contains(&true) {
                    inferred_times.insert(segment.id, run.to_vec());
                }
                at = end;
            }
            debug_assert_eq!(at, flags.len());
        }
        Analysis {
            segments,
            inferred_times,
            speakers,
            diar_segments: turns,
            duration_s: samples.len() as f64 / f64::from(TARGET_RATE),
            paired_mic_without_me_verification: false,
            echo_report: None,
        }
    }
}

/// Analyzes one track. Inference only: call it outside the library lock.
pub fn analyze(samples: &[f32], models: &mut ModelSet, opts: AnalyzeOptions) -> Result<Analysis> {
    analyze_with_languages(samples, models, opts, &[], None)
}

fn run_asr_and_diarization(
    samples: &[f32],
    vad: &mut dyn Vad,
    asr: &dyn Asr,
    diarizer: &mut (dyn broscribe_models::Diarizer + Send),
    languages: &[LanguageSpan],
    progress: Option<&dyn ProgressSink>,
) -> (Result<Transcription>, Result<Vec<DiarSegment>>) {
    std::thread::scope(|s| {
        let diar_handle = s.spawn(move || diarizer.diarize(samples));
        let asr_res = transcribe_regions(samples, vad, asr, languages, progress);
        let diar_res = match diar_handle.join() {
            Ok(res) => res,
            Err(payload) => std::panic::resume_unwind(payload),
        };
        (asr_res, diar_res)
    })
}

/// [`analyze`] with the meeting's language spans: speech is split at span
/// boundaries and each piece is decoded in its span's language
/// ([`transcribe_regions`]). VAD+ASR and diarization operate on independent
/// models over the same read-only PCM buffer, so they run concurrently.
pub fn analyze_with_languages(
    samples: &[f32],
    models: &mut ModelSet,
    opts: AnalyzeOptions,
    languages: &[LanguageSpan],
    progress: Option<&dyn ProgressSink>,
) -> Result<Analysis> {
    let (asr_regions, diar) = if opts.run_asr {
        run_asr_and_diarization(
            samples,
            models.vad.as_mut(),
            models.asr.as_ref(),
            models.diarizer.as_mut(),
            languages,
            progress,
        )
    } else {
        (
            Ok(Transcription::default()),
            models.diarizer.diarize(samples),
        )
    };
    assemble(
        samples,
        asr_regions?,
        label_turns(&diar?),
        Some(models.embedder.as_ref()),
    )
}

/// Timed text for other audio. No speaker models are needed.
pub fn analyze_speech(
    samples: &[f32],
    models: &mut SpeechModels,
    languages: &[LanguageSpan],
    progress: Option<&dyn ProgressSink>,
) -> Result<Analysis> {
    let regions = transcribe_regions(
        samples,
        models.vad.as_mut(),
        models.asr.as_ref(),
        languages,
        progress,
    )?;
    assemble(samples, regions, Vec::new(), None)
}

/// A temporary meeting transcript keeps the turns for a possible later
/// save. No voice centroids are computed until the user chooses to save, so
/// this takes no speaker embedder.
pub fn analyze_ephemeral_models(
    samples: &[f32],
    models: &mut broscribe_models::EphemeralModels,
    languages: &[LanguageSpan],
) -> Result<Analysis> {
    let (regions, diar) = run_asr_and_diarization(
        samples,
        models.vad.as_mut(),
        models.asr.as_ref(),
        models.diarizer.as_mut(),
        languages,
        None,
    );
    assemble(samples, regions?, label_turns(&diar?), None)
}

pub(crate) fn assemble(
    samples: &[f32],
    transcription: Transcription,
    diar_segments: Vec<Turn>,
    embedder: Option<&dyn SpeakerEmbedder>,
) -> Result<Analysis> {
    let speakers = match embedder {
        Some(embedder) => build_speakers(samples, &diar_segments, embedder)?,
        None => clusters(&diar_segments),
    };
    Ok(transcription.finish(samples, diar_segments, speakers))
}

/// VAD, then ASR per speech region (cut at [`MAX_ASR_S`] and at language-span
/// boundaries; each piece decoded with its span's language, none outside
/// the spans).
pub(crate) fn transcribe_regions(
    samples: &[f32],
    vad: &mut dyn Vad,
    asr: &dyn Asr,
    languages: &[LanguageSpan],
    progress: Option<&dyn ProgressSink>,
) -> Result<Transcription> {
    transcribe_segments(
        samples,
        vad.offline_segments(samples)?,
        asr,
        languages,
        progress,
    )
}

/// Decode the supplied ranges without expanding them. Single-voice tracks
/// also use the resulting boundaries to measure speech and select voice samples.
pub(crate) fn transcribe_segments(
    samples: &[f32],
    speech: OfflineSpeech,
    asr: &dyn Asr,
    languages: &[LanguageSpan],
    progress: Option<&dyn ProgressSink>,
) -> Result<Transcription> {
    let mut pieces = Vec::new();
    let mut inputs = Vec::new();
    for seg in speech.regions {
        for (range, lang) in split_at_languages((seg.start_s, seg.end_s), languages) {
            for (start, end) in split_even(range, MAX_ASR_S) {
                let part = part_s(samples.len(), start, end);
                if part.is_empty() {
                    continue;
                }
                // Language cuts can isolate a margin or the gap between
                // merged detections. Check the exact samples sent to ASR.
                if let Some(spans) = &speech.detected_samples {
                    let i = spans.partition_point(|&(_, b)| b <= part.start);
                    if spans.get(i).is_none_or(|&(a, _)| a >= part.end) {
                        continue;
                    }
                }
                pieces.push((start, end));
                inputs.push((&samples[part], lang));
            }
        }
    }
    let tell = |step| {
        if let Some(progress) = progress {
            progress.recognition(step);
        }
    };
    tell(Recognition::Speech(
        inputs.iter().map(|(samples, _)| samples.len()).sum(),
    ));
    if inputs.is_empty() {
        return Ok(Transcription::default());
    }
    let outputs = asr.transcribe_batch(&inputs, &mut |samples| tell(Recognition::Done(samples)))?;
    if outputs.len() != pieces.len() {
        return Err(Error::Inference(format!(
            "ASR batch returned {} result(s) for {} input piece(s)",
            outputs.len(),
            pieces.len()
        )));
    }
    let mut inferred = asr.retain_word_timing_provenance().then(Vec::new);
    let regions = pieces
        .into_iter()
        .zip(outputs)
        .map(|((start, end), out)| {
            let words = assemble_words(&out.tokens, start, inferred.as_mut());
            ((start, end), words, out.text)
        })
        .collect();
    Ok(Transcription { regions, inferred })
}

/// Cuts `range` at language-span boundaries; pieces outside every span
/// have no language. Spans are taken in start order; overlaps go to the
/// earlier span.
pub(crate) fn split_at_languages(
    range: Range,
    languages: &[LanguageSpan],
) -> Vec<(Range, Option<&str>)> {
    let mut spans: Vec<&LanguageSpan> = languages
        .iter()
        .filter(|s| s.to_s > s.from_s && !s.lang.trim().is_empty())
        .collect();
    spans.sort_by(|a, b| a.from_s.total_cmp(&b.from_s));
    let (mut at, end) = range;
    let mut out = Vec::new();
    for s in spans {
        if at >= end {
            break;
        }
        if s.to_s <= at || s.from_s >= end {
            continue;
        }
        if s.from_s > at {
            out.push(((at, s.from_s), None));
            at = s.from_s;
        }
        let stop = s.to_s.min(end);
        out.push(((at, stop), Some(s.lang.trim())));
        at = stop;
    }
    if at < end {
        out.push(((at, end), None));
    }
    out
}

/// Transcript segments from ASR regions and diarization on one track.
pub fn segments_from(asr_regions: Vec<AsrRegion>, turns: &[Turn]) -> Vec<Segment> {
    segments_with_overlap(asr_regions, turns, &[], &[])
}

/// Reuse saved overlap and unassigned speech when re-running ASR without the
/// diarizer. Reconstructed turns alone can lose one side of a tie.
pub(crate) fn segments_with_overlap(
    asr_regions: Vec<AsrRegion>,
    turns: &[Turn],
    saved_overlap: &[Range],
    saved_unassigned: &[Range],
) -> Vec<Segment> {
    let overlap = ranges::union(
        overlapping_turns(turns)
            .into_iter()
            .chain(saved_overlap.iter().copied()),
    );
    let unassigned = ranges::union(saved_unassigned.iter().copied());
    let turns = TurnIndex::new(turns);
    let attribute = |start, end| {
        if overlap_in(&overlap, start, end).next().is_some() {
            Attribution::Overlap
        } else if unassigned
            .get(unassigned.partition_point(|&(_, b)| b <= start))
            .is_some_and(|&(a, b)| a <= start && end <= b)
        {
            // Containment prevents a short tie spreading to an entire
            // untimed ASR region or growing with every reprocessing pass.
            Attribution::Speaker(None)
        } else {
            Attribution::Speaker(turns.speaker(start, end))
        }
    };
    let mut segments = Vec::new();
    for ((start, end), words, text) in asr_regions {
        if words.is_empty() {
            let text = text.trim();
            if text.is_empty() {
                continue;
            }
            // Text without token times: one segment over the region.
            push_segment(
                &mut segments,
                attribute(start, end),
                start,
                end,
                text.to_owned(),
                Vec::new(),
                &overlap,
            );
            continue;
        }
        for (attribution, run) in split_by_attribution(words, attribute) {
            let start = run.first().map_or(start, |w| w.start);
            let end = run.iter().map(|w| w.end).fold(start, f64::max);
            let text = run
                .iter()
                .map(|w| w.text.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            push_segment(&mut segments, attribution, start, end, text, run, &overlap);
        }
    }
    segments
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Attribution {
    Speaker(Option<SpeakerId>),
    Overlap,
}

/// Intervals with at least two distinct speakers. Union each speaker's turns
/// before counting them so repeated turns of one speaker only count once.
fn overlapping_turns(turns: &[Turn]) -> Vec<Range> {
    let mut by_speaker = BTreeMap::<SpeakerId, Vec<Range>>::new();
    for t in turns {
        by_speaker
            .entry(t.speaker)
            .or_default()
            .push((t.start, t.end));
    }
    let mut events: Vec<_> = by_speaker
        .into_values()
        .flat_map(|spans| {
            ranges::union(spans)
                .into_iter()
                .flat_map(|(a, b)| [(a, 1), (b, -1)])
        })
        .collect();
    events.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let mut active = 0;
    let mut previous = 0.0;
    let mut overlap = Vec::new();
    for (time, delta) in events {
        if active >= 2 && time > previous {
            overlap.push((previous, time));
        }
        previous = time;
        active += delta;
    }
    overlap
}

fn overlap_in(overlap: &[Range], start: f64, end: f64) -> impl Iterator<Item = [f64; 2]> + '_ {
    let from = overlap.partition_point(|&(_, b)| b <= start);
    overlap[from..]
        .iter()
        .take_while(move |&&(a, _)| a < end)
        .filter_map(move |&(a, b)| {
            let (a, b) = (a.max(start), b.min(end));
            (b > a && end > start).then_some([a, b])
        })
}

fn push_segment(
    segments: &mut Vec<Segment>,
    attribution: Attribution,
    start: f64,
    end: f64,
    text: String,
    words: Vec<Word>,
    overlap: &[Range],
) {
    let id = u32::try_from(segments.len()).unwrap_or(u32::MAX);
    let (speaker, speech_overlap) = match attribution {
        Attribution::Speaker(speaker) => (speaker, Vec::new()),
        Attribution::Overlap => (None, overlap_in(overlap, start, end).collect()),
    };
    segments.push(Segment {
        original_text: None,
        speech_overlap,
        id,
        track: TRACK_ID.to_owned(),
        speaker,
        start,
        end,
        text,
        words,
    });
}

/// Cuts a range longer than `max` into equal pieces of at most `max`.
fn split_even((start, end): Range, max: f64) -> Vec<Range> {
    let len = end - start;
    if len <= max || max <= 0.0 {
        return vec![(start, end)];
    }
    let n = (len / max).ceil();
    let step = len / n;
    (0..n as usize)
        .map(|i| {
            let a = start + step * i as f64;
            let b = if i + 1 == n as usize { end } else { a + step };
            (a, b)
        })
        .collect()
}

/// Assembles BPE tokens into words. A token starting with `▁` or a space
/// starts a new word. A word ends where its last token ends: start +
/// duration, else the next token's start, else +[`DEFAULT_WORD_S`]. Times
/// are shifted by `offset_s` (the segment start).
pub fn tokens_to_words(tokens: &[AsrToken], offset_s: f64) -> Vec<Word> {
    assemble_words(tokens, offset_s, None)
}

/// Only the first piece sets the start. A later piece can supply the
/// final end, but cannot turn an inferred start into a measured one.
fn assemble_words(
    tokens: &[AsrToken],
    offset_s: f64,
    mut inferred: Option<&mut Vec<bool>>,
) -> Vec<Word> {
    let mut estimated_start = false;
    let mut estimated_end = false;
    let mut words: Vec<Word> = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        let start = f64::from(t.start_s);
        let end = match t.duration_s {
            Some(d) if d > 0.0 => start + f64::from(d),
            _ => tokens
                .get(i + 1)
                .map(|n| f64::from(n.start_s))
                .filter(|&e| e > start)
                .unwrap_or(start + DEFAULT_WORD_S),
        };
        let starts_word = t.text.starts_with(['\u{2581}', ' ']);
        let piece = t.text.trim_start_matches(['\u{2581}', ' ']);
        let inferred_end = t.inferred_end || !t.duration_s.is_some_and(|d| d > 0.0);
        match words.last_mut() {
            Some(last) if !starts_word || last.text.is_empty() => {
                last.text.push_str(piece);
                if end >= last.end {
                    estimated_end = inferred_end;
                }
                last.end = last.end.max(end);
            }
            last => {
                if let Some(flags) = &mut inferred
                    && last.is_some_and(|w| !w.text.trim().is_empty())
                {
                    flags.push(estimated_start || estimated_end);
                }
                estimated_start = t.inferred_start;
                estimated_end = inferred_end;
                words.push(Word {
                    text: piece.to_owned(),
                    start,
                    end,
                });
            }
        }
    }
    if let Some(flags) = inferred
        && words.last().is_some_and(|w| !w.text.trim().is_empty())
    {
        flags.push(estimated_start || estimated_end);
    }
    words.retain(|w| !w.text.trim().is_empty());
    for w in &mut words {
        w.start += offset_s;
        w.end += offset_s;
    }
    words
}

/// Relabels diarizer clusters as `S1, S2, …` in order of first appearance,
/// dropping empty turns; sorted by start.
pub fn label_turns(diar: &[DiarSegment]) -> Vec<Turn> {
    let mut sorted: Vec<&DiarSegment> = diar.iter().filter(|d| d.end_s > d.start_s).collect();
    sorted.sort_by(|a, b| {
        a.start_s
            .total_cmp(&b.start_s)
            .then(a.end_s.total_cmp(&b.end_s))
    });
    let mut labels: Vec<u32> = Vec::new();
    sorted
        .into_iter()
        .map(|d| {
            let n = match labels.iter().position(|&l| l == d.speaker) {
                Some(i) => i + 1,
                None => {
                    labels.push(d.speaker);
                    labels.len()
                }
            };
            Turn {
                start: d.start_s,
                end: d.end_s,
                speaker: SpeakerId::new(u32::try_from(n).unwrap_or(u32::MAX))
                    .expect("labels start at 1"),
            }
        })
        .collect()
}

/// Speaker turns indexed by start with a max-tree of their ends, so the
/// speaker of each word is found among the turns near it instead of by a
/// scan of every turn per word. Turns may come in any order.
struct TurnIndex<'t> {
    turns: &'t [Turn],
    /// Positions of the turns with finite times and `start <= end`, by
    /// start (equal starts keep input order).
    sorted: Vec<usize>,
    /// Implicit binary tree over `sorted`: leaf `leaves + k` holds the end
    /// of `sorted[k]`, every other node the latest end below it.
    max_end: Vec<f64>,
    leaves: usize,
    /// The other turns, compared for every word.
    odd: Vec<usize>,
}

/// How far beyond [`NEAREST_TURN_S`] the nearest-turn query reaches, so
/// rounding never leaves out a turn the exact gap test accepts.
const NEAREST_MARGIN_S: f64 = 1.0;

/// Positive scores are shared seconds, nonpositive scores are negated gaps.
/// Keep a tie between different voices unresolved until a better turn wins.
#[derive(Default)]
struct BestTurn(Option<(f64, Option<SpeakerId>)>);

impl BestTurn {
    fn consider(&mut self, score: f64, speaker: SpeakerId) {
        match self.0 {
            Some((best, _)) if best > score => {}
            Some((best, owner)) if best == score => {
                if owner != Some(speaker) {
                    self.0 = Some((best, None));
                }
            }
            _ => self.0 = Some((score, Some(speaker))),
        }
    }
}

impl<'t> TurnIndex<'t> {
    fn new(turns: &'t [Turn]) -> Self {
        let (mut sorted, odd): (Vec<usize>, Vec<usize>) = (0..turns.len()).partition(|&i| {
            let t = &turns[i];
            t.start.is_finite() && t.end.is_finite() && t.start <= t.end
        });
        sorted.sort_by(|&a, &b| turns[a].start.total_cmp(&turns[b].start));
        let leaves = sorted.len().next_power_of_two();
        let mut max_end = vec![f64::NEG_INFINITY; 2 * leaves];
        for (k, &i) in sorted.iter().enumerate() {
            max_end[leaves + k] = turns[i].end;
        }
        for node in (1..leaves).rev() {
            max_end[node] = max_end[2 * node].max(max_end[2 * node + 1]);
        }
        Self {
            turns,
            sorted,
            max_end,
            leaves,
            odd,
        }
    }

    /// The speaker of a word or region: the turn with the most overlap, else
    /// the nearest turn within [`NEAREST_TURN_S`], else `None` (unknown
    /// speaker). Equal evidence for different speakers never decides a name.
    fn speaker(&self, start: f64, end: f64) -> Option<SpeakerId> {
        // Other ranges are compared with every turn.
        let regular = start.is_finite() && end.is_finite() && start <= end;
        let mut best = BestTurn::default();
        let mut overlap = |i: usize| {
            let t = &self.turns[i];
            let o = ranges::overlap1((start, end), (t.start, t.end));
            if o > 0.0 {
                best.consider(o, t.speaker);
            }
        };
        if regular {
            // Overlap needs `turn.start < end` and `turn.end > start`.
            let hi = self.sorted.partition_point(|&i| self.turns[i].start < end);
            self.each(hi, &|e| e > start, &mut overlap);
            self.odd.iter().copied().for_each(&mut overlap);
        } else {
            (0..self.turns.len()).for_each(&mut overlap);
        }
        if let Some((_, speaker)) = best.0 {
            return speaker;
        }
        let mut near = |i: usize| {
            let t = &self.turns[i];
            let gap = if end <= t.start {
                t.start - end
            } else if start >= t.end {
                start - t.end
            } else {
                0.0
            };
            if gap <= NEAREST_TURN_S {
                best.consider(-gap, t.speaker);
            }
        };
        if regular {
            let reach = NEAREST_TURN_S + NEAREST_MARGIN_S;
            let (from, to) = (start - reach, end + reach);
            let hi = self.sorted.partition_point(|&i| self.turns[i].start <= to);
            self.each(hi, &|e| e >= from, &mut near);
            self.odd.iter().copied().for_each(&mut near);
        } else {
            (0..self.turns.len()).for_each(&mut near);
        }
        best.0.and_then(|(_, speaker)| speaker)
    }

    /// Calls `f` with each of the first `hi` sorted turns whose end `keeps`;
    /// `keeps` must hold for every end later than one it holds for.
    fn each(&self, hi: usize, keeps: &impl Fn(f64) -> bool, f: &mut impl FnMut(usize)) {
        self.visit(1, 0, self.leaves, hi, keeps, f);
    }

    fn visit(
        &self,
        node: usize,
        from: usize,
        to: usize,
        hi: usize,
        keeps: &impl Fn(f64) -> bool,
        f: &mut impl FnMut(usize),
    ) {
        if from >= hi || !keeps(self.max_end[node]) {
            return;
        }
        if node >= self.leaves {
            f(self.sorted[from]);
            return;
        }
        let mid = from + (to - from) / 2;
        self.visit(2 * node, from, mid, hi, keeps, f);
        self.visit(2 * node + 1, mid, to, hi, keeps, f);
    }
}

/// Consecutive words with the same attribution, in order.
fn split_by_attribution(
    words: Vec<Word>,
    attribute: impl Fn(f64, f64) -> Attribution,
) -> Vec<(Attribution, Vec<Word>)> {
    let mut out: Vec<(Attribution, Vec<Word>)> = Vec::new();
    for w in words {
        let s = attribute(w.start, w.end);
        match out.last_mut() {
            Some((cur, run)) if *cur == s => run.push(w),
            _ => out.push((s, vec![w])),
        }
    }
    out
}

/// Speaker IDs in `turns`, in order of first appearance.
pub fn speaker_ids(turns: &[Turn]) -> Vec<SpeakerId> {
    let mut ids: Vec<SpeakerId> = Vec::new();
    for t in turns {
        if !ids.contains(&t.speaker) {
            ids.push(t.speaker);
        }
    }
    ids
}

/// The ranges of one speaker's turns.
pub fn speaker_ranges(turns: &[Turn], speaker: SpeakerId) -> Vec<Range> {
    turns
        .iter()
        .filter(|t| t.speaker == speaker)
        .map(|t| (t.start, t.end))
        .collect()
}

/// A speaker's clean turns: its turns minus every other speaker's turns,
/// pieces of at least [`MIN_CLEAN_S`], the [`MAX_CLEAN_TURNS`] longest, in
/// time order.
pub fn clean_turns(turns: &[Turn], speaker: SpeakerId) -> Vec<Range> {
    ranges::longest(
        single_speaker_ranges(turns, speaker),
        MIN_CLEAN_S,
        MAX_CLEAN_TURNS,
    )
}

fn single_speaker_ranges(turns: &[Turn], speaker: SpeakerId) -> Vec<Range> {
    let own = speaker_ranges(turns, speaker);
    let others: Vec<Range> = turns
        .iter()
        .filter(|t| t.speaker != speaker)
        .map(|t| (t.start, t.end))
        .collect();
    ranges::subtract(&own, &others)
}

/// Sample range `(offset, end)` within a clip paired with its speaker embedding.
pub(crate) type EmbeddedSlice = ((usize, usize), Vec<f32>);

/// Embeds an already bounded sample slice, subdividing only when a model
/// declares an input limit, without any float-seconds round-trip.
pub(crate) fn embed_clip_parts(
    clip: &[f32],
    embedder: &dyn SpeakerEmbedder,
) -> Result<Vec<EmbeddedSlice>> {
    let limit = embedder.max_input_samples().unwrap_or(usize::MAX);
    if limit == 0 {
        return Err(Error::Inference(
            "speaker embedder declares zero input capacity".into(),
        ));
    }
    if clip.is_empty() {
        return Ok(Vec::new());
    }
    let count = clip.len().div_ceil(limit);
    let base = clip.len() / count;
    let extra = clip.len() % count;
    let mut out = Vec::with_capacity(count);
    let mut offset = 0;
    for part in 0..count {
        let end = offset + base + usize::from(part < extra);
        if let Some(vector) = embedder.embed(&clip[offset..end])? {
            if vector.len() != embedder.dim() {
                return Err(Error::Inference(format!(
                    "{} returned {} values, expected {}",
                    embedder.model_id(),
                    vector.len(),
                    embedder.dim()
                )));
            }
            out.push(((offset, end), vector));
        }
        offset = end;
    }
    Ok(out)
}

/// Embeds actual decoded ranges, subdividing only when a model declares an input limit.
pub fn embed_ranges(
    samples: &(impl Samples + ?Sized),
    ranges: &[Range],
    embedder: &dyn SpeakerEmbedder,
) -> Result<Vec<(Range, Vec<f32>)>> {
    let limit = embedder.max_input_samples().unwrap_or(usize::MAX);
    if limit == 0 {
        return Err(Error::Inference(
            "speaker embedder declares zero input capacity".into(),
        ));
    }
    let rate = f64::from(crate::audio::TARGET_RATE);
    let duration = samples.total() as f64 / rate;
    let mut out = Vec::with_capacity(ranges.len());
    for &(a, b) in ranges {
        let a = a.max(0.0).min(duration);
        let b = b.max(a).min(duration);
        let first = ((a * rate) as usize).min(samples.total());
        let last = ((b * rate) as usize).min(samples.total());
        let clip = samples.part(first..last)?;
        if clip.is_empty() {
            continue;
        }
        let parts = embed_clip_parts(clip, embedder)?;
        let clip_len = clip.len();
        out.reserve(parts.len());
        for ((offset, end), vector) in parts {
            let start_s = if offset == 0 {
                a
            } else {
                (first + offset) as f64 / rate
            };
            let end_s = if end == clip_len {
                b
            } else {
                (first + end) as f64 / rate
            };
            out.push(((start_s, end_s), vector));
        }
    }
    Ok(out)
}

/// Centroid of the embeddings of `ranges`; `None` when nothing could be embedded.
pub fn centroid_of(
    samples: &(impl Samples + ?Sized),
    ranges: &[Range],
    embedder: &dyn SpeakerEmbedder,
) -> Result<Option<Centroid>> {
    let parts = embed_ranges(samples, ranges, embedder)?;
    Ok(centroid_from(parts, embedder.model_id()))
}

/// Centroid of what [`embed_ranges`] returned; `None` without a usable part.
pub(crate) fn centroid_from(
    parts: impl IntoIterator<Item = (Range, Vec<f32>)>,
    model: &str,
) -> Option<Centroid> {
    let (ranges, vectors): (Vec<_>, Vec<_>) = parts.into_iter().unzip();
    let mean = mean_normalized(&vectors)?;
    let count = u32::try_from(vectors.len()).unwrap_or(u32::MAX);
    let mut centroid = Centroid::new(model, &mean, count);
    centroid.ranges = ranges
        .into_iter()
        .map(|(a, b)| [a as f32, b as f32])
        .collect();
    Some(centroid)
}

/// One unassigned speaker per diarized cluster, with talk time and the
/// centroid of its clean turns.
pub(crate) fn build_speakers(
    samples: &[f32],
    turns: &[Turn],
    embedder: &dyn SpeakerEmbedder,
) -> Result<Vec<Speaker>> {
    let mut speakers = clusters(turns);
    for speaker in &mut speakers {
        let clean = speaker.clean_speech.iter().map(|&[a, b]| (a, b)).collect();
        let selected = ranges::longest(clean, MIN_CLEAN_S, MAX_CLEAN_TURNS);
        speaker.centroid = centroid_of(samples, &selected, embedder)?;
    }
    Ok(speakers)
}

/// Recover the anonymous speakers and clean speech intervals from turns alone.
/// Computes the cross-speaker overlap intervals once (`O(T log T)`) instead of
/// copying and sorting all other speakers' turns per speaker (`O(S × T log T)`).
pub(crate) fn clusters(turns: &[Turn]) -> Vec<Speaker> {
    let overlap = overlapping_turns(turns);
    let mut by_speaker: BTreeMap<SpeakerId, Vec<Range>> = BTreeMap::new();
    let mut order: Vec<SpeakerId> = Vec::new();
    for t in turns {
        let entry = by_speaker.entry(t.speaker).or_insert_with(|| {
            order.push(t.speaker);
            Vec::new()
        });
        entry.push((t.start, t.end));
    }
    let mut out = Vec::with_capacity(order.len());
    for id in order {
        let own = by_speaker.remove(&id).unwrap_or_default();
        let mut s = Speaker::new(id, TRACK_ID);
        s.talk_s = ranges::total(&own);
        s.clean_speech = ranges::subtract_merged(&own, &overlap)
            .into_iter()
            .map(|(start, end)| [start, end])
            .collect();
        out.push(s);
    }
    out
}

/// A stored meeting's turns, one per run of consecutive segments of the same
/// speaker on each track (time-ordered; unassigned or overlapping segments and
/// silences that [`broscribe_core::ops::continues_turn`] refuses break that
/// track's run). Used where diarization must not run again (ASR-only
/// reprocessing). Voices learn from
/// [`broscribe_core::ops::learnable_speech`] instead.
pub fn segment_runs(meeting: &Meeting) -> Vec<Turn> {
    let mut segs: Vec<&Segment> = meeting.segments.iter().collect();
    segs.sort_by(|a, b| {
        a.track
            .cmp(&b.track)
            .then(a.start.total_cmp(&b.start))
            .then(a.id.cmp(&b.id))
    });
    let mut out: Vec<Turn> = Vec::new();
    let mut prev: Option<SpeakerId> = None;
    let mut prev_track: Option<&str> = None;
    for s in segs {
        if !s.speech_overlap.is_empty() {
            prev = None;
            prev_track = Some(s.track.as_str());
            continue;
        }
        match (s.speaker, out.last_mut()) {
            (Some(sp), Some(last))
                if prev == Some(sp)
                    && prev_track == Some(s.track.as_str())
                    && broscribe_core::ops::continues_turn(last.end, s.start) =>
            {
                last.end = last.end.max(s.end)
            }
            (Some(sp), _) => out.push(Turn {
                start: s.start,
                end: s.end,
                speaker: sp,
            }),
            (None, _) => {}
        }
        prev = s.speaker;
        prev_track = Some(s.track.as_str());
    }
    out.retain(|t| t.end > t.start);
    out.sort_by(|a, b| a.start.total_cmp(&b.start).then(a.speaker.cmp(&b.speaker)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centroid_provenance_keeps_only_successfully_embedded_clean_ranges() {
        let set = crate::testutil::models();
        let samples = crate::testutil::conversation(&[(Some(0), 2.0), (None, 2.0), (Some(1), 2.0)]);
        let centroid = centroid_of(
            &samples,
            &[(0.0, 2.0), (2.0, 4.0), (4.0, 6.0)],
            set.embedder.as_ref(),
        )
        .unwrap()
        .unwrap();
        assert_eq!(centroid.ranges, [[0.0, 2.0], [4.0, 6.0]]);
        assert_eq!(centroid.n_turns, 2);
    }
    use broscribe_core::config::Profile;
    use broscribe_models::fakes::{FakeModelProvider, sine};
    use broscribe_models::{ModelProvider, SpeechSegment, Vad};

    fn tok(text: &str, start: f32, dur: Option<f32>) -> AsrToken {
        AsrToken {
            inferred_start: false,
            inferred_end: false,
            text: text.into(),
            start_s: start,
            duration_s: dur,
        }
    }

    fn turn(start: f64, end: f64, n: u32) -> Turn {
        Turn {
            start,
            end,
            speaker: SpeakerId::new(n).unwrap(),
        }
    }

    #[test]
    fn a_measured_suffix_cannot_recover_an_inferred_word_start() {
        for inferred_start in [false, true] {
            let mut first = tok(" can", 0.0, None);
            first.inferred_start = inferred_start;
            let tokens = [
                first,
                tok("'t", 1.6, Some(0.2)),
                tok(" Friday", 2.0, Some(0.4)),
                tok(".", 2.4, None),
            ];
            let mut flags = Vec::new();
            let words = assemble_words(&tokens, 0.0, Some(&mut flags));
            assert_eq!(words, tokens_to_words(&tokens, 0.0));
            assert_eq!(words[0].text, "can't");
            assert_eq!(flags, [inferred_start, true]);
        }
    }

    #[test]
    fn words_from_tokens() {
        let tokens = [
            tok("\u{2581}Hel", 0.0, Some(0.2)),
            tok("lo", 0.2, Some(0.1)),
            tok(" there", 0.5, None),
            tok(",", 0.9, None),
            tok("\u{2581}", 1.2, None),
            tok("ok", 1.3, None),
        ];
        let w = tokens_to_words(&tokens, 10.0);
        let texts: Vec<&str> = w.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(texts, ["Hello", "there,", "ok"]);
        assert!((w[0].start - 10.0).abs() < 1e-6 && (w[0].end - 10.3).abs() < 1e-5);
        // "there" ends at the next token's start; "," at the next one's.
        assert!((w[1].end - 11.2).abs() < 1e-5);
        // The last token has no duration and no successor: +0.08 s.
        assert!((w[2].end - (11.3 + DEFAULT_WORD_S)).abs() < 1e-5);
        assert!((w[2].start - 11.2).abs() < 1e-5);
    }

    #[test]
    fn word_to_speaker() {
        let turns = vec![turn(0.0, 2.0, 1), turn(1.5, 4.0, 2), turn(10.0, 11.0, 1)];
        let index = TurnIndex::new(&turns);
        let s = |n| Some(SpeakerId::new(n).unwrap());
        assert_eq!(index.speaker(0.2, 0.5), s(1));
        // More overlap with S2.
        assert_eq!(index.speaker(1.6, 2.5), s(2));
        // No overlap: nearest within 2 s.
        assert_eq!(index.speaker(5.0, 5.2), s(2));
        assert_eq!(index.speaker(8.5, 8.9), s(1));
        // Too far from everyone.
        assert_eq!(index.speaker(6.5, 7.0), None);
        assert_eq!(TurnIndex::new(&[]).speaker(0.0, 1.0), None);
    }

    #[test]
    fn tied_answers_keep_their_words_without_guessing_a_speaker_or_an_overlap() {
        let mut turns = [turn(0., 2., 1), turn(3., 6., 2), turn(6., 9., 3)];
        let words = [
            ("Yes", 2.25, 2.75), // Equal gaps.
            ("Later", 4., 4.5),
            ("No", 5.75, 6.25), // Equal shares of adjacent, non-overlapping turns.
        ]
        .map(|(text, start, end)| Word {
            text: text.into(),
            start,
            end,
        });
        for _ in 0..2 {
            let segments = segments_from(vec![((2., 7.), words.to_vec(), String::new())], &turns);
            assert_eq!(segments.len(), 3);
            assert_eq!(segments[1].speaker, Some(turns[1].speaker));
            for i in [0, 2] {
                assert_eq!(segments[i].speaker, None);
                assert!(segments[i].speech_overlap.is_empty());
                assert_eq!(segments[i].words, words[i..=i]);
            }
            turns.reverse();
        }
        let single = [turn(0., 2., 1), turn(3., 6., 1), turn(6., 9., 1)];
        let index = TurnIndex::new(&single);
        assert_eq!(index.speaker(2.25, 2.75), Some(single[0].speaker));
        assert_eq!(index.speaker(5.75, 6.25), Some(single[0].speaker));
    }

    /// Full scan: all equally good candidates must name the same speaker.
    fn scanned(start: f64, end: f64, turns: &[Turn]) -> Option<SpeakerId> {
        let mut scores = Vec::new();
        for t in turns {
            let o = ranges::overlap1((start, end), (t.start, t.end));
            if o > 0.0 {
                scores.push((o, t.speaker));
                continue;
            }
            let gap = if end <= t.start {
                t.start - end
            } else if start >= t.end {
                start - t.end
            } else {
                0.0
            };
            if gap <= NEAREST_TURN_S {
                scores.push((-gap, t.speaker));
            }
        }
        let &(best, speaker) = scores.iter().max_by(|a, b| a.0.total_cmp(&b.0))?;
        scores
            .iter()
            .all(|&(score, id)| score < best || id == speaker)
            .then_some(speaker)
    }

    /// A fixed xorshift sequence: the same synthetic cases on every run.
    struct Cases(u64);

    impl Cases {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }

        /// A time on a quarter-second grid, so overlaps and gaps often tie.
        fn time(&mut self) -> f64 {
            self.below(400) as f64 * 0.25
        }

        /// A length: mostly short, sometimes empty, inverted, long or
        /// not finite.
        fn len(&mut self) -> f64 {
            match self.below(16) {
                0 => 0.0,
                1 => -0.5,
                2 => 60.0,
                3 => f64::INFINITY,
                4 => f64::NAN,
                _ => (1 + self.below(16)) as f64 * 0.25,
            }
        }
    }

    #[test]
    fn turn_lookup_gives_every_word_the_speaker_a_full_scan_gives() {
        let mut cases = Cases(0x9E37_79B9_7F4A_7C15);
        for case in 0..300 {
            // Turns out of order, overlapping, touching and repeated with
            // another speaker.
            let mut turns: Vec<Turn> = (0..cases.below(40))
                .map(|_| {
                    let start = cases.time();
                    let end = start + cases.len();
                    turn(start, end, 1 + cases.below(4) as u32)
                })
                .collect();
            if let Some(&t) = turns.get(cases.below(8) as usize) {
                turns.push(turn(t.start, t.end, 5));
            }
            let index = TurnIndex::new(&turns);
            let mut expected = Vec::new();
            let mut got = Vec::new();
            for _ in 0..1 + cases.below(4) {
                // Words in no particular order.
                let words: Vec<Word> = (0..cases.below(30))
                    .map(|k| {
                        let start = cases.time();
                        Word {
                            text: format!("w{k}"),
                            start,
                            end: start + cases.len(),
                        }
                    })
                    .collect();
                let start = cases.time();
                let range = (start, start + cases.len());
                if words.is_empty() {
                    expected.push(scanned(range.0, range.1, &turns));
                    got.push(index.speaker(range.0, range.1));
                } else {
                    expected.extend(words.iter().map(|w| scanned(w.start, w.end, &turns)));
                    got.extend(words.iter().map(|w| index.speaker(w.start, w.end)));
                }
            }
            assert_eq!(got, expected, "case {case}: {turns:?}");
        }
    }

    #[test]
    fn overlapping_voices_keep_text_without_assigning_a_speaker() {
        let turns = [
            turn(3.0, 8.0, 2),
            turn(0.0, 5.0, 1),
            turn(0.5, 1.5, 1),
            turn(8.0, 9.0, 3),
        ];
        let words = [
            ("before", 1.0, 2.0),
            ("both", 2.5, 4.0),
            ("voices", 4.0, 5.0),
            ("after", 5.0, 6.0),
            ("next", 7.5, 8.5),
        ]
        .map(|(text, start, end)| Word {
            text: text.into(),
            start,
            end,
        });
        let regions = vec![
            (
                (0.0, 9.0),
                words.to_vec(),
                "before both voices after next".into(),
            ),
            ((2.0, 6.0), Vec::new(), "Text without word times.".into()),
        ];
        let segments = segments_from(regions.clone(), &turns);
        let ranges = vec![[3.0, 5.0]];
        assert_eq!(
            segments.iter().map(|s| s.text.as_str()).collect::<Vec<_>>(),
            [
                "before",
                "both voices",
                "after",
                "next",
                "Text without word times."
            ]
        );
        assert_eq!(segments[0].speaker, Some(turns[1].speaker));
        assert_eq!(segments[1].speaker, None);
        assert_eq!(segments[1].words, words[1..3]);
        assert_eq!(segments[1].speech_overlap, ranges);
        assert_eq!(segments[2].speaker, Some(turns[0].speaker));
        assert_eq!(segments[3].speaker, None);
        assert!(segments[3].speech_overlap.is_empty());
        assert_eq!(segments[4].speaker, None);
        assert_eq!(segments[4].speech_overlap, ranges);

        let stored_turns = [turn(1.0, 2.0, 1), turn(5.0, 6.0, 2)];
        assert_eq!(
            segments_with_overlap(regions, &stored_turns, &[(3.0, 5.0)], &[(7.5, 8.5)]),
            segments
        );
    }

    #[test]
    fn clean_turns_drop_overlap_and_short_pieces() {
        let turns = vec![
            turn(0.0, 3.0, 1),
            turn(2.0, 4.0, 2),
            turn(5.0, 6.0, 1),
            turn(7.0, 12.0, 1),
        ];
        let s1 = SpeakerId::new(1).unwrap();
        assert_eq!(clean_turns(&turns, s1), vec![(0.0, 2.0), (7.0, 12.0)]);
        let many: Vec<Turn> = (0..30)
            .map(|i| turn(i as f64 * 3.0, i as f64 * 3.0 + 2.0, 1))
            .collect();
        assert_eq!(clean_turns(&many, s1).len(), MAX_CLEAN_TURNS);
    }

    #[test]
    fn labels_follow_first_appearance() {
        let d = |a, b, s| DiarSegment {
            start_s: a,
            end_s: b,
            speaker: s,
        };
        let t = label_turns(&[d(5.0, 6.0, 0), d(0.0, 1.0, 3), d(2.0, 2.0, 1)]);
        assert_eq!(t, vec![turn(0.0, 1.0, 1), turn(5.0, 6.0, 2)]);
    }

    #[test]
    fn analyze_two_tones() {
        let mut audio = sine(200.0, 4.0, 0.5);
        audio.extend(sine(440.0, 4.0, 0.5));
        let provider = FakeModelProvider {
            schedule: vec![
                DiarSegment {
                    start_s: 0.0,
                    end_s: 4.0,
                    speaker: 7,
                },
                DiarSegment {
                    start_s: 4.0,
                    end_s: 8.0,
                    speaker: 2,
                },
            ],
            asr_words: vec![
                "alpha".into(),
                "beta".into(),
                "gamma".into(),
                "delta".into(),
            ],
            ..FakeModelProvider::default()
        };
        let mut models = provider.load(&Profile::default()).unwrap();
        let a = analyze(&audio, &mut models, AnalyzeOptions::default()).unwrap();
        assert_eq!(a.speakers.len(), 2);
        assert_eq!(a.speakers[0].id.to_string(), "S1");
        assert!((a.speakers[0].talk_s - 4.0).abs() < 1e-9);
        let c1 = a.speakers[0].centroid.as_ref().unwrap();
        let c2 = a.speakers[1].centroid.as_ref().unwrap();
        assert_eq!(c1.model, "nemo-titanet-large");
        assert_ne!(c1.vector().unwrap(), c2.vector().unwrap());
        // The VAD finds one 8 s region; its words split at the speaker change.
        assert_eq!(a.segments.len(), 2);
        assert_eq!(a.segments[0].text, "alpha beta");
        assert_eq!(a.segments[1].speaker, SpeakerId::new(2).ok());

        let b = analyze(&audio, &mut models, AnalyzeOptions { run_asr: false }).unwrap();
        assert!(b.segments.is_empty());
        assert_eq!(b.speakers, a.speakers);
    }

    #[test]
    fn temporary_meeting_keeps_clean_turns_and_other_audio_keeps_only_timed_text() {
        let samples = crate::testutil::conversation(&[(Some(0), 3.0), (Some(1), 3.0)]);
        let languages = [LanguageSpan {
            lang: "fr".into(),
            from_s: 3.0,
            to_s: 6.0,
        }];
        let mut models = FakeModelProvider::default()
            .load_ephemeral(&Profile::default())
            .unwrap();
        models.diarizer = Box::new(crate::testutil::ToneDiarizer);
        let meeting = analyze_ephemeral_models(&samples, &mut models, &languages).unwrap();
        assert_eq!(
            meeting.diar_segments,
            [turn(0.0, 3.0, 1), turn(3.0, 6.0, 2)]
        );
        assert_eq!(meeting.speakers.len(), 2);
        assert!(meeting.speakers.iter().all(|s| s.centroid.is_none()));
        assert_eq!(meeting.speakers[1].clean_speech, [[3.0, 6.0]]);

        let mut speech = FakeModelProvider::default()
            .load_speech(&Profile::default())
            .unwrap();
        let audio = analyze_speech(&samples, &mut speech, &languages, None).unwrap();
        assert!(audio.speakers.is_empty() && audio.diar_segments.is_empty());
        assert_eq!(audio.segments.len(), 2);
        assert_eq!(audio.segments[1].words[0].start, 3.0);
        for (mut labeled, plain) in meeting.segments.into_iter().zip(audio.segments) {
            assert!(labeled.speaker.take().is_some());
            assert_eq!(plain, labeled);
        }
    }

    #[test]
    fn language_cuts_keep_context_only_with_detected_speech() {
        // A 392 ms leading margin alone can produce a spurious word. Two
        // nearby detections also share context, including a gap between them.
        let samples = vec![0.0; 4 * TARGET_RATE as usize];
        let asr = broscribe_models::fakes::FakeAsr::new(&[]);
        let ranges = |languages: &[LanguageSpan]| {
            let speech = OfflineSpeech {
                regions: vec![SpeechSegment {
                    start_s: 0.458,
                    end_s: 3.5,
                }],
                detected_samples: Some(vec![(15_328, 26_816), (36_000, 48_000)]),
            };
            transcribe_segments(&samples, speech, &asr, languages, None)
                .unwrap()
                .regions
                .into_iter()
                .map(|(range, _, _)| range)
                .collect::<Vec<_>>()
        };
        let span = |from_s, to_s| LanguageSpan {
            from_s,
            to_s,
            lang: "en".into(),
        };
        assert_eq!(ranges(&[]), [(0.458, 3.5)]);
        assert_eq!(
            ranges(&[span(0.85, 1.8), span(2.1, 3.1)]),
            [(0.85, 1.8), (2.1, 3.1)]
        );
        // Cuts exactly at the detector boundaries and inside speech.
        assert_eq!(
            ranges(&[span(0.958, 1.3), span(1.3, 1.676), span(2.25, 3.0)]),
            [(0.958, 1.3), (1.3, 1.676), (2.25, 3.0)]
        );
    }

    #[test]
    fn long_regions_are_cut_for_asr() {
        struct OneRegion;
        impl Vad for OneRegion {
            fn segments(&mut self, _: &[f32]) -> Result<Vec<SpeechSegment>> {
                panic!("final analysis must request offline speech regions")
            }

            fn offline_segments(&mut self, _: &[f32]) -> Result<OfflineSpeech> {
                Ok(OfflineSpeech::unpadded(vec![SpeechSegment {
                    start_s: 0.0,
                    end_s: 70.0,
                }]))
            }
        }
        let mut models = FakeModelProvider::default()
            .load(&Profile::default())
            .unwrap();
        models.vad = Box::new(OneRegion);
        let audio = sine(200.0, 70.0, 0.5);
        let a = analyze(&audio, &mut models, AnalyzeOptions::default()).unwrap();
        // 3 pieces × 2 words, all one speaker → one segment per piece.
        assert_eq!(a.segments.len(), 3);
        assert!(a.segments.iter().all(|s| s.end - s.start <= MAX_ASR_S));
    }
}

#[cfg(test)]
mod multitrack_turn_tests {
    use super::*;
    #[test]
    fn multitrack_interleaved_other_track_does_not_break_clean_turns() {
        let mut meeting = Meeting::new(
            broscribe_core::MeetingId::parse("m-000001").unwrap(),
            broscribe_core::schema::Source::Recording,
            broscribe_core::schema::now(),
        );
        for (id, track, speaker, start, end) in [
            (0, "mic", 1, 0.0, 0.8),
            (1, "system", 2, 0.4, 0.7),
            (2, "mic", 1, 0.8, 1.6),
            (3, "system", 2, 1.2, 1.5),
        ] {
            meeting.segments.push(Segment {
                original_text: None,
                speech_overlap: Vec::new(),
                id,
                track: track.into(),
                speaker: Some(SpeakerId::new(speaker).unwrap()),
                start,
                end,
                text: "Synthetic".into(),
                words: Vec::new(),
            });
        }
        assert_eq!(
            speaker_ranges(&segment_runs(&meeting), SpeakerId::new(1).unwrap()),
            vec![(0.0, 1.6)]
        );
    }

    #[test]
    fn a_long_silence_ends_a_stored_turn() {
        let mut meeting = Meeting::new(
            broscribe_core::MeetingId::parse("m-000003").unwrap(),
            broscribe_core::schema::Source::Recording,
            broscribe_core::schema::now(),
        );
        let s1 = SpeakerId::new(1).unwrap();
        for (id, start, end) in [(0, 0.0, 1.0), (1, 1.5, 2.0), (2, 602.0, 604.0)] {
            meeting.segments.push(Segment {
                original_text: None,
                speech_overlap: Vec::new(),
                id,
                track: "mic".into(),
                speaker: Some(s1),
                start,
                end,
                text: "Synthetic".into(),
                words: Vec::new(),
            });
        }
        assert_eq!(
            speaker_ranges(&segment_runs(&meeting), s1),
            vec![(0.0, 2.0), (602.0, 604.0)]
        );
        // Speech a new transcription finds inside the silence is nobody's.
        let found = segments_from(
            vec![((300.0, 301.0), Vec::new(), "New words".into())],
            &segment_runs(&meeting),
        );
        assert_eq!(found[0].speaker, None);
    }

    #[test]
    fn overlapping_segments_are_excluded_and_break_stored_turns() {
        let mut meeting = Meeting::new(
            broscribe_core::MeetingId::parse("m-000002").unwrap(),
            broscribe_core::schema::Source::Recording,
            broscribe_core::schema::now(),
        );
        let s1 = SpeakerId::new(1).unwrap();
        meeting.segments = vec![
            Segment {
                id: 0,
                track: "t0".into(),
                speaker: Some(s1),
                start: 0.0,
                end: 2.0,
                text: "Clean first.".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
            Segment {
                id: 1,
                track: "t0".into(),
                speaker: Some(s1),
                start: 2.0,
                end: 4.0,
                text: "Overlapping middle.".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: vec![[2.5, 3.5]],
            },
            Segment {
                id: 2,
                track: "t0".into(),
                speaker: Some(s1),
                start: 4.0,
                end: 6.0,
                text: "Clean second.".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            },
        ];
        assert_eq!(
            speaker_ranges(&segment_runs(&meeting), s1),
            vec![(0.0, 2.0), (4.0, 6.0)]
        );
    }

    #[test]
    fn transcribe_regions_rejects_mismatched_batch_output_count() {
        use broscribe_models::{Asr, AsrOutput, SpeechSegment, Vad};

        struct TwoSegmentVad;
        impl Vad for TwoSegmentVad {
            fn segments(&mut self, _pcm_16k: &[f32]) -> Result<Vec<SpeechSegment>> {
                Ok(vec![
                    SpeechSegment {
                        start_s: 0.0,
                        end_s: 1.0,
                    },
                    SpeechSegment {
                        start_s: 2.0,
                        end_s: 3.0,
                    },
                ])
            }
        }

        struct ShortBatchAsr;
        impl Asr for ShortBatchAsr {
            fn accepts_hotwords(&self) -> bool {
                false
            }

            fn transcribe(&self, _pcm_16k: &[f32]) -> Result<AsrOutput> {
                Ok(AsrOutput {
                    text: "ok".into(),
                    tokens: Vec::new(),
                })
            }

            fn transcribe_batch(
                &self,
                inputs: &[(&[f32], Option<&str>)],
                _: &mut dyn FnMut(usize),
            ) -> Result<Vec<AsrOutput>> {
                assert_eq!(inputs.len(), 2);
                Ok(vec![AsrOutput {
                    text: "only one".into(),
                    tokens: Vec::new(),
                }])
            }
        }

        let pcm = vec![0.0f32; 4 * TARGET_RATE as usize];
        let mut vad = TwoSegmentVad;
        let asr = ShortBatchAsr;
        let err = transcribe_regions(&pcm, &mut vad, &asr, &[], None).unwrap_err();
        assert_eq!(err.code(), "inference");
        assert!(err.to_string().contains("1 result(s) for 2 input piece(s)"));
    }
}

#[cfg(test)]
mod bounded_embedding_tests {
    use super::*;
    use broscribe_models::fakes::{ToneEmbedder, sine};

    #[test]
    fn bounded_centroids_cover_just_over_capacity_and_many_parts() {
        let mut model = ToneEmbedder::new("bounded", 16);
        model.max_samples = Some(2 * 16_000);
        for seconds in [2.25, 7.25] {
            let audio = sine(200.0, seconds, 0.5);
            let parts = embed_ranges(&audio, &[(0.0, seconds)], &model).unwrap();
            assert_eq!(parts.len(), if seconds < 3.0 { 2 } else { 4 });
            assert_eq!(parts.first().unwrap().0.0, 0.0);
            assert_eq!(parts.last().unwrap().0.1, seconds);
            assert!(parts.windows(2).all(|p| p[0].0.1 == p[1].0.0));
            assert!(parts.iter().all(|((a, b), _)| b - a <= 2.0));
            let centroid = centroid_of(&audio, &[(0.0, seconds)], &model)
                .unwrap()
                .unwrap();
            let expected = ToneEmbedder::new("bounded", 16)
                .embed(&sine(200.0, 1.0, 0.5))
                .unwrap()
                .unwrap();
            assert!(
                broscribe_core::identity::cosine(&centroid.vector().unwrap(), &expected) > 0.99
            );
        }
    }
}

#[cfg(test)]
#[path = "incremental/replay.rs"]
mod replay;
