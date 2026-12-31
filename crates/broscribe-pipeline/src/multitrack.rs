//! Independent, track-addressable sources merged on one recording timeline.
use crate::analyze::{self, Analysis, AnalyzeOptions, Turn};
use crate::audio::TARGET_RATE;
use crate::manifest::{MAX_SOURCE_OFFSET_S, ManifestSource};
use crate::record::MeEvidence;
use crate::{ProgressSink, Recognition};
use broscribe_core::schema::{LanguageSpan, TrackRole};
use broscribe_core::{Error, MeetingId, Result, SpeakerId};
use broscribe_models::ModelSet;
use broscribe_platform::{DecoderChain, PcmSink};

/// Rate, length and energy of a decoded track, without holding its samples:
/// verifying an encoded track never needs a second copy of it.
#[derive(Default)]
struct Level {
    rate: u32,
    frames: usize,
    lost: u64,
    energy: f64,
}
impl PcmSink for Level {
    fn format(&mut self, rate: u32) -> Result<()> {
        if rate == 0 {
            return Err(Error::InvalidInput("decoded sample rate is zero".into()));
        }
        self.rate = rate;
        Ok(())
    }
    fn lost(&mut self, frames: u64) {
        self.lost += frames;
    }
    fn samples(&mut self, samples: &[f32]) -> Result<()> {
        self.frames += samples.len();
        // Sample by sample: the same sum as over the whole decoded track.
        for s in samples {
            self.energy += f64::from(*s).powi(2);
        }
        Ok(())
    }
}

/// `offset_s` in 16 kHz frames; `invalid_input` unless it is finite and
/// within [`MAX_SOURCE_OFFSET_S`], so no timeline arithmetic can overflow
/// and no offset pads a track with more silence than that limit.
pub(crate) fn offset_frames(offset_s: f64) -> Result<i64> {
    if !offset_s.is_finite() || offset_s.abs() > MAX_SOURCE_OFFSET_S {
        return Err(Error::InvalidInput(format!(
            "source offset {offset_s} s must be finite and within ±{MAX_SOURCE_OFFSET_S} s"
        )));
    }
    // Bounded above, so the rounded frame count is exact in i64.
    Ok((offset_s * f64::from(TARGET_RATE)).round() as i64)
}

/// Frames trimmed from the start of a track (negative offset) and the frame
/// at which the rest starts on the meeting timeline (positive offset).
pub(crate) fn placement(offset: i64, len: usize) -> (usize, usize) {
    let skip = usize::try_from(-offset).map_or(0, |skip| skip.min(len));
    let start = usize::try_from(offset).unwrap_or(0);
    (skip, start)
}

/// Decode precisely the selected audio track at model rate, with the same
/// container-duration check and ffmpeg fallback as whole-file decoding.
pub fn decode_source(decoders: &DecoderChain, source: &ManifestSource) -> Result<Vec<f32>> {
    crate::audio::decode_track_16k(
        decoders,
        &source.path,
        source.audio_track_index.unwrap_or(0),
    )
    .map(|d| d.samples)
}

/// The speech of a track known to hold one voice: its ASR regions and one
/// speaker-1 turn per region.
fn one_voice_turns(
    samples: &[f32],
    vad: &mut dyn broscribe_models::Vad,
    asr: &dyn broscribe_models::Asr,
    languages: &[LanguageSpan],
    progress: Option<&dyn ProgressSink>,
) -> Result<(analyze::Transcription, Vec<Turn>)> {
    // Here ASR boundaries double as voice evidence. Context would count
    // silence as talk time and could qualify a short reply for embedding.
    let speech = broscribe_models::OfflineSpeech::unpadded(vad.voice_segments(samples)?);
    let regions = analyze::transcribe_segments(samples, speech, asr, languages, progress)?;
    let id = SpeakerId::new(1)?;
    let turns = regions
        .regions
        .iter()
        .map(|((a, b), _, _)| Turn {
            start: *a,
            end: *b,
            speaker: id,
        })
        .collect();
    Ok((regions, turns))
}

/// The transcript of a track known to hold one voice, every segment speaker
/// 1, with no speaker record and no embedding: for a caller that builds the
/// track's speakers itself from its own embeddings (the non-room mic of
/// [`crate::record::analyze_tracks_with`]). Takes only `vad` and `asr` so callers
/// can run `models.diarizer` concurrently on another track.
pub(crate) fn one_voice_transcript_with(
    samples: &[f32],
    vad: &mut dyn broscribe_models::Vad,
    asr: &dyn broscribe_models::Asr,
    languages: &[LanguageSpan],
    progress: Option<&dyn ProgressSink>,
) -> Result<Analysis> {
    let (regions, turns) = one_voice_turns(samples, vad, asr, languages, progress)?;
    Ok(regions.finish(samples, turns, Vec::new()))
}

/// Most 3 s slices sampled across a single-person track for voice-conflict
/// checks and centroid extraction; keeps long tracks bounded while still
/// sampling evenly from start to finish.
const MAX_SINGLE_PERSON_SLICES: usize = 24;

/// ASR and centroid extraction without diarization for a known single-person track.
/// Multiple incompatible voice embeddings in clean VAD regions trigger normal
/// diarization instead; a manifest hint never forces different voices together.
pub(crate) fn single_person(
    samples: &[f32],
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    progress: Option<&dyn ProgressSink>,
) -> Result<Analysis> {
    let (vad, asr) = (models.vad.as_mut(), models.asr.as_ref());
    let (regions, turns) = one_voice_turns(samples, vad, asr, languages, progress)?;
    let mut ranges: Vec<_> = turns
        .iter()
        .filter(|t| t.end - t.start >= analyze::MIN_CLEAN_S)
        .flat_map(|t| {
            let count = ((t.end - t.start) / 3.0).ceil() as usize;
            let step = (t.end - t.start) / count as f64;
            (0..count).map(move |i| (t.start + i as f64 * step, t.start + (i + 1) as f64 * step))
        })
        .collect();
    if ranges.len() > MAX_SINGLE_PERSON_SLICES {
        let n = ranges.len();
        ranges = (0..MAX_SINGLE_PERSON_SLICES)
            .map(|i| ranges[i * (n - 1) / (MAX_SINGLE_PERSON_SLICES - 1)])
            .collect();
    }
    let vectors = analyze::embed_ranges(samples, &ranges, models.embedder.as_ref())?;
    // A deliberately conservative conflict gate: uncertain evidence preserves
    // the participant mapping rather than inventing additional speakers.
    // Non-finite, zero-norm, or mismatched vectors count as conflicting.
    if vectors
        .iter()
        .any(|(_, v)| !broscribe_core::identity::finite_vector(v))
        || vectors.iter().enumerate().any(|(i, (_, a))| {
            vectors[i + 1..].iter().any(|(_, b)| {
                let score = broscribe_core::identity::cosine(a, b);
                !score.is_finite() || score < 0.5
            })
        })
    {
        let turns = analyze::label_turns(&models.diarizer.diarize(samples)?);
        let speakers = analyze::build_speakers(samples, &turns, models.embedder.as_ref())?;
        return Ok(regions.finish(samples, turns, speakers));
    }
    let mut speaker = broscribe_core::schema::Speaker::new(SpeakerId::new(1)?, "t0");
    speaker.talk_s = turns.iter().map(|t| t.end - t.start).sum();
    // VAD regions alone cannot establish single-speaker coverage.
    speaker.centroid = analyze::centroid_from(vectors, models.embedder.model_id());
    let speakers = if turns.is_empty() {
        Vec::new()
    } else {
        vec![speaker]
    };
    Ok(regions.finish(samples, turns, speakers))
}

pub(crate) fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return -1.0;
    }
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let norm = (a.iter().map(|x| x * x).sum::<f32>() * b.iter().map(|x| x * x).sum::<f32>()).sqrt();
    if norm > 0.0 { dot / norm } else { -1.0 }
}

/// Keep timing evidence paired with its word through trimming and clipping.
fn retain_words(
    segment: &mut broscribe_core::schema::Segment,
    flags: Option<&mut Vec<bool>>,
    keep: impl Fn(&broscribe_core::schema::Word) -> bool,
) {
    if let Some(flags) = flags {
        let mut words = segment.words.iter();
        flags.retain(|_| keep(words.next().unwrap()));
    }
    segment.words.retain(keep);
}

/// Merge without mixing PCM or sharing track-local speaker IDs. Negative
/// offsets trim content before meeting time zero, including word timestamps.
pub(crate) fn append(
    out: &mut Analysis,
    mut track: Analysis,
    track_id: &str,
    offset: f64,
) -> Result<()> {
    let base = out
        .speakers
        .iter()
        .map(|s| s.id.number())
        .max()
        .unwrap_or(0);
    let map = |id: SpeakerId| SpeakerId::new(base + id.number());
    for speaker in &mut track.speakers {
        speaker.id = map(speaker.id)?;
        speaker.track = track_id.into();
        for [start, end] in &mut speaker.clean_speech {
            *start = (*start + offset).max(0.0);
            *end += offset;
        }
        speaker.clean_speech.retain(|[start, end]| end > start);
        if let Some(centroid) = &mut speaker.centroid {
            for range in &mut centroid.ranges {
                range[0] = (range[0] + offset as f32).max(0.0);
                range[1] += offset as f32;
            }
            centroid.ranges.retain(|r| r[1] > r[0]);
        }
    }
    // Give each appended segment a distinct temporary ID before sorting.
    // The pair may already have lost some segments to clipping.
    let mut next = out.segments.last().map_or(0, |s| s.id + 1);
    for mut segment in track.segments {
        segment.start += offset;
        segment.end += offset;
        if segment.end <= 0.0 {
            continue;
        }
        segment.start = segment.start.max(0.0);
        segment.track = track_id.into();
        segment.speaker = segment.speaker.map(map).transpose()?;
        for [start, end] in &mut segment.speech_overlap {
            *start = (*start + offset).max(0.0);
            *end += offset;
        }
        segment.speech_overlap.retain(|[start, end]| end > start);
        for word in &mut segment.words {
            word.start = (word.start + offset).max(0.0);
            word.end += offset;
        }
        let mut flags = track.inferred_times.remove(&segment.id);
        retain_words(&mut segment, flags.as_mut(), |w| w.end > 0.0);
        segment.id = next;
        if let Some(flags) = flags {
            out.inferred_times.insert(next, flags);
        }
        next += 1;
        out.segments.push(segment);
    }
    for mut turn in track.diar_segments {
        turn.start = (turn.start + offset).max(0.0);
        turn.end += offset;
        if turn.end > turn.start {
            turn.speaker = map(turn.speaker)?;
            out.diar_segments.push(turn);
        }
    }
    out.speakers.extend(track.speakers);
    out.duration_s = out.duration_s.max((track.duration_s + offset).max(0.0));
    sort(out);
    Ok(())
}
pub(crate) fn empty() -> Analysis {
    Analysis {
        segments: Vec::new(),
        inferred_times: Default::default(),
        speakers: Vec::new(),
        diar_segments: Vec::new(),
        duration_s: 0.0,
        paired_mic_without_me_verification: false,
        echo_report: None,
    }
}
pub(crate) fn sort(out: &mut Analysis) {
    out.segments
        .sort_by(|a, b| a.start.total_cmp(&b.start).then(a.track.cmp(&b.track)));
    let mut original = std::mem::take(&mut out.inferred_times);
    for (id, segment) in out.segments.iter_mut().enumerate() {
        if let Some(flags) = original.remove(&segment.id) {
            out.inferred_times.insert(id as u32, flags);
        }
        segment.id = id as u32;
    }
    out.diar_segments
        .sort_by(|a, b| a.start.total_cmp(&b.start));
}

pub(crate) use broscribe_core::schema::mic_system_pair;

/// Me's evidence as stored now, which a mic + system pair of `sources` is
/// analyzed against (Me's confirmed prints derived from a `held_out` meeting
/// left out); `None` without such a pair. A publisher fences on it
/// ([`MeEvidence::still_current`]) so a forget during the analysis never
/// publishes Me naming from the forgotten voice.
pub(crate) fn me_evidence(
    env: &crate::Env<'_>,
    sources: &[ManifestSource],
    model: &str,
    held_out: &[MeetingId],
) -> Result<Option<MeEvidence>> {
    mic_system_pair(sources.iter().map(|s| s.role))
        .map(|_| MeEvidence::load(env.lib, model, held_out))
        .transpose()
}

/// Analyze N independent sources while holding at most one independent track's
/// decoded PCM buffer (or one mic + system pair) in memory at a time. Probes
/// all sources up front so a missing or unreadable later track fails fast
/// before spending CPU on earlier tracks, reads each with `decode`, then calls
/// `on_track(index, samples, &analysis, models)` right after each track is
/// analyzed and appended to `analysis`, before its PCM buffer is dropped.
#[allow(clippy::too_many_arguments)]
pub(crate) fn analyze_sources_streaming(
    env: &crate::Env<'_>,
    sources: &[ManifestSource],
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    setup: Option<broscribe_dsp::Setup>,
    handling: Option<broscribe_dsp::EchoHandling>,
    me: Option<&MeEvidence>,
    mut decode: impl FnMut(usize, &ManifestSource) -> Result<Vec<f32>>,
    on_track: impl FnMut(usize, &[f32], &Analysis, &ModelSet) -> Result<()>,
) -> Result<Analysis> {
    if sources.is_empty() {
        return Err(Error::InvalidInput(
            "multi-track import has no sources".into(),
        ));
    }
    let offsets = sources
        .iter()
        .map(|s| offset_frames(s.offset_s))
        .collect::<Result<Vec<_>>>()?;
    let mut verified: std::collections::HashSet<(&std::path::Path, usize)> =
        std::collections::HashSet::new();
    for source in sources {
        let track = source.audio_track_index.unwrap_or(0);
        if !verified.insert((source.path.as_path(), track)) {
            continue;
        }
        env.decoders.probe_track(&source.path, track)?;
    }
    analyze_sources_core(
        env,
        sources,
        &offsets,
        |_| true,
        |i, source| decode(i, source).map(std::borrow::Cow::Owned),
        models,
        languages,
        setup,
        handling,
        me,
        on_track,
    )
}

/// Test entry point: [`analyze_sources_streaming`] with an explicit setup and
/// echo handling for a mic + system pair, against Me's evidence as stored now.
#[cfg(test)]
pub(crate) fn analyze_sources_with_setup(
    env: &crate::Env<'_>,
    sources: &[ManifestSource],
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    setup: Option<broscribe_dsp::Setup>,
    handling: Option<broscribe_dsp::EchoHandling>,
) -> Result<Analysis> {
    let me = me_evidence(env, sources, models.embedder.model_id(), &[])?;
    analyze_sources_streaming(
        env,
        sources,
        models,
        languages,
        setup,
        handling,
        me.as_ref(),
        |_, source| decode_source(env.decoders, source),
        |_, _, _, _| Ok(()),
    )
}

/// The role-aware analysis of [`analyze_sources_streaming`] on already
/// decoded 16 kHz audio: `audio[i]` is `sources[i]`, whose path is not read.
/// A mic + system pair goes through [`crate::record::analyze_tracks_with`]
/// (ignoring Me samples derived from a `held_out` meeting), participant
/// tracks through the single-person path, others through plain analysis.
/// Track labels are `t<i>`.
#[allow(clippy::too_many_arguments)] // Mirrors `analyze_tracks_with`' explicit inputs.
pub(crate) fn analyze_decoded(
    env: &crate::Env<'_>,
    sources: &[ManifestSource],
    audio: &[&[f32]],
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    setup: Option<broscribe_dsp::Setup>,
    handling: Option<broscribe_dsp::EchoHandling>,
    held_out: &[MeetingId],
    excluded_audio: Option<&[String]>,
) -> Result<Analysis> {
    if audio.len() != sources.len() {
        return Err(Error::InvalidInput(
            "source/audio track count differs".into(),
        ));
    }
    let offsets = sources
        .iter()
        .map(|s| offset_frames(s.offset_s))
        .collect::<Result<Vec<_>>>()?;
    let me = me_evidence(env, sources, models.embedder.model_id(), held_out)?
        .map(|me| me.excluding_audio(excluded_audio));
    analyze_sources_core(
        env,
        sources,
        &offsets,
        |i| !audio[i].is_empty(),
        |i, _| Ok(std::borrow::Cow::Borrowed(audio[i])),
        models,
        languages,
        setup,
        handling,
        me.as_ref(),
        |_, _, _, _| Ok(()),
    )
}

#[allow(clippy::too_many_arguments)]
fn analyze_sources_core<'a>(
    env: &crate::Env<'_>,
    sources: &[ManifestSource],
    offsets: &[i64],
    in_range: impl Fn(usize) -> bool,
    mut get_track: impl FnMut(usize, &ManifestSource) -> Result<std::borrow::Cow<'a, [f32]>>,
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    setup: Option<broscribe_dsp::Setup>,
    handling: Option<broscribe_dsp::EchoHandling>,
    me: Option<&MeEvidence>,
    mut on_track: impl FnMut(usize, &[f32], &Analysis, &ModelSet) -> Result<()>,
) -> Result<Analysis> {
    let mut out = empty();
    // Pair before clipping. A lone visible side retains its silent partner
    // for the common DSP timeline. Skip a pair entirely outside the excerpt.
    let pair = mic_system_pair(sources.iter().map(|s| s.role))
        .filter(|&(mic, system)| in_range(mic) || in_range(system));
    env.recognition(Recognition::Tracks(sources.len()));
    if let Some((mic, system)) = pair {
        let mic_samples = get_track(mic, &sources[mic])?;
        let sys_samples = get_track(system, &sources[system])?;
        let pair_duration = [
            (mic_samples.len() as f64 / f64::from(TARGET_RATE) + sources[mic].offset_s).max(0.0),
            (sys_samples.len() as f64 / f64::from(TARGET_RATE) + sources[system].offset_s).max(0.0),
        ]
        .into_iter()
        .fold(0.0, f64::max);
        let pair_languages = clamp_languages(languages, pair_duration);
        out = analyze_mic_system_pair(
            env,
            sources,
            offsets,
            mic,
            &mic_samples,
            system,
            &sys_samples,
            models,
            &pair_languages,
            setup,
            handling,
            me,
        )?;
        on_track(mic, &mic_samples, &out, models)?;
        on_track(system, &sys_samples, &out, models)?;
    }
    for (i, source) in sources.iter().enumerate() {
        if !in_range(i) || pair.is_some_and(|(mic, system)| i == mic || i == system) {
            continue;
        }
        let samples = get_track(i, source)?;
        let track_duration =
            (samples.len() as f64 / f64::from(TARGET_RATE) + source.offset_s).max(0.0);
        let track_languages = clamp_languages(languages, track_duration);
        analyze_independent_track(
            i,
            source,
            offsets[i],
            &samples,
            models,
            &track_languages,
            &mut out,
            env.progress,
        )?;
        on_track(i, &samples, &out, models)?;
    }
    Ok(out)
}

fn clamp_languages(languages: &[LanguageSpan], duration_s: f64) -> Vec<LanguageSpan> {
    languages
        .iter()
        .map(|l| LanguageSpan {
            lang: l.lang.clone(),
            from_s: l.from_s,
            to_s: l.to_s.min(duration_s),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn analyze_mic_system_pair(
    env: &crate::Env<'_>,
    sources: &[ManifestSource],
    offsets: &[i64],
    mic: usize,
    mic_samples: &[f32],
    system: usize,
    sys_samples: &[f32],
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    setup: Option<broscribe_dsp::Setup>,
    handling: Option<broscribe_dsp::EchoHandling>,
    me: Option<&MeEvidence>,
) -> Result<Analysis> {
    // Integer placement: the padded timeline always holds every
    // visible frame, whatever the rounding of either offset.
    let span = |offset: i64, samples: &[f32]| {
        let (skip, start) = placement(offset, samples.len());
        (skip, start, start + (samples.len() - skip))
    };
    let frame_count = span(offsets[mic], mic_samples)
        .2
        .max(span(offsets[system], sys_samples).2);
    fn align_track<'a>(
        offset: i64,
        samples: &'a [f32],
        frame_count: usize,
    ) -> std::borrow::Cow<'a, [f32]> {
        let (skip, start) = placement(offset, samples.len());
        let end = start + (samples.len() - skip);
        let visible = &samples[skip..];
        if start == 0 && visible.len() == frame_count {
            return std::borrow::Cow::Borrowed(visible);
        }
        let mut padded = vec![0.0; frame_count];
        padded[start..end].copy_from_slice(visible);
        std::borrow::Cow::Owned(padded)
    }
    let me = me.ok_or_else(|| {
        Error::Internal("a mic + system pair is analyzed against Me's evidence".into())
    })?;
    let (mut analysis, echo) = crate::record::analyze_tracks_with(
        env,
        &align_track(offsets[mic], mic_samples, frame_count),
        &align_track(offsets[system], sys_samples, frame_count),
        TARGET_RATE,
        setup.unwrap_or_else(|| broscribe_dsp::SetupRules::builtin().fallback),
        handling,
        models,
        languages,
        me,
    )?;
    analysis.echo_report = Some(crate::record::echo_report_json(&echo)?);
    // Padding establishes a common DSP timeline, not extra source audio.
    // Constrain even ASR hallucinations in padding to the original support.
    let collect_timing = models.asr.retain_word_timing_provenance();
    for (track, i, samples) in [("mic", mic, mic_samples), ("system", system, sys_samples)] {
        let from = sources[i].offset_s.max(0.0);
        let to = (sources[i].offset_s + samples.len() as f64 / f64::from(TARGET_RATE)).max(0.0);
        for segment in analysis.segments.iter_mut().filter(|s| s.track == track) {
            segment.start = segment.start.max(from);
            segment.end = segment.end.min(to);
            for [start, end] in &mut segment.speech_overlap {
                *start = start.max(from);
                *end = end.min(to);
            }
            segment.speech_overlap.retain(|[start, end]| end > start);
            let original_words = segment.words.len();
            for (index, word) in segment.words.iter_mut().enumerate() {
                // Ignore f32 rounding of token starts and durations when
                // classifying a boundary. Always clip the actual timestamp.
                if collect_timing && (from - word.start > 8e-6 || word.end - to > 8e-6) {
                    let flags = analysis
                        .inferred_times
                        .entry(segment.id)
                        .or_insert_with(|| vec![false; original_words]);
                    flags[index] = true;
                }
                word.start = word.start.max(from);
                word.end = word.end.min(to);
            }
            let flags = analysis.inferred_times.get_mut(&segment.id);
            retain_words(segment, flags, |w| w.end > w.start);
            if segment.words.len() != original_words {
                segment.text.clear();
                for (i, word) in segment.words.iter().enumerate() {
                    if i > 0 {
                        segment.text.push(' ');
                    }
                    segment.text.push_str(&word.text);
                }
                if segment.words.is_empty() {
                    segment.end = segment.start;
                }
            }
        }
        let speakers = &analysis.speakers;
        for turn in analysis.diar_segments.iter_mut().filter(|t| {
            speakers
                .iter()
                .any(|s| s.id == t.speaker && s.track == track)
        }) {
            turn.start = turn.start.max(from);
            turn.end = turn.end.min(to);
        }
        for speaker in analysis.speakers.iter_mut().filter(|s| s.track == track) {
            for [start, end] in &mut speaker.clean_speech {
                *start = start.max(from);
                *end = end.min(to);
            }
            speaker.clean_speech.retain(|[start, end]| end > start);
            if let Some(centroid) = &mut speaker.centroid {
                for range in &mut centroid.ranges {
                    range[0] = range[0].max(from as f32);
                    range[1] = range[1].min(to as f32);
                }
                centroid.ranges.retain(|r| r[1] > r[0]);
            }
        }
    }
    analysis.segments.retain(|s| {
        let keep = s.end > s.start;
        if !keep {
            analysis.inferred_times.remove(&s.id);
        }
        keep
    });
    analysis.diar_segments.retain(|t| t.end > t.start);
    for speaker in &mut analysis.speakers {
        let diar_talk: f64 = analysis
            .diar_segments
            .iter()
            .filter(|t| t.speaker == speaker.id)
            .map(|t| t.end - t.start)
            .sum();
        let segment_talk: f64 = analysis
            .segments
            .iter()
            .filter(|s| s.speaker == Some(speaker.id))
            .map(|s| s.end - s.start)
            .sum();
        speaker.talk_s = diar_talk.max(segment_talk);
    }
    analysis.speakers.retain(|s| s.talk_s > 0.0);
    for speaker in &mut analysis.speakers {
        speaker.track = format!("t{}", if speaker.track == "mic" { mic } else { system });
    }
    for segment in &mut analysis.segments {
        segment.track = format!("t{}", if segment.track == "mic" { mic } else { system });
    }
    Ok(analysis)
}

#[allow(clippy::too_many_arguments)]
fn analyze_independent_track(
    i: usize,
    source: &ManifestSource,
    offset_frames: i64,
    samples: &[f32],
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    out: &mut Analysis,
    progress: Option<&dyn ProgressSink>,
) -> Result<()> {
    let offset = source.offset_s.max(0.0);
    let (skip, _) = placement(offset_frames, samples.len());
    let visible = &samples[skip..];
    let local_languages: Vec<_> = languages
        .iter()
        .map(|l| LanguageSpan {
            lang: l.lang.clone(),
            from_s: l.from_s - offset,
            to_s: l.to_s - offset,
        })
        .collect();
    let analysis = if source.role == TrackRole::Participant {
        single_person(visible, models, &local_languages, progress)?
    } else {
        analyze::analyze_with_languages(
            visible,
            models,
            AnalyzeOptions::default(),
            &local_languages,
            progress,
        )?
    };
    append(out, analysis, &format!("t{i}"), offset)
}

/// One decoded 16 kHz mono track spilled to a private anonymous temporary file
/// (mode `0o600` on Unix, verified unlinked via `nlink() == 0` before any PCM
/// bytes are written; `FILE_FLAG_DELETE_ON_CLOSE` on Windows, which stays
/// visible in the job directory while the handle is open) so Copy/Move
/// multi-track imports keep O(1) track in RAM while streaming exact `f32` PCM
/// to the multi-track encoder.
pub(crate) struct StagedTrackPcm {
    file: std::fs::File,
    len: usize,
    energy_after_skip: f64,
}

impl StagedTrackPcm {
    pub(crate) fn write(dir: &std::path::Path, offset_s: f64, samples: &[f32]) -> Result<Self> {
        Self::write_with(dir, offset_s, samples, |d| {
            broscribe_core::fsutil::create_anonymous_private_file(d)
        })
    }

    fn write_with(
        dir: &std::path::Path,
        offset_s: f64,
        samples: &[f32],
        create_file: impl FnOnce(&std::path::Path) -> Result<std::fs::File>,
    ) -> Result<Self> {
        use std::io::{Seek as _, SeekFrom, Write as _};

        let offset = offset_frames(offset_s)?;
        let (skip, _) = placement(offset, samples.len());
        let energy_after_skip = samples[skip..]
            .iter()
            .map(|s| f64::from(*s).powi(2))
            .sum::<f64>();
        let mut file = create_file(dir)?;
        let mut chunk_bytes = Vec::with_capacity(16_384 * 4);
        for chunk in samples.chunks(16_384) {
            chunk_bytes.clear();
            for &s in chunk {
                chunk_bytes.extend_from_slice(&s.to_le_bytes());
            }
            file.write_all(&chunk_bytes)
                .map_err(|e| Error::io_at(dir, e))?;
        }
        file.seek(SeekFrom::Start(0))
            .map_err(|e| Error::io_at(dir, e))?;
        Ok(Self {
            file,
            len: samples.len(),
            energy_after_skip,
        })
    }

    /// Reads only the 16 kHz samples spanning track-local `[start_s, end_s)`
    /// via seek + read, matching [`crate::analyze::embed_ranges`]'s clamping
    /// without loading the entire track back into memory.
    pub(crate) fn read_range(&mut self, start_s: f64, end_s: f64) -> Result<Vec<f32>> {
        use std::io::{Read as _, Seek as _, SeekFrom};

        let rate = f64::from(TARGET_RATE);
        let duration = self.len as f64 / rate;
        let a = start_s.max(0.0).min(duration);
        let b = end_s.max(a).min(duration);
        let first = ((a * rate) as usize).min(self.len);
        let last = ((b * rate) as usize).min(self.len);
        let count = last.saturating_sub(first);
        if count == 0 {
            return Ok(Vec::new());
        }
        let byte_offset = (first as u64)
            .checked_mul(4)
            .ok_or_else(|| Error::Internal("staged PCM seek offset overflow".into()))?;
        let byte_len = count
            .checked_mul(4)
            .ok_or_else(|| Error::Internal("staged PCM read size overflow".into()))?;
        self.file
            .seek(SeekFrom::Start(byte_offset))
            .map_err(|e| Error::io("seeking staged track PCM", e))?;
        let mut raw = vec![0u8; byte_len];
        self.file
            .read_exact(&mut raw)
            .map_err(|e| Error::io("reading staged track PCM", e))?;
        let samples = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|&chunk| f32::from_le_bytes(chunk))
            .collect();
        Ok(samples)
    }
}

/// Streaming [`PcmSource`] reading aligned `f32` samples sequentially from a
/// [`StagedTrackPcm`] with a 64 KiB buffer instead of retaining the full track
/// in memory.
struct FileOffsetSource<'a> {
    reader: std::io::BufReader<&'a mut std::fs::File>,
    len: usize,
    offset: i64,
    frames: usize,
    pos: usize,
    file_pos: usize,
    byte_buf: Vec<u8>,
}

impl<'a> FileOffsetSource<'a> {
    fn new(staged: &'a mut StagedTrackPcm, offset: i64, frames: usize) -> Result<Self> {
        use std::io::{Seek as _, SeekFrom};
        staged
            .file
            .seek(SeekFrom::Start(0))
            .map_err(|e| Error::Decode(format!("rewinding staged track PCM: {e}")))?;
        Ok(Self {
            reader: std::io::BufReader::with_capacity(64 * 1024, &mut staged.file),
            len: staged.len,
            offset,
            frames,
            pos: 0,
            file_pos: 0,
            byte_buf: Vec::new(),
        })
    }
}

impl broscribe_platform::PcmSource for FileOffsetSource<'_> {
    fn read(&mut self, out: &mut [f32]) -> Result<usize> {
        use std::io::{Read as _, Seek as _, SeekFrom};

        let n = out.len().min(self.frames - self.pos);
        out[..n].fill(0.0);
        let first = (self.pos as i64 - self.offset).max(0) as usize;
        let end = ((self.pos + n) as i64 - self.offset).max(0) as usize;
        let end = end.min(self.len);
        if first < end {
            let count = end - first;
            if self.file_pos != first {
                self.reader
                    .seek(SeekFrom::Start((first as u64).saturating_mul(4)))
                    .map_err(|e| Error::Decode(format!("seeking staged track PCM: {e}")))?;
                self.file_pos = first;
            }
            let bytes = count * 4;
            self.byte_buf.resize(bytes, 0);
            self.reader
                .read_exact(&mut self.byte_buf)
                .map_err(|e| Error::Decode(format!("reading staged track PCM: {e}")))?;
            self.file_pos = end;
            let target = (first as i64 + self.offset - self.pos as i64) as usize;
            for (dst, raw) in out[target..target + count]
                .iter_mut()
                .zip(self.byte_buf.as_chunks::<4>().0)
            {
                *dst = f32::from_le_bytes(*raw);
            }
        }
        self.pos += n;
        Ok(n)
    }
}

/// What [`verify_encoded_tracks`] expects of an encoded file.
#[derive(Debug)]
pub(crate) struct EncodedSources {
    /// The encoder read every track to its end and reported it whole.
    complete: bool,
    /// Frames of every track.
    frames: usize,
    /// Mean-square level of each track.
    energies: Vec<f64>,
}

/// Encode independent aligned tracks from disk-staged PCM files (64 KiB RAM per
/// track). The caller verifies the file once its stage owns it.
pub(crate) fn encode_staged_sources(
    sources: &[ManifestSource],
    staged: &mut [StagedTrackPcm],
    encoder: &dyn broscribe_platform::AudioEncoder,
    out: &std::path::Path,
) -> Result<EncodedSources> {
    if sources.len() != staged.len() || sources.is_empty() {
        return Err(Error::InvalidInput(
            "source/audio track count differs".into(),
        ));
    }
    let offsets = sources
        .iter()
        .map(|s| offset_frames(s.offset_s))
        .collect::<Result<Vec<_>>>()?;
    let frames = offsets
        .iter()
        .zip(staged.iter())
        .map(|(&offset, s)| {
            let (skip, start) = placement(offset, s.len);
            start + (s.len - skip)
        })
        .max()
        .unwrap_or(0);
    let energies: Vec<f64> = staged
        .iter()
        .map(|s| s.energy_after_skip / frames.max(1) as f64)
        .collect();
    let mut streams: Vec<_> = offsets
        .iter()
        .zip(staged.iter_mut())
        .map(|(&offset, s)| FileOffsetSource::new(s, offset, frames))
        .collect::<Result<Vec<_>>>()?;
    let titles: Vec<_> = (0..sources.len()).map(|i| format!("t{i}")).collect();
    let mut tracks: Vec<_> = streams
        .iter_mut()
        .zip(&titles)
        .map(|(stream, title)| broscribe_platform::EncoderTrack {
            title,
            source: stream as &mut dyn broscribe_platform::PcmSource,
        })
        .collect();
    let encoded = encoder.encode(
        out,
        &broscribe_platform::EncodeSettings::speech(TARGET_RATE),
        &mut tracks,
    )?;
    Ok(EncodedSources {
        complete: encoded.len() == energies.len()
            && encoded.iter().all(|t| t.frames == frames as u64)
            && streams.iter().all(|s| s.pos == frames),
        frames,
        energies,
    })
}

/// Decodes every track of `out` and checks its length, level and track count.
pub(crate) fn verify_encoded_tracks(
    decoders: &DecoderChain,
    out: &std::path::Path,
    encoded: &EncodedSources,
) -> Result<()> {
    let frames = encoded.frames;
    if !encoded.complete {
        return Err(Error::Decode(
            "encoder did not consume every aligned track".into(),
        ));
    }
    for (i, &expected) in encoded.energies.iter().enumerate() {
        let mut decoded = Level::default();
        let info = decoders.decode_track(out, i, &mut decoded)?;
        if info.audio_tracks as usize != encoded.energies.len()
            || decoded.rate != TARGET_RATE
            || decoded.lost > 0
            || !broscribe_capture::finalize::decoded_length_ok(
                decoded.frames as u64,
                frames as u64,
                TARGET_RATE,
            )
        {
            return Err(Error::Decode(format!(
                "encoded track {i} failed track count/rate/length verification"
            )));
        }
        let actual = decoded.energy / decoded.frames.max(1) as f64;
        // Too quiet for a ratio: only "still quiet" is checked. A NaN or
        // infinite energy passes neither branch.
        let level_ok = if expected > 1e-9 {
            (10.0 * (actual / expected).log10()).abs() <= 3.0
        } else {
            actual <= 1e-6
        };
        if !expected.is_finite() || !level_ok {
            return Err(Error::Decode(format!(
                "encoded track {i} failed level verification"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{Fixture, conversation, models, write_wav};
    #[test]
    fn multitrack_participant_offsets_merge_without_speaker_collision() {
        let fixture = Fixture::new();
        let a = fixture.input.join("a.wav");
        let b = fixture.input.join("b.wav");
        write_wav(&a, TARGET_RATE, &conversation(&[(Some(0), 2.0)]));
        write_wav(&b, TARGET_RATE, &conversation(&[(Some(1), 2.0)]));
        let sources = vec![
            ManifestSource {
                path: a,
                audio_track_index: None,
                role: TrackRole::Participant,
                person_hint: None,
                offset_s: 0.0,
            },
            ManifestSource {
                path: b,
                audio_track_index: None,
                role: TrackRole::Participant,
                person_hint: None,
                offset_s: 3.0,
            },
        ];
        let result =
            analyze_sources_with_setup(&fixture.env(), &sources, &mut models(), &[], None, None)
                .unwrap();
        assert_eq!(result.speakers.len(), 2);
        assert!(
            result
                .segments
                .iter()
                .any(|s| s.track == "t0" && s.start < 1.0)
        );
        assert!(
            result
                .segments
                .iter()
                .any(|s| s.track == "t1" && s.start >= 3.0)
        );
        assert_ne!(result.speakers[0].id, result.speakers[1].id);
        assert_eq!(result.duration_s, 5.0);
    }
}

#[cfg(test)]
mod import_tests {
    use crate::{
        batch::{BatchOptions, import_manifest},
        manifest,
        testutil::{Fixture, models},
    };
    use broscribe_core::schema::{Assignment, Handling};
    use broscribe_platform::{
        AudioEncoder, EncodeSettings, EncodedTrack, EncoderTrack, MediaDecoder, MediaInfo, PcmSink,
        Result,
        encoder::{FakeEncodedDecoder, FakeEncoder, SliceSource},
    };
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};

    /// The first time, replaces each track's last frames with silence instead
    /// of reading them, and still reports whole tracks.
    struct StopsEarlyOnce(FakeEncoder);

    const FRAMES: usize = 4 * 16_000;

    impl AudioEncoder for StopsEarlyOnce {
        fn name(&self) -> &str {
            self.0.name()
        }
        fn extension(&self) -> &str {
            self.0.extension()
        }
        fn encode(
            &self,
            out: &std::path::Path,
            settings: &EncodeSettings,
            tracks: &mut [EncoderTrack<'_>],
        ) -> Result<Vec<EncodedTrack>> {
            let first = self.0.calls.lock().unwrap().is_empty();
            let read = if first { FRAMES - 100 } else { FRAMES };
            let mut heard = Vec::new();
            for track in tracks.iter_mut() {
                let mut pcm = vec![0.0; FRAMES];
                assert_eq!(track.source.read(&mut pcm[..read])?, read);
                heard.push(SliceSource::new(pcm));
            }
            let mut tracks: Vec<_> = heard
                .iter_mut()
                .map(|source| EncoderTrack { title: "t", source })
                .collect();
            self.0.encode(out, settings, &mut tracks)
        }
    }

    fn two_participants(fixture: &Fixture) -> manifest::Manifest {
        let a = fixture.wav("participant-a.wav", &[(Some(0), 4.0)]);
        let b = fixture.wav("participant-b.wav", &[(Some(1), 4.0)]);
        manifest::parse(
            &serde_json::json!({
                "format": manifest::FORMAT, "version": 2, "meetings": [{
                    "source_id": "synthetic-refused", "tracks": "per-participant", "sources": [
                        {"path": a, "role": "participant"},
                        {"path": b, "role": "participant"}
                    ]
                }]
            })
            .to_string(),
        )
        .unwrap()
    }

    /// Puts another program's file in place of the one it reads, and keeps
    /// its path.
    struct Swaps(Arc<Mutex<PathBuf>>);

    impl MediaDecoder for Swaps {
        fn name(&self) -> &str {
            "swaps"
        }
        fn probe(&self, path: &Path) -> Result<MediaInfo> {
            FakeEncodedDecoder.probe(path)
        }
        fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
            self.decode_track(path, 0, sink)
        }
        fn decode_track(&self, path: &Path, i: usize, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
            let info = FakeEncodedDecoder.decode_track(path, i, sink)?;
            let other = path.with_extension("other");
            std::fs::write(&other, b"synthetic replacement").unwrap();
            std::fs::rename(&other, path).unwrap();
            *self.0.lock().unwrap() = path.to_owned();
            Ok(info)
        }
    }

    #[test]
    fn a_refused_multitrack_copy_keeps_a_file_it_did_not_write() {
        let mut fixture = Fixture::new();
        let swapped = Arc::new(Mutex::new(PathBuf::new()));
        fixture.chain.0.push(Box::new(Swaps(swapped.clone())));
        let manifest = two_participants(&fixture);
        let options = BatchOptions {
            handling: Some(Handling::Copy),
            encoder: Arc::new(FakeEncoder::default()),
        };
        let summary = import_manifest(&fixture.env(), &mut models(), &manifest, &options).unwrap();
        assert_eq!(summary.failed.len(), 1);
        let kept = std::fs::read(&*swapped.lock().unwrap()).unwrap();
        assert_eq!(kept, b"synthetic replacement");
    }

    #[test]
    fn a_refused_multitrack_copy_leaves_nothing_behind_and_a_retry_succeeds() {
        let mut fixture = Fixture::new();
        fixture.chain.0.push(Box::new(FakeEncodedDecoder));
        let manifest = two_participants(&fixture);
        let options = BatchOptions {
            handling: Some(Handling::Copy),
            encoder: Arc::new(StopsEarlyOnce(FakeEncoder::default())),
        };
        let import =
            || import_manifest(&fixture.env(), &mut models(), &manifest, &options).unwrap();
        assert_eq!(import().failed.len(), 1);
        let mut folders = vec![fixture.lib.root().to_owned()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                assert!(!name.contains("audio."), "{}", path.display());
                if path.is_dir() {
                    folders.push(path);
                }
            }
        }
        let retried = import();
        assert!(retried.failed.is_empty(), "{:?}", retried.failed);
        assert_eq!(fixture.lib.list_meeting_dirs().unwrap().len(), 1);
    }

    #[test]
    fn multitrack_manifest_imports_one_aligned_meeting_for_copy_and_reference() {
        for handling in [Handling::Copy, Handling::Reference] {
            let mut fixture = Fixture::new();
            fixture.chain.0.push(Box::new(FakeEncodedDecoder));
            fixture.config.identity.insert(
                fixture.config.profile.speaker_embedding.clone(),
                broscribe_core::config::Thresholds {
                    auto_name: Some(0.8),
                    suggest: Some(0.6),
                    margin: Some(0.1),
                    merge: Some(0.95),
                    auto_merge: Some(0.95),
                },
            );
            let a = fixture.wav("participant-a.wav", &[(Some(0), 4.0)]);
            let b = fixture.wav("participant-b.wav", &[(Some(1), 4.0)]);
            let manifest=manifest::parse(&serde_json::json!({
                "format":manifest::FORMAT,"version":2,"meetings":[{
                    "source_id":"synthetic-multitrack","tracks":"per-participant","sources":[
                        {"path":a,"role":"participant","person_hint":{"name":"Alex Example"},"offset_s":0.0},
                        {"path":b,"role":"participant","person_hint":{"name":"Robin Example"},"offset_s":3.0}
                    ]
                }]
            }).to_string()).unwrap();
            assert!(manifest.issues.is_empty(), "{:?}", manifest.issues);
            let encoder = Arc::new(FakeEncoder::default());
            let options = BatchOptions {
                handling: Some(handling),
                encoder: encoder.clone(),
            };
            let result =
                import_manifest(&fixture.env(), &mut models(), &manifest, &options).unwrap();
            assert!(result.failed.is_empty(), "{:?}", result.failed);
            assert_eq!(result.resolved, 1);
            let dirs = fixture.lib.list_meeting_dirs().unwrap();
            assert_eq!(dirs.len(), 1);
            let meeting = fixture.lib.load_meeting_at(&dirs[0]).unwrap();
            assert_eq!(meeting.duration_s, 7.0);
            assert_eq!(meeting.tracks.len(), 2);
            assert!(
                meeting
                    .segments
                    .iter()
                    .any(|s| s.track == "t0" && s.start < 0.1)
            );
            assert!(
                meeting
                    .segments
                    .iter()
                    .any(|s| s.track == "t1" && s.start >= 3.0)
            );
            assert!(
                meeting
                    .speakers
                    .iter()
                    .all(|s| s.assignment == Assignment::Auto)
            );
            let sources = crate::audio::meeting_tracks(&meeting);
            assert_eq!(sources.len(), 2);
            if handling == Handling::Copy {
                assert!(meeting.recording.as_ref().unwrap().sources.is_empty());
                assert_eq!(sources[1].track_index, 1);
                assert_eq!(sources[1].offset_s, 0.0);
                let second = crate::audio::decode_meeting_track(
                    &fixture.lib,
                    &fixture.chain,
                    &meeting,
                    &sources[1],
                    &mut Default::default(),
                )
                .unwrap();
                assert!(second[..48000].iter().all(|s| *s == 0.0));
                assert!(second[48000..].iter().any(|s| s.abs() > 0.01));
            } else {
                assert_eq!(sources[1].offset_s, 3.0);
                assert!(encoder.calls.lock().unwrap().is_empty());
            }
            let second_speaker = meeting.speakers.iter().find(|s| s.track == "t1").unwrap();
            let confirmation = crate::confirm::confirmation_samples(
                &fixture.lib,
                &fixture.chain,
                models().embedder.as_ref(),
                &meeting.id,
                second_speaker.id,
            )
            .unwrap();
            assert!(!confirmation.is_empty());
            assert!(confirmation.iter().all(|s| s.start >= 3.0));
            let mixed = crate::audio::playback_mix(&fixture.lib, &fixture.chain, &meeting).unwrap();
            assert_eq!(mixed.len(), 112000);
            let rerun =
                import_manifest(&fixture.env(), &mut models(), &manifest, &options).unwrap();
            assert!(rerun.failed.is_empty(), "{:?}", rerun.failed);
            assert_eq!(fixture.lib.list_meeting_dirs().unwrap().len(), 1);
        }
    }
}

#[cfg(test)]
mod participant_tests {
    use super::*;
    use crate::testutil::{conversation, models};
    struct RejectDiarization;
    impl broscribe_models::Diarizer for RejectDiarization {
        fn diarize(&self, _: &[f32]) -> Result<Vec<broscribe_models::DiarSegment>> {
            Err(Error::Internal(
                "single-person track must not invoke diarization".into(),
            ))
        }
    }

    #[test]
    fn single_voice_context_cannot_turn_a_short_reply_into_voice_evidence() {
        use broscribe_models::{SpeechSegment, Vad};

        struct ShortReply;
        impl Vad for ShortReply {
            fn segments(&mut self, _: &[f32]) -> Result<Vec<SpeechSegment>> {
                panic!("recognition padding must not count towards voice evidence")
            }

            fn voice_segments(&mut self, _: &[f32]) -> Result<Vec<SpeechSegment>> {
                Ok(vec![SpeechSegment {
                    start_s: 0.5,
                    end_s: 1.125,
                }])
            }
        }

        let mut set = models();
        set.vad = Box::new(ShortReply);
        set.diarizer = Box::new(RejectDiarization);
        let audio = conversation(&[(None, 0.5), (Some(0), 0.625), (None, 0.5)]);
        let analysis = single_person(&audio, &mut set, &[], None).unwrap();
        assert_eq!(analysis.speakers[0].talk_s, 0.625);
        assert!(analysis.speakers[0].centroid.is_none());
        assert_eq!(analysis.diar_segments[0].start, 0.5);
        assert_eq!(analysis.diar_segments[0].end, 1.125);
        assert!(!analysis.segments.is_empty());
    }

    #[test]
    fn line_samples_require_diarization_on_participant_tracks() {
        let mut set = models();
        set.diarizer = Box::new(RejectDiarization);
        let audio = conversation(&[(Some(0), 1.5), (Some(1), 1.5)]);
        let analysis = single_person(&audio, &mut set, &[], None).unwrap();
        let [speaker] = analysis.speakers.as_slice() else {
            panic!("expected the VAD-only participant fallback");
        };
        assert_eq!(speaker.centroid.as_ref().unwrap().ranges.len(), 1);
        assert!(speaker.clean_speech.is_empty());
    }

    #[test]
    fn multitrack_participant_skips_diarization_unless_windows_contain_distinct_voices() {
        let mut single = models();
        single.diarizer = Box::new(RejectDiarization);
        let analysis =
            single_person(&conversation(&[(Some(0), 6.0)]), &mut single, &[], None).unwrap();
        assert_eq!(analysis.speakers.len(), 1);
        let analysis = single_person(
            &conversation(&[(Some(0), 4.0), (Some(1), 4.0)]),
            &mut models(),
            &[],
            None,
        )
        .unwrap();
        assert_eq!(analysis.speakers.len(), 2);
    }

    #[test]
    fn multitrack_single_person_caps_embeddings_and_catches_mid_track_voice_switch() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        struct CountingEmbedder {
            inner: Box<dyn broscribe_models::SpeakerEmbedder + Send>,
            calls: Arc<AtomicUsize>,
        }
        impl broscribe_models::SpeakerEmbedder for CountingEmbedder {
            fn model_id(&self) -> &str {
                self.inner.model_id()
            }
            fn dim(&self) -> usize {
                self.inner.dim()
            }
            fn embed(&self, samples: &[f32]) -> Result<Option<Vec<f32>>> {
                self.calls.fetch_add(1, SeqCst);
                self.inner.embed(samples)
            }
        }

        // 120 s of one voice => 40 three-second slices before capping.
        let long_single = conversation(&[(Some(0), 120.0)]);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut set = models();
        set.diarizer = Box::new(RejectDiarization);
        set.embedder = Box::new(CountingEmbedder {
            inner: set.embedder,
            calls: calls.clone(),
        });
        let analysis = single_person(&long_single, &mut set, &[], None).unwrap();
        assert_eq!(analysis.speakers.len(), 1);
        assert!(
            calls.load(SeqCst) <= 24,
            "single_person should cap sampled slices, got {} embed calls",
            calls.load(SeqCst)
        );
        let centroid = analysis.speakers[0].centroid.as_ref().unwrap();
        assert!(
            centroid.ranges.len() <= 24,
            "centroid ranges should be capped, got {}",
            centroid.ranges.len()
        );

        // Even subsampling still catches a distinct voice appearing mid-track.
        let switched = conversation(&[(Some(0), 60.0), (Some(1), 15.0), (Some(0), 60.0)]);
        let analysis = single_person(&switched, &mut models(), &[], None).unwrap();
        assert_eq!(analysis.speakers.len(), 2);
    }

    #[test]
    fn multitrack_single_person_falls_back_to_diarization_on_non_finite_embedding() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        struct SecondIsNanEmbedder {
            inner: Box<dyn broscribe_models::SpeakerEmbedder + Send>,
            calls: AtomicUsize,
        }
        impl broscribe_models::SpeakerEmbedder for SecondIsNanEmbedder {
            fn model_id(&self) -> &str {
                self.inner.model_id()
            }
            fn dim(&self) -> usize {
                self.inner.dim()
            }
            fn embed(&self, samples: &[f32]) -> Result<Option<Vec<f32>>> {
                if self.calls.fetch_add(1, SeqCst) == 1 {
                    let mut v = vec![0.0f32; self.inner.dim()];
                    v[0] = f32::NAN;
                    return Ok(Some(v));
                }
                self.inner.embed(samples)
            }
        }

        let mut set = models();
        set.diarizer = Box::new(RejectDiarization);
        set.embedder = Box::new(SecondIsNanEmbedder {
            inner: set.embedder,
            calls: AtomicUsize::new(0),
        });
        let err = single_person(&conversation(&[(Some(0), 6.0)]), &mut set, &[], None).unwrap_err();
        assert!(
            err.to_string().contains("diarization"),
            "non-finite embedding must trip conflict gate and invoke diarization: {err}"
        );
    }
    #[test]
    fn multitrack_negative_offset_discards_pre_meeting_speech() {
        let fixture = crate::testutil::Fixture::new();
        let path = fixture.wav("trimmed.wav", &[(Some(0), 4.0), (Some(1), 4.0)]);
        let source = ManifestSource {
            path,
            audio_track_index: None,
            role: TrackRole::Participant,
            person_hint: None,
            offset_s: -4.0,
        };
        let result =
            analyze_sources_with_setup(&fixture.env(), &[source], &mut models(), &[], None, None)
                .unwrap();
        assert_eq!(result.duration_s, 4.0);
        assert_eq!(result.speakers.len(), 1);
        assert!(
            result
                .segments
                .iter()
                .all(|s| s.start >= 0.0 && s.end <= 4.0)
        );
    }

    #[test]
    fn multitrack_huge_finite_offsets_are_invalid_input_without_allocation() {
        let fixture = crate::testutil::Fixture::new();
        let huge = [
            1e300,
            -1e300,
            f64::MAX,
            -f64::MAX,
            crate::manifest::MAX_SOURCE_OFFSET_S + 1.0,
            f64::NAN,
        ];
        let source = |role: TrackRole, offset_s: f64| ManifestSource {
            // Never read: the offset is rejected before decoding.
            path: fixture.input.join("missing.wav"),
            audio_track_index: None,
            role,
            person_hint: None,
            offset_s,
        };
        let short = conversation(&[(Some(0), 1.0)]);
        for offset in huge {
            let participant = [source(TrackRole::Participant, offset)];
            let err = analyze_sources_with_setup(
                &fixture.env(),
                &participant,
                &mut models(),
                &[],
                None,
                None,
            )
            .unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{offset}: {err}");
            // The mic + system pair once padded a timeline of this length.
            let pair = [
                source(TrackRole::Mic, 0.0),
                source(TrackRole::System, offset),
            ];
            let err = analyze_decoded(
                &fixture.env(),
                &pair,
                &[short.as_slice(), short.as_slice()],
                &mut models(),
                &[],
                None,
                None,
                &[],
                Some(&[]),
            )
            .unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{offset}: {err}");
            let err = StagedTrackPcm::write(fixture.input.as_path(), offset, &short)
                .err()
                .expect("invalid offset must fail before staging");
            assert_eq!(err.code(), "invalid_input", "{offset}: {err}");
            let mut staged = vec![
                StagedTrackPcm::write(fixture.input.as_path(), 0.0, &short).unwrap(),
                StagedTrackPcm::write(fixture.input.as_path(), 0.0, &short).unwrap(),
            ];
            let encoder = broscribe_platform::encoder::FakeEncoder::default();
            let err = encode_staged_sources(
                &pair,
                &mut staged,
                &encoder,
                &fixture.input.join("never.m4a"),
            )
            .unwrap_err();
            assert_eq!(err.code(), "invalid_input", "{offset}: {err}");
            assert!(encoder.calls.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn multitrack_offsets_within_the_limit_keep_exact_frame_alignment() {
        let max = crate::manifest::MAX_SOURCE_OFFSET_S;
        assert_eq!(
            offset_frames(max).unwrap(),
            (max * f64::from(TARGET_RATE)) as i64
        );
        assert_eq!(
            offset_frames(-max).unwrap(),
            -((max * f64::from(TARGET_RATE)) as i64)
        );
        assert_eq!(offset_frames(0.5).unwrap(), 8_000);
        assert_eq!(offset_frames(-0.25).unwrap(), -4_000);
        // (skip, start): trimmed before time zero, or placed after it.
        assert_eq!(placement(0, 3), (0, 0));
        assert_eq!(placement(-2, 3), (2, 0));
        assert_eq!(placement(-5, 3), (3, 0));
        assert_eq!(placement(7, 3), (0, 7));
    }
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use crate::testutil::{Fixture, conversation, models};

    #[test]
    fn mic_system_sources_reuse_recording_analysis_with_offsets_and_track_mapping() {
        let fixture = Fixture::new();
        let mic = fixture.wav("mic.wav", &[(Some(0), 3.0)]);
        let system = fixture.wav("system.wav", &[(Some(1), 4.0)]);
        let sources = [
            ManifestSource {
                path: system,
                audio_track_index: None,
                role: TrackRole::System,
                person_hint: None,
                offset_s: 0.0,
            },
            ManifestSource {
                path: mic,
                audio_track_index: None,
                role: TrackRole::Mic,
                person_hint: None,
                offset_s: 1.0,
            },
        ];
        let mut mic = vec![0.0; 16000];
        mic.extend(conversation(&[(Some(0), 3.0)]));
        // Decode the quantized synthetic PCM, exactly as the import does.
        mic[16000..].copy_from_slice(&decode_source(&fixture.chain, &sources[1]).unwrap());
        let system = decode_source(&fixture.chain, &sources[0]).unwrap();
        for setup in [
            broscribe_dsp::Setup::Headphones,
            broscribe_dsp::Setup::SpeakersMic,
            broscribe_dsp::Setup::HybridRoom,
        ] {
            let (mut expected, _) = crate::record::analyze_tracks(
                &fixture.env(),
                &mic,
                &system,
                TARGET_RATE,
                setup,
                None,
                &mut models(),
                &[],
                &[],
            )
            .unwrap();
            for speaker in &mut expected.speakers {
                speaker.track = if speaker.track == "mic" { "t1" } else { "t0" }.into();
            }
            for segment in &mut expected.segments {
                segment.track = if segment.track == "mic" { "t1" } else { "t0" }.into();
            }
            let result = analyze_sources_with_setup(
                &fixture.env(),
                &sources,
                &mut models(),
                &[],
                Some(setup),
                None,
            )
            .unwrap();
            assert_eq!(result.speakers.len(), expected.speakers.len());
            for (actual, expected) in result.speakers.iter().zip(&expected.speakers) {
                assert_eq!(
                    (
                        actual.id,
                        &actual.track,
                        actual.assignment,
                        &actual.person_id
                    ),
                    (
                        expected.id,
                        &expected.track,
                        expected.assignment,
                        &expected.person_id
                    )
                );
                assert_eq!(
                    actual.centroid.as_ref().map(|c| &c.vector_b64),
                    expected.centroid.as_ref().map(|c| &c.vector_b64)
                );
            }
            assert!(
                result
                    .segments
                    .iter()
                    .filter(|s| s.track == "t1")
                    .all(|s| s.start >= 1.0
                        && s.end <= 4.0
                        && s.words.iter().all(|w| w.start >= 1.0 && w.end <= 4.0))
            );
            // Independent mic speech survives the production analysis of the
            // padded pair itself, then the routing onto track t1.
            assert!(
                expected.segments.iter().any(|s| s.track == "t1"),
                "{setup:?}: analyze_tracks lost the independent mic speech: {:?}",
                expected.segments
            );
            assert!(
                result.segments.iter().any(|s| s.track == "t1"),
                "{setup:?}: routing lost the mic speech: {:?}",
                result.segments
            );
        }
    }

    #[test]
    fn v1_per_participant_container_import_expands_all_audio_tracks() {
        use crate::batch::{BatchOptions, import_manifest};
        let mut fixture = Fixture::new();
        fixture
            .chain
            .0
            .insert(0, Box::new(broscribe_platform::encoder::FakeEncodedDecoder));
        let file = fixture.input.join("participants.m4a");
        std::fs::write(&file, serde_json::to_vec(&serde_json::json!({
            "sample_rate":16000,
            "tracks":[{"samples":conversation(&[(Some(0), 3.0)])},{"samples":conversation(&[(Some(1), 4.0)])}]
        })).unwrap()).unwrap();
        let manifest = crate::manifest::parse(
            &serde_json::json!({
                "format":crate::manifest::FORMAT,"version":1,
                "meetings":[{"audio_path":file,"tracks":"per-participant"}]
            })
            .to_string(),
        )
        .unwrap();
        assert!(manifest.issues.is_empty());
        let summary = import_manifest(
            &fixture.env(),
            &mut models(),
            &manifest,
            &BatchOptions {
                handling: Some(broscribe_core::schema::Handling::Reference),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(summary.failed.is_empty(), "{:?}", summary.failed);
        let meeting = fixture
            .lib
            .load_meeting_at(&fixture.lib.list_meeting_dirs().unwrap()[0])
            .unwrap();
        assert_eq!(meeting.tracks.len(), 2);
        assert!(
            meeting
                .tracks
                .iter()
                .all(|t| t.role == TrackRole::Participant)
        );
        assert!(meeting.segments.iter().any(|s| s.track == "t0"));
        assert!(meeting.segments.iter().any(|s| s.track == "t1"));
        assert_eq!(meeting.recording.unwrap().sources[1].track_index, 1);
    }

    #[test]
    fn file_offset_source_matches_in_memory_offset_source() {
        use broscribe_platform::PcmSource as _;

        let dir = tempfile::tempdir().unwrap();
        let samples: Vec<f32> = (0..10_000).map(|i| ((i as f32) * 0.013).sin()).collect();
        // Fixture offsets in 16 kHz frames, independent of the reader's interval math.
        for (offset_s, skip, start) in [(-0.25, 4_000, 0), (0.0, 0, 0), (0.15, 0, 2_400)] {
            let offset = offset_frames(offset_s).unwrap();
            assert_eq!(placement(offset, samples.len()), (skip, start));
            let mut expected = vec![0.0; start];
            expected.extend_from_slice(&samples[skip..]);
            expected.resize(expected.len() + 500, 0.0);
            let mut staged = StagedTrackPcm::write(dir.path(), offset_s, &samples).unwrap();
            for chunk_size in [17, 1024, 4096] {
                let mut disk = FileOffsetSource::new(&mut staged, offset, expected.len()).unwrap();
                let mut buf = vec![0.0; chunk_size];
                for chunk in expected.chunks(chunk_size) {
                    let n = disk.read(&mut buf).unwrap();
                    assert_eq!(n, chunk.len());
                    assert_eq!(
                        &buf[..n],
                        chunk,
                        "offset {offset_s}, chunk size {chunk_size}"
                    );
                }
                assert_eq!(disk.read(&mut buf).unwrap(), 0);
            }
        }
    }

    #[test]
    fn staged_track_pcm_leaves_no_visible_file_and_writes_no_audio_on_staging_error() {
        let samples = conversation(&[(Some(0), 1.0)]);

        // Unlink/creation failure must fail before writing any audio bytes.
        let fail_dir = tempfile::tempdir().unwrap();
        let err = StagedTrackPcm::write_with(fail_dir.path(), 0.0, &samples, |d| {
            Err(Error::io_at(
                d,
                std::io::Error::new(std::io::ErrorKind::PermissionDenied, "unlink denied"),
            ))
        })
        .err()
        .expect("staging error must propagate");
        assert_eq!(err.code(), "io");
        assert_eq!(std::fs::read_dir(fail_dir.path()).unwrap().count(), 0);

        #[cfg(unix)]
        {
            let dir = tempfile::tempdir().unwrap();
            let staged = StagedTrackPcm::write(dir.path(), 0.0, &samples).unwrap();
            assert_eq!(
                std::fs::read_dir(dir.path()).unwrap().count(),
                0,
                "staged PCM must be unlinked before any samples are written"
            );
            drop(staged);
        }
    }

    #[test]
    fn multitrack_streaming_preflight_validates_selected_track_and_deduplicates_probes() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

        struct MultiTrackDecoder {
            tracks: Vec<Option<Vec<f32>>>,
            probe_calls: Arc<AtomicUsize>,
            decode_calls: Arc<AtomicUsize>,
        }
        impl broscribe_platform::MediaDecoder for MultiTrackDecoder {
            fn name(&self) -> &str {
                "multi-test"
            }
            fn probe(&self, path: &std::path::Path) -> Result<broscribe_platform::MediaInfo> {
                self.probe_track(path, 0)
            }
            fn probe_track(
                &self,
                path: &std::path::Path,
                index: usize,
            ) -> Result<broscribe_platform::MediaInfo> {
                self.probe_calls.fetch_add(1, SeqCst);
                let Some(Some(samples)) = self.tracks.get(index) else {
                    return Err(Error::Decode(format!(
                        "{}: stream {index} unusable",
                        path.display()
                    )));
                };
                Ok(broscribe_platform::MediaInfo {
                    sample_rate: TARGET_RATE,
                    channels: 1,
                    duration_s: Some(samples.len() as f64 / f64::from(TARGET_RATE)),
                    audio_tracks: self.tracks.len() as u32,
                    tracks: self
                        .tracks
                        .iter()
                        .enumerate()
                        .map(|(idx, t)| broscribe_platform::TrackInfo {
                            index: idx,
                            channels: if t.is_some() { 1 } else { 0 },
                            sample_rate: if t.is_some() { TARGET_RATE } else { 0 },
                            ..Default::default()
                        })
                        .collect(),
                    container: "test".into(),
                    created_at: None,
                })
            }
            fn decode(
                &self,
                path: &std::path::Path,
                sink: &mut dyn PcmSink,
            ) -> Result<broscribe_platform::MediaInfo> {
                self.decode_track(path, 0, sink)
            }
            fn decode_track(
                &self,
                path: &std::path::Path,
                index: usize,
                sink: &mut dyn PcmSink,
            ) -> Result<broscribe_platform::MediaInfo> {
                self.decode_calls.fetch_add(1, SeqCst);
                let info = self.probe_track(path, index)?;
                let samples = self.tracks[index].as_ref().unwrap();
                sink.format(TARGET_RATE)?;
                sink.samples(samples)?;
                Ok(info)
            }
        }

        let mut fixture = Fixture::new();
        let path = fixture.input.join("broken-track0.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let mk_source = |idx: usize| ManifestSource {
            path: path.clone(),
            audio_track_index: Some(idx),
            role: TrackRole::Participant,
            person_hint: None,
            offset_s: 0.0,
        };
        let run = |fixture: &mut Fixture,
                   tracks: Vec<Option<Vec<f32>>>,
                   indices: &[usize]|
         -> (Result<Analysis>, usize, usize) {
            let probe_calls = Arc::new(AtomicUsize::new(0));
            let decode_calls = Arc::new(AtomicUsize::new(0));
            fixture.chain = DecoderChain::new(vec![Box::new(MultiTrackDecoder {
                tracks,
                probe_calls: probe_calls.clone(),
                decode_calls: decode_calls.clone(),
            })]);
            let sources: Vec<_> = indices.iter().map(|&i| mk_source(i)).collect();
            let res = analyze_sources_streaming(
                &fixture.env(),
                &sources,
                &mut models(),
                &[],
                None,
                None,
                None,
                |_, source| decode_source(&fixture.chain, source),
                |_, _, _, _| Ok(()),
            );
            (res, probe_calls.load(SeqCst), decode_calls.load(SeqCst))
        };

        // 1. Unusable track 0 with valid selected track 1 must succeed.
        let (res, _, decodes) = run(
            &mut fixture,
            vec![None, Some(conversation(&[(Some(0), 2.0)]))],
            &[1],
        );
        assert_eq!(res.unwrap().speakers.len(), 1);
        assert_eq!(decodes, 1);

        // 2. Duplicate (path, track) sources deduplicate preflight probes, while
        // distinct tracks each validate through probe_track (2 preflight + 3 decode).
        let (res, probes, decodes) = run(
            &mut fixture,
            vec![
                Some(conversation(&[(Some(0), 2.0)])),
                Some(conversation(&[(Some(1), 2.0)])),
            ],
            &[0, 0, 1],
        );
        res.unwrap();
        assert_eq!((probes, decodes), (5, 3));

        // 3. Unusable second track and out-of-range track both fail fast before any decode.
        for (tracks, bad_index) in [
            (vec![Some(conversation(&[(Some(0), 2.0)])), None], 1usize),
            (vec![Some(conversation(&[(Some(0), 2.0)]))], 5usize),
        ] {
            let (res, _, decodes) = run(&mut fixture, tracks, &[0, bad_index]);
            assert_eq!(res.unwrap_err().code(), "decode");
            assert_eq!(
                decodes, 0,
                "invalid later track {bad_index} must fail preflight before decoding earlier tracks"
            );
        }
    }

    #[test]
    fn encoded_track_verification_rejects_extra_tracks_and_invalid_levels() {
        use broscribe_platform::{MediaDecoder, encoder::FakeEncodedDecoder, fakes::FakeDecoder};

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("audio.json");
        let frames = 16_000;
        // Verifies what `decoder` reads as one track of `expected` energy.
        let verify = |decoder: Box<dyn MediaDecoder>, expected: f64| {
            let encoded = EncodedSources {
                complete: true,
                frames,
                energies: vec![expected],
            };
            verify_encoded_tracks(&DecoderChain::new(vec![decoder]), &out, &encoded)
        };
        let track = |samples| Box::new(FakeDecoder::new("t", TARGET_RATE, samples));

        verify(track(vec![0.1; frames]), 0.01).unwrap();
        verify(track(vec![0.0; frames]), 0.0).unwrap();
        verify(track(vec![1e-5; frames]), 1e-10).unwrap();

        // A loud substitute for a very quiet track.
        verify(track(vec![0.5; frames]), 1e-10).unwrap_err();
        // One invalid sample, decoded or in the source.
        let mut invalid = vec![0.1; frames];
        invalid[7] = f32::NAN;
        verify(track(invalid), 0.01).unwrap_err();
        verify(track(vec![0.0; frames]), f64::NAN).unwrap_err();
        // Silence in place of audio the decoder could not read.
        let lossy = FakeDecoder::new("t", TARGET_RATE, vec![0.1; frames]).losing(1);
        verify(Box::new(lossy), 0.01).unwrap_err();
        // A second track nobody asked for.
        let samples = vec![0.1f32; frames];
        let doc = serde_json::json!({
            "sample_rate": TARGET_RATE,
            "tracks": [{ "samples": samples }, { "samples": samples }],
        });
        std::fs::write(&out, doc.to_string()).unwrap();
        verify(Box::new(FakeEncodedDecoder), 0.01).unwrap_err();
    }

    #[test]
    fn staged_track_pcm_read_range_matches_direct_slicing_and_clamps() {
        let dir = tempfile::tempdir().unwrap();
        let samples: Vec<f32> = (0..32_000).map(|i| (i as f32 * 0.001).sin()).collect();
        let mut staged = StagedTrackPcm::write(dir.path(), 0.0, &samples).unwrap();
        assert_eq!(
            staged.read_range(0.5, 1.25).unwrap(),
            samples[8_000..20_000].to_vec()
        );
        assert_eq!(
            staged.read_range(-1.0, 0.25).unwrap(),
            samples[0..4_000].to_vec()
        );
        assert_eq!(
            staged.read_range(1.75, 5.0).unwrap(),
            samples[28_000..32_000].to_vec()
        );
        assert!(staged.read_range(1.5, 1.0).unwrap().is_empty());
        assert!(staged.read_range(3.0, 4.0).unwrap().is_empty());
    }
}
