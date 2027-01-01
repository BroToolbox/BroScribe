//! Lossless two-track recording jobs. Inference and encoding run outside the
//! library lock; only a verified, committed final recording releases its journal.
use crate::finish::{KnownMeetings, Suspicion};
use crate::{
    Env, Recognition,
    analyze::{self, Analysis, AnalyzeOptions},
    audio::{TARGET_RATE, file_sha256},
    multitrack,
};
use broscribe_capture::{
    finalize,
    journal::{self, Cutoff, SessionState, Track as CaptureTrack},
    timeline::{Timeline, TimelineOptions},
};
use broscribe_core::intervals::IntervalIndex;
use broscribe_core::queue::{JobState, LeaseHandle, Queue};
use broscribe_core::schema::{
    self, Assignment, Bookmark, Handling, LanguageSpan, Meeting, Note, ProcessingStatus, Source,
    Track, TrackRole,
};
use broscribe_core::{Error, Library, MeetingId, Result, SpeakerId};
use broscribe_core::{cleanup, fold, index::Index, ops};
use broscribe_dsp::{
    DuplicateConfig, EchoConfig, EchoHandling, EchoReport, MicDecision, MicSegment, Setup,
    SystemSegment,
};
use broscribe_models::ModelSet;
use broscribe_platform::{AudioEncoder, CalendarAuthority};
use broscribe_readers::alignment::Candidate;
use broscribe_readers::evidence::{merged_into_self, reader_match};

/// The daemon/worker boundary uses the canonical, ML-independent IPC schema.
pub use broscribe_ipc::RecordJobInput as RecordInput;

/// The Me evidence one analysis uses: the self person and their confirmed
/// voiceprints of the embedding model (minus samples of `held_out`
/// meetings). It is snapshot before the analysis, and a publication checks
/// under the library lock that nothing it relied on was revoked since
/// ([`Self::still_current`]): a voice or person forgotten while inference or
/// encoding ran never comes back through the Me naming, the mic centroid, the
/// weak samples that naming teaches, or mic speech dropped as echo of a voice
/// verified against it. Such a pass is analysed again instead.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MeEvidence {
    model: String,
    held_out: Vec<MeetingId>,
    source_meeting: Option<MeetingId>,
    person: Option<broscribe_core::PersonId>,
    prints: Vec<schema::Voiceprint>,
}

impl MeEvidence {
    /// The self person and their confirmed prints of `model` as stored now.
    pub(crate) fn load(
        lib: &broscribe_core::Library,
        model: &str,
        held_out: &[MeetingId],
    ) -> Result<Self> {
        let person = lib
            .list_people()?
            .into_iter()
            .find(|p| p.is_self)
            .map(|p| p.id);
        let mut prints = Vec::new();
        if let Some(id) = &person {
            let saved = lib.load_voiceprints(id)?;
            // A misplaced file must neither verify Me nor suppress mic speech as echo.
            if ops::validate_voiceprints_owner(id, &saved).is_ok() {
                prints = saved.embeddings;
            }
        }
        prints.retain(|v| {
            v.model == model
                && v.strength == schema::Strength::Confirmed
                && v.source
                    .meeting_id
                    .as_ref()
                    .is_none_or(|id| !held_out.contains(id))
        });
        Ok(Self {
            model: model.to_owned(),
            held_out: held_out.to_vec(),
            source_meeting: None,
            person,
            prints,
        })
    }

    /// Only for fresh benchmark analysis. Standalone enrollments can
    /// have a recording hash without a source meeting.
    /// Without component hashes no enrollment is safe to use.
    pub(crate) fn excluding_audio(mut self, hashes: Option<&[String]>) -> Self {
        self.prints.retain(|p| {
            hashes.is_some_and(|excluded| {
                p.source
                    .sha256
                    .as_ref()
                    .is_none_or(|h| !excluded.contains(h))
            })
        });
        self
    }

    /// Line and reader samples cannot verify Me where they were recorded.
    pub(crate) fn for_meeting(mut self, meeting: &MeetingId) -> Self {
        self.prints.retain(|print| {
            print.source.meeting_id.as_ref() != Some(meeting)
                || !print.source.exclude_from_own_meeting()
        });
        self.source_meeting = Some(meeting.clone());
        self
    }

    /// Whether the self person is still the same one and every print this
    /// evidence holds is still stored, unchanged. Prints added since only
    /// add to what was known, so they keep the evidence current.
    pub(crate) fn still_current(&self, lib: &broscribe_core::Library) -> Result<bool> {
        let mut now = Self::load(lib, &self.model, &self.held_out)?;
        if let Some(meeting) = &self.source_meeting {
            now = now.for_meeting(meeting);
        }
        Ok(now.person == self.person && self.prints.iter().all(|p| now.prints.contains(p)))
    }
}

/// Analyze already aligned common-rate tracks. No disk mutation or library lock.
/// Me's confirmed voiceprints derived from a `held_out` meeting are ignored,
/// so a benchmark never verifies Me with samples of the audio it evaluates;
/// production passes `&[]`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)] // Mirrors `analyze_tracks_with`.
pub(crate) fn analyze_tracks(
    env: &Env<'_>,
    mic: &[f32],
    system: &[f32],
    rate: u32,
    setup: Setup,
    handling: Option<EchoHandling>,
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    held_out: &[MeetingId],
) -> Result<(Analysis, EchoReport)> {
    let me = MeEvidence::load(env.lib, models.embedder.model_id(), held_out)?;
    analyze_tracks_with(
        env, mic, system, rate, setup, handling, models, languages, &me,
    )
}

/// `processing.echo_report` as `meeting.json` stores it.
pub(crate) fn echo_report_json(echo: &EchoReport) -> Result<serde_json::Value> {
    serde_json::to_value(echo).map_err(|e| Error::Internal(format!("serialize echo report: {e}")))
}

/// Analyzes already aligned common-rate tracks. No disk mutation or library lock.
/// `me` is the evidence the caller snapshot before the analysis, so its
/// publication can check it ([`MeEvidence::still_current`]).
#[allow(clippy::too_many_arguments)] // Explicit track inputs keep the analysis boundary allocation-free.
pub(crate) fn analyze_tracks_with(
    env: &Env<'_>,
    mic: &[f32],
    system: &[f32],
    rate: u32,
    setup: Setup,
    handling: Option<EchoHandling>,
    models: &mut ModelSet,
    languages: &[LanguageSpan],
    me: &MeEvidence,
) -> Result<(Analysis, EchoReport)> {
    if me.model != models.embedder.model_id() {
        return Err(Error::Internal(format!(
            "Me evidence of {} used with {}",
            me.model,
            models.embedder.model_id()
        )));
    }
    let effective_handling = handling.unwrap_or_else(|| EchoHandling::for_setup(setup));
    let options = AnalyzeOptions::default();
    let (echo_report, mic, mut mic_analysis, system_analysis) = if setup.is_room() || rate == 0 {
        let broscribe_dsp::EchoResult {
            mic: echo_mic,
            report: echo_report,
        } = broscribe_dsp::process_echo(
            mic,
            system,
            rate,
            effective_handling,
            &EchoConfig::default(),
        )
        .map_err(|e| Error::Inference(e.to_string()))?;
        // An untouched mic at the model rate stays borrowed: no whole-track copy.
        // When resampling is needed, drop the high-rate AEC buffer immediately
        // before resampling the system track or running inference.
        let mic = resample_to_target(echo_mic, rate);
        let system = resample_to_target(std::borrow::Cow::Borrowed(system), rate);
        let mic_analysis =
            analyze::analyze_with_languages(&mic, models, options, languages, env.progress)?;
        let system_analysis =
            analyze::analyze_with_languages(&system, models, options, languages, env.progress)?;
        (echo_report, mic, mic_analysis, system_analysis)
    } else {
        // Non-room recording: the mic holds one voice (no diarization), while
        // the system track needs diarization. System audio is read-only during
        // echo cancellation and mic/system ASR, so system diarization runs
        // concurrently with `process_echo` + mic ASR + system ASR.
        let system_16k = resample_to_target(std::borrow::Cow::Borrowed(system), rate);
        let (front_res, diar_res) = std::thread::scope(|s| {
            let diarizer = models.diarizer.as_mut();
            let system_ref: &[f32] = &system_16k;
            let diar_handle = s.spawn(move || diarizer.diarize(system_ref));
            let front_res = (|| -> Result<_> {
                let broscribe_dsp::EchoResult {
                    mic: echo_mic,
                    report: echo_report,
                } = broscribe_dsp::process_echo(
                    mic,
                    system,
                    rate,
                    effective_handling,
                    &EchoConfig::default(),
                )
                .map_err(|e| Error::Inference(e.to_string()))?;
                let mic_16k = resample_to_target(echo_mic, rate);
                // A non-room mic is one voice; its speakers are built below from
                // the scoring embeddings, so its transcription embeds nothing.
                let mic_analysis = multitrack::one_voice_transcript_with(
                    &mic_16k,
                    models.vad.as_mut(),
                    models.asr.as_ref(),
                    languages,
                    env.progress,
                )?;
                let system_regions = analyze::transcribe_regions(
                    system_ref,
                    models.vad.as_mut(),
                    models.asr.as_ref(),
                    languages,
                    env.progress,
                )?;
                Ok((echo_report, mic_16k, mic_analysis, system_regions))
            })();
            let diar_res = match diar_handle.join() {
                Ok(res) => res,
                Err(payload) => std::panic::resume_unwind(payload),
            };
            (front_res, diar_res)
        });
        let (echo_report, mic_16k, mic_analysis, system_regions) = front_res?;
        let system_diar = diar_res?;
        let system_analysis = analyze::assemble(
            &system_16k,
            system_regions,
            analyze::label_turns(&system_diar),
            Some(models.embedder.as_ref()),
        )?;
        (echo_report, mic_16k, mic_analysis, system_analysis)
    };
    let merge = |mut mic: Analysis, system, echo_report| {
        if !setup.is_room() {
            // The one-voice mic turns follow the speakers assigned to the kept segments.
            mic.diar_segments = mic
                .segments
                .iter()
                .filter_map(|segment| {
                    segment.speaker.map(|speaker| analyze::Turn {
                        start: segment.start,
                        end: segment.end,
                        speaker,
                    })
                })
                .collect();
        }
        let mut merged = multitrack::empty();
        multitrack::append(&mut merged, mic, "mic", 0.0)?;
        multitrack::append(&mut merged, system, "system", 0.0)?;
        Ok((merged, echo_report))
    };
    if setup.is_room() {
        return merge(mic_analysis, system_analysis, echo_report);
    }
    let model = models.embedder.model_id();
    // A short mic segment can inherit Me without a score. Only enable that
    // path with samples usable by the active embedder and its f32 cosine.
    let me_vectors: Vec<_> = me
        .prints
        .iter()
        .filter(|p| p.dim == models.embedder.dim())
        .filter_map(|p| p.vector().ok())
        .filter(|v| {
            let norm_sq = v.iter().map(|x| x * x).sum::<f32>();
            norm_sq.is_finite() && norm_sq > 0.0
        })
        .collect();
    let threshold = env.thresholds(model).and_then(|t| t.auto_name);
    let mut speakers = Vec::new();
    // A threshold above one disables automatic naming, including inferred
    // Me on short segments and voice-based echo rejection.
    let Some(threshold) = threshold.filter(|&t| t <= 1.0 && !me_vectors.is_empty()) else {
        if !mic_analysis.segments.is_empty() {
            let id = SpeakerId::new(2)?;
            let mut speaker = schema::Speaker::new(id, "mic");
            let mut clean = Vec::new();
            for segment in &mut mic_analysis.segments {
                segment.speaker = Some(id);
                let len = segment.end - segment.start;
                speaker.talk_s += len;
                if len >= analyze::MIN_CLEAN_S {
                    clean.push((segment.start, segment.end));
                }
            }
            let selected =
                crate::ranges::longest(clean, analyze::MIN_CLEAN_S, analyze::MAX_CLEAN_TURNS);
            speaker.centroid = analyze::centroid_of(&mic, &selected, models.embedder.as_ref())?;
            speakers.push(speaker);
        }
        mic_analysis.speakers = speakers;
        let (mut analysis, echo) = merge(mic_analysis, system_analysis, echo_report)?;
        analysis.paired_mic_without_me_verification = true;
        return Ok((analysis, echo));
    };
    let remote_vectors: std::collections::BTreeMap<SpeakerId, Vec<f32>> = system_analysis
        .speakers
        .iter()
        .filter_map(|s| s.centroid.as_ref().map(|c| (s.id, c)))
        .map(|(id, c)| Ok((id, c.vector()?)))
        .collect::<Result<_>>()?;
    // Remote speech on the mic's timeline, searched in time order.
    let remote_spans = IntervalIndex::new(
        system_analysis
            .segments
            .iter()
            .filter_map(|r| {
                let speaker = r.speaker?;
                let start = r.start + echo_report.alignment.lag_s_at(r.start);
                let end = r.end + echo_report.alignment.lag_s_at(r.end);
                Some((start, end, speaker))
            })
            .collect(),
    );
    let mut scored = Vec::with_capacity(mic_analysis.segments.len());
    // Each scored segment's `embed_ranges` parts, reused for the centroid.
    let mut embedded = Vec::with_capacity(mic_analysis.segments.len());
    for segment in &mic_analysis.segments {
        let parts = if segment.speech_overlap.is_empty()
            && segment.end - segment.start >= analyze::MIN_CLEAN_S
        {
            analyze::embed_ranges(
                &mic,
                &[(segment.start, segment.end)],
                models.embedder.as_ref(),
            )?
        } else {
            Vec::new()
        };
        let avg;
        let embedding: Option<&[f32]> = match parts.as_slice() {
            [] => None,
            [(_, only)] => Some(only.as_slice()),
            many => {
                let vecs: Vec<&[f32]> = many.iter().map(|(_, v)| v.as_slice()).collect();
                avg = broscribe_core::identity::mean_normalized(&vecs);
                avg.as_deref()
            }
        };
        let me_score = embedding.and_then(|v| {
            me_vectors
                .iter()
                .map(|m| multitrack::cosine(v, m))
                .reduce(f32::max)
        });
        let remote_score = embedding.map(|v| {
            let near: std::collections::BTreeSet<SpeakerId> = remote_spans
                .touching(segment.start - 0.5, segment.end + 0.5)
                .map(|&(_, _, id)| id)
                .collect();
            near.iter()
                .filter_map(|id| remote_vectors.get(id))
                .map(|remote| multitrack::cosine(v, remote))
                .fold(-1.0, f32::max)
        });
        scored.push(MicSegment {
            start_s: segment.start,
            end_s: segment.end,
            text: segment.text.clone(),
            me_score,
            best_remote_score: remote_score,
        });
        embedded.push(parts);
    }
    let remote: Vec<_> = system_analysis
        .segments
        .iter()
        .map(|s| SystemSegment {
            start_s: s.start + echo_report.alignment.lag_s_at(s.start),
            end_s: s.end + echo_report.alignment.lag_s_at(s.end),
            text: s.text.clone(),
        })
        .collect();
    let decisions = broscribe_dsp::classify_mic_segments(
        &scored,
        &remote,
        true,
        setup,
        &DuplicateConfig::new(threshold),
    );
    // Separate verified Me and unknown mic speech even when the non-room mic
    // was transcribed as one person. Unknown speech remains in the review queue.
    let mut kept = Vec::new();
    let mut kept_embeddings = Vec::new();
    for (((mut segment, score), decision), parts) in mic_analysis
        .segments
        .into_iter()
        .zip(scored)
        .zip(decisions)
        .zip(embedded)
    {
        if decision == MicDecision::DropEcho {
            continue;
        }
        let is_me = decision == MicDecision::Keep
            && (segment.end - segment.start < analyze::MIN_CLEAN_S
                || score.me_score.is_some_and(|v| v >= threshold));
        let id = SpeakerId::new(if is_me { 1 } else { 2 })?;
        segment.speaker = Some(id);
        if !speakers.iter().any(|s: &schema::Speaker| s.id == id) {
            let mut speaker = schema::Speaker::new(id, "mic");
            if is_me {
                speaker.person_id.clone_from(&me.person);
                speaker.assignment = Assignment::Auto;
                speaker.auto_source = Some(schema::AutoNameSource::Microphone);
                speaker.score = score.me_score;
            }
            speakers.push(speaker);
        }
        if let Some(s) = speakers.iter_mut().find(|s| s.id == id) {
            s.talk_s += segment.end - segment.start;
        }
        kept.push(segment);
        kept_embeddings.push(parts);
    }
    for speaker in &mut speakers {
        let mut entries = Vec::new();
        for (segment, parts) in kept.iter().zip(kept_embeddings.iter_mut()) {
            if segment.speaker == Some(speaker.id)
                && segment.end - segment.start >= analyze::MIN_CLEAN_S
            {
                entries.push(((segment.start, segment.end), std::mem::take(parts)));
            }
        }
        speaker.centroid = mic_centroid(entries, model);
    }
    mic_analysis.segments = kept;
    mic_analysis.speakers = speakers;
    merge(mic_analysis, system_analysis, echo_report)
}

fn resample_to_target<'a>(
    samples: std::borrow::Cow<'a, [f32]>,
    rate: u32,
) -> std::borrow::Cow<'a, [f32]> {
    if rate == TARGET_RATE {
        samples
    } else {
        let resampled = broscribe_capture::resample::resample(
            &samples,
            f64::from(rate),
            f64::from(TARGET_RATE),
        );
        drop(samples);
        std::borrow::Cow::Owned(resampled)
    }
}

type EmbeddedPart = (crate::ranges::Range, Vec<f32>);

/// Centroid of the [`analyze::MAX_CLEAN_TURNS`] longest clean mic segments,
/// reusing the `embed_ranges` parts already computed during scoring.
fn mic_centroid(
    mut entries: Vec<(crate::ranges::Range, Vec<EmbeddedPart>)>,
    model_id: &str,
) -> Option<schema::Centroid> {
    entries.sort_by(|(x, _), (y, _)| {
        (y.1 - y.0)
            .total_cmp(&(x.1 - x.0))
            .then(x.0.total_cmp(&y.0))
    });
    entries.truncate(analyze::MAX_CLEAN_TURNS);
    entries.sort_by(|(x, _), (y, _)| x.0.total_cmp(&y.0));
    analyze::centroid_from(entries.into_iter().flat_map(|(_, parts)| parts), model_id)
}

/// Execute a claimed recording job, including publication and final cleanup.
/// `calendar_authority` is asked for the live system-calendar opt-in only when
/// the session's calendar snapshot holds native events.
#[cfg(test)]
fn run(
    env: &Env<'_>,
    models: &mut ModelSet,
    lease: &LeaseHandle,
    input: &RecordInput,
    provisional: bool,
    encoder: &dyn AudioEncoder,
    calendar_authority: &dyn CalendarAuthority,
) -> Result<MeetingId> {
    run_with_publication(
        env,
        models,
        lease,
        input,
        provisional,
        encoder,
        calendar_authority,
        &|| {},
    )
    .map(|(id, _)| id)
}

/// `saving` is called for a final transcript just before it is written, under
/// the library lock ([`crate::enrich::ApprovalAtSave`]).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_with_publication(
    env: &Env<'_>,
    models: &mut ModelSet,
    lease: &LeaseHandle,
    input: &RecordInput,
    provisional: bool,
    encoder: &dyn AudioEncoder,
    calendar_authority: &dyn CalendarAuthority,
    saving: &dyn Fn(),
) -> Result<(MeetingId, Option<crate::vectors::SearchPublication>)> {
    match run_recording(
        env,
        models,
        lease,
        input,
        provisional,
        encoder,
        calendar_authority,
        saving,
    ) {
        // Finalization can remove the journal before this pass starts or
        // while it is reading audio. Only the exact final job's saved
        // meeting can resolve that failure as a completed no-op.
        Err(error)
            if provisional
                && input.cutoff.is_some()
                && !broscribe_core::cleanup::present(&input.journal_dir)? =>
        {
            let id = lease.commit(env.lib, JobState::Done, |tx, _| {
                if broscribe_core::cleanup::present(&input.journal_dir)? {
                    return Err(error);
                }
                broscribe_core::lifecycle::published_session_meeting(
                    tx.library(),
                    &input.journal_dir,
                    &input.session_id,
                )?
                .map(|meeting| meeting.id)
                .ok_or(error)
            })?;
            Ok((id, None))
        }
        Err(error) => {
            if !provisional
                && let Ok(q) = Queue::open(env.lib.root())
                && let Ok(job) = q.get(lease.id())
                && let Ok(stages) =
                    broscribe_core::queue::existing_recovery_stages(&job, &lease.job_dir(), None)
            {
                let mut merged = job.recording_recovery.clone();
                for item in stages {
                    if !merged.contains(&item) {
                        merged.push(item);
                    }
                }
                if !merged.is_empty() {
                    if let Err(rec_err) = lease.record_recovery(env.lib, &merged) {
                        tracing::warn!(
                            code = rec_err.code(),
                            "could not persist recording recovery items on failure"
                        );
                    }
                    let has_unverified_chunk = merged
                        .iter()
                        .any(|item| item.reason == cleanup::Left::UnverifiedChunk);
                    let source_error = matches!(
                        error,
                        Error::Io { .. }
                            | Error::Schema(_)
                            | Error::Decode(_)
                            | Error::InvalidInput(_)
                    ) || error.code().starts_with("journal_")
                        || error.code() == "recording_chunks_unverified";
                    let message = if has_unverified_chunk {
                        "The recording is still waiting to be saved. Restore the original audio files and try again."
                    } else if source_error {
                        "The recording could not be finalized from the original files, so a previous encoded copy was left in place."
                    } else {
                        "A previous encoded copy of this recording was kept in place while finalization waits to retry."
                    };
                    if let Err(receipt_err) =
                        broscribe_core::activity::CleanupReceipt::RecordingRecovery.publish_for_job(
                            env.lib,
                            lease.id().as_str(),
                            message.into(),
                            &merged,
                        )
                    {
                        tracing::warn!(
                            code = receipt_err.code(),
                            "could not report kept recording recovery copy"
                        );
                    }
                }
            }
            Err(error)
        }
        Ok(ok) => Ok(ok),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_recording(
    env: &Env<'_>,
    models: &mut ModelSet,
    lease: &LeaseHandle,
    input: &RecordInput,
    provisional: bool,
    encoder: &dyn AudioEncoder,
    calendar_authority: &dyn CalendarAuthority,
    saving: &dyn Fn(),
) -> Result<(MeetingId, Option<crate::vectors::SearchPublication>)> {
    if provisional != input.cutoff.is_some() {
        return Err(Error::InvalidInput(
            "provisional recording requires cutoff; final recording forbids cutoff".into(),
        ));
    }
    if provisional && input.partial_rescue.is_some() {
        return Err(Error::InvalidInput(
            "provisional recording forbids partial rescue".into(),
        ));
    }
    if !provisional {
        // Preserve any killed private encoder output until source completeness
        // or an equivalent verified canonical save is confirmed.
        lease.clear_killed_non_private_stages(env.lib)?;
    }
    let source_id = format!("recording:{}", input.session_id);
    let manifest_loaded = load_record_manifest(env.lib, input);
    let discarded = |library: &std::path::Path| {
        input.journal_dir.parent().is_some_and(|root| {
            broscribe_core::lifecycle::discard_fenced(library, root, &input.session_id)
        })
    };
    let mut known = KnownMeetings::default();
    // A folder left without its manifest (an interrupted cleanup or a deleted
    // recording) is not a capture: the saved meeting decides.
    let existing = if let Ok((manifest, _)) = &manifest_loaded {
        session_meeting(&mut known, env.lib, &source_id, manifest.started_at)?
    } else if !provisional
        && input.partial_rescue.is_none()
        && !broscribe_core::lifecycle::journal_manifest_present(&input.journal_dir)?
        && !discarded(env.lib.root())
    {
        let reservation = lease.job_dir().join(MEETING_ID_FILE);
        match broscribe_core::cleanup::read_recorded_meeting_id(&reservation)? {
            Some(id) => match env.lib.load_meeting(&id) {
                Ok(meeting) => (meeting.source == Source::Recording
                    && meeting.source_id.as_deref() == Some(&source_id))
                .then_some(meeting),
                Err(Error::NotFound(_)) => None,
                Err(e) => return Err(e),
            },
            None => None,
        }
    } else {
        None
    };
    // A confirmed journal discard keeps the gaps on the saved partial.
    // Retry can verify that publication, but must never rebuild or clean it up.
    if manifest_loaded.is_err()
        && let Some(meeting) = &existing
        && !meeting.processing.missing_audio_gaps.is_empty()
    {
        lease.commit(env.lib, JobState::Done, |tx, _| {
            if discarded(tx.root())
                || broscribe_core::lifecycle::journal_manifest_present(&input.journal_dir)?
                || !broscribe_core::lifecycle::published_session_meeting(
                    tx.library(),
                    &input.journal_dir,
                    &input.session_id,
                )?
                .is_some_and(|saved| {
                    saved.id == meeting.id
                        && saved.processing.partial_rescue_token.is_none()
                        && saved.processing.missing_audio_gaps
                            == meeting.processing.missing_audio_gaps
                })
            {
                return Err(broscribe_core::lifecycle::stale_session(&input.session_id));
            }
            verify_final_save(tx, input, Some(meeting.started_at.to_utc()), &meeting.id)
        })?;
        return Ok((meeting.id.clone(), None));
    }
    let existing_satisfies = existing.as_ref().filter(|m| {
        m.processing.status == ProcessingStatus::Done
            && (m.processing.missing_audio_gaps.is_empty()
                || input.partial_rescue.as_ref().is_some_and(|rescue| {
                    m.processing.partial_rescue_token.as_deref()
                        == Some(rescue.preview_token.as_str())
                        && m.processing.missing_audio_gaps == rescue.missing_chunks
                }))
    });
    if let Some(meeting) = existing_satisfies {
        let partial_rescue = input.partial_rescue.as_ref();
        if let Some(rescue) = partial_rescue {
            // Revalidate the confirmed partial state (or discard fence) before
            // treating an earlier partial save as already complete.
            if !meeting.processing.missing_audio_gaps.is_empty() {
                broscribe_core::lifecycle::check_publication(
                    env.lib.root(),
                    &input.journal_dir,
                    &input.session_id,
                )?;
                let _ = manifest_loaded?;
            }
            let retained = lease.commit(env.lib, JobState::Done, |tx, _| {
                let started_at = if !meeting.processing.missing_audio_gaps.is_empty() {
                    broscribe_core::lifecycle::check_publication(
                        tx.root(),
                        &input.journal_dir,
                        &input.session_id,
                    )?;
                    Some(load_record_manifest(tx.library(), input)?.0.started_at)
                } else {
                    None
                };
                // Verify that meeting.json, meeting.md, search index, and the
                // published recording AAC with its full digest are intact
                // before returning Done (keeping the original journal untouched
                // on any verification failure).
                verify_final_save(tx, input, started_at, &meeting.id)?;
                let job = lease.read_in(tx)?;
                let mut retained = job.recording_recovery;
                if !meeting.processing.missing_audio_gaps.is_empty() {
                    let journal_item = cleanup::LeftItem {
                        path: input.journal_dir.clone(),
                        reason: cleanup::Left::UnverifiedChunk,
                    };
                    if !retained.contains(&journal_item) {
                        retained.push(journal_item);
                    }
                    lease.set_partial_rescue_saved_token_in(
                        tx,
                        Some(rescue.preview_token.clone()),
                    )?;
                    lease.record_recovery_state_in(tx, &retained, false)?;
                }
                Ok(retained)
            })?;
            publish_record_recovery(env.lib, lease.id().as_str(), &retained);
            return Ok((meeting.id.clone(), None));
        }
        let (mut retained, source_verified) = lease.commit(env.lib, JobState::Done, |tx, _| {
            let mut retained = Vec::new();
            let mut source_verified = false;
            if !provisional {
                let job = lease.read_in(tx)?;
                retained = job.recording_recovery;
                source_verified = job.recording_source_verified;
                if broscribe_core::lifecycle::journal_manifest_present(&input.journal_dir)? {
                    let (_, kept) = broscribe_core::lifecycle::recording_title(
                        tx.library(),
                        &input.journal_dir,
                        &input.session_id,
                    );
                    if let Some(item) = kept
                        && !retained.contains(&item)
                    {
                        retained.push(item);
                    }
                    retained.extend(finish_record_journal(
                        tx,
                        input,
                        manifest_loaded?.0.started_at,
                        Some(&meeting.id),
                    )?);
                } else {
                    if discarded(tx.root()) {
                        return Err(broscribe_core::lifecycle::discarded(&input.session_id));
                    }
                    verify_final_save(tx, input, None, &meeting.id)?;
                    if cleanup::present(&input.journal_dir)? {
                        retained.extend(broscribe_core::lifecycle::finish_manifestless_journal(
                            tx,
                            &input.journal_dir,
                            &input.session_id,
                            &meeting.id,
                        )?);
                    }
                }
                let current = tx.library().load_meeting(&meeting.id)?;
                if let Some(kept) = broscribe_core::live_identity::remove_consumed_sidecar(
                    tx.root(),
                    &input.session_id,
                    &current,
                )? && !retained.contains(&kept)
                {
                    retained.push(kept);
                }
                lease.set_partial_rescue_saved_token_in(tx, None)?;
                lease.record_recovery_state_in(tx, &retained, source_verified)?;
            }
            Ok((retained, source_verified))
        })?;
        if !provisional
            && source_verified
            && !retained
                .iter()
                .any(|item| item.reason == cleanup::Left::UnverifiedChunk)
        {
            let mut cleaned = true;
            match lease.clear_killed_stages(env.lib) {
                Ok(()) => {}
                Err(Error::LeaseLost(msg)) => return Err(Error::LeaseLost(msg)),
                Err(cleanup_err) => {
                    cleaned = false;
                    tracing::warn!(
                        code = cleanup_err.code(),
                        "could not clean prior killed stages after already-saved meeting commit"
                    );
                }
            }
            match lease.clear_verified_stages(env.lib) {
                Ok(()) => {}
                Err(Error::LeaseLost(msg)) => return Err(Error::LeaseLost(msg)),
                Err(cleanup_err) => {
                    cleaned = false;
                    tracing::warn!(
                        code = cleanup_err.code(),
                        "could not clean prior verified stages after already-saved meeting commit"
                    );
                }
            }
            if cleaned {
                retained.retain(|item| {
                    item.reason != cleanup::Left::UnverifiedStaging
                        || cleanup::present_or_unknown(&item.path)
                });
                match lease.sync_recovery_after_done(env.lib, &retained) {
                    Ok(()) => {}
                    Err(Error::LeaseLost(msg)) => return Err(Error::LeaseLost(msg)),
                    Err(sync_err) => {
                        tracing::warn!(
                            code = sync_err.code(),
                            "could not sync recording recovery items after post-save cleanup"
                        );
                    }
                }
            }
        }
        publish_record_recovery(env.lib, lease.id().as_str(), &retained);
        return Ok((meeting.id.clone(), None));
    }
    // A discarded session (or one whose journal is gone) publishes nothing;
    // checked again under the lock of the commit below.
    broscribe_core::lifecycle::check_publication(
        env.lib.root(),
        &input.journal_dir,
        &input.session_id,
    )?;
    let (mut manifest, partial_preview) = manifest_loaded?;
    if !provisional && manifest.state != SessionState::Stopped {
        return Err(Error::InvalidInput(
            "final recording journal is still active".into(),
        ));
    }
    let mut kept = Vec::new();
    let mut source_complete = partial_preview.is_none();
    let mut actual_chunk_unverified = false;
    let mut has_unverified_open_chunk = false;
    let mut current_chunks = Vec::new();
    let mut chunk_durations = std::collections::BTreeMap::new();
    if partial_preview.is_some() {
        kept.push(cleanup::LeftItem {
            path: input.journal_dir.clone(),
            reason: cleanup::Left::UnverifiedChunk,
        });
    }
    let prior_partial = (!provisional && partial_preview.is_none())
        .then(|| {
            existing.as_ref().filter(|m| {
                m.processing.status == ProcessingStatus::Done
                    && !m.processing.missing_audio_gaps.is_empty()
            })
        })
        .flatten();
    if !provisional {
        // Use the same gaps for analysis and encoding without changing the saved journal.
        for track in CaptureTrack::ALL {
            let role = match track {
                CaptureTrack::Mic => TrackRole::Mic,
                CaptureTrack::System => TrackRole::System,
            };
            let rates: std::collections::HashMap<u32, u32> = manifest
                .track(track)
                .segments
                .iter()
                .map(|seg| (seg.index, seg.sample_rate))
                .collect();
            let mut gap = false;
            let chunks = &mut manifest.track_mut(track).chunks;
            let mut verified = Vec::with_capacity(chunks.len());
            for mut chunk in chunks.drain(..) {
                let saved_chunk = prior_partial.and_then(|prior| {
                    prior
                        .processing
                        .partial_rescue_chunks
                        .iter()
                        .find(|p| p.track == role && p.seq == chunk.seq)
                });
                let prior_missing = prior_partial.is_some_and(|prior| {
                    prior
                        .processing
                        .missing_audio_gaps
                        .iter()
                        .any(|g| g.track == role && g.seq == chunk.seq)
                });
                if let Some(prior_chunk) = saved_chunk.filter(|_| chunk.recovered) {
                    let needs_restore_check = chunk.frames != Some(prior_chunk.frames)
                        || match &chunk.mark {
                            None => true,
                            Some(mark) if mark.is_file() => {
                                let path =
                                    journal::chunk_path(&input.journal_dir, track, chunk.seq);
                                !mark.matches_file(&path)?
                            }
                            Some(_) => false,
                        };
                    if needs_restore_check
                        && let Some(restored_mark) = journal::verify_restored_same_inode_chunk(
                            &input.journal_dir,
                            track,
                            &chunk,
                            prior_chunk,
                        )?
                    {
                        // Restored original bytes on the same inode after a prior
                        // regressive Stopped recovery crystallized altered frames
                        // or mark (zero, below-checkpoint, above-checkpoint, or
                        // same-length tail): accept verified frames and mark in
                        // memory without granting disk removal authority.
                        chunk.frames = Some(prior_chunk.frames);
                        chunk.mark = Some(restored_mark);
                        source_complete = false;
                    }
                } else if chunk.recovered
                    && chunk.mark.is_none()
                    && prior_missing
                    && let Some((restored_frames, restored_mark)) =
                        journal::verify_restored_original_open_chunk(
                            &input.journal_dir,
                            track,
                            &chunk,
                        )?
                {
                    // Previously missing open chunk returned on its exact original
                    // inode after an earlier unverified-copy attempt wrote Stopped:
                    // accept verified frames and mark in memory without granting
                    // disk removal authority.
                    chunk.frames = Some(restored_frames);
                    chunk.mark = Some(restored_mark);
                    source_complete = false;
                }
                if chunk.frames == Some(0) && chunk.recovered && chunk.mark.is_none() {
                    // An open chunk truncated to zero after a non-empty
                    // checkpoint (or unverified zero-byte replacement) must
                    // never be accepted silently as an empty chunk.
                    let path = journal::chunk_path(&input.journal_dir, track, chunk.seq);
                    kept.push(cleanup::LeftItem {
                        path,
                        reason: cleanup::Left::UnverifiedChunk,
                    });
                    gap = true;
                    source_complete = false;
                    actual_chunk_unverified = true;
                    has_unverified_open_chunk = true;
                    continue;
                }
                if let Some(frames) = chunk.frames.filter(|&frames| frames > 0) {
                    if let Some(mark) = &chunk.mark {
                        let path = journal::chunk_path(&input.journal_dir, track, chunk.seq);
                        if !mark.is_file() {
                            return Err(Error::Schema(format!(
                                "{} has an invalid chunk mark",
                                path.display()
                            )));
                        }
                        if !mark.matches_file(&path)? {
                            kept.push(cleanup::LeftItem {
                                path,
                                reason: cleanup::Left::UnverifiedChunk,
                            });
                            gap = true;
                            source_complete = false;
                            actual_chunk_unverified = true;
                            continue;
                        } else if !mark.is_full_content() || mark.byte_len() != Some(frames * 4) {
                            // Require positive full-content coverage matching the
                            // chunk's frame count before authorizing deletion of
                            // any prior intact encoded copy.
                            source_complete = false;
                        }
                    } else {
                        // A non-empty chunk recovered without a checkpoint mark
                        // remains usable for audio, but cannot prove full
                        // source integrity to release a prior encoded copy.
                        source_complete = false;
                        if chunk.recovered {
                            if prior_missing {
                                chunk.mark = journal::verify_checkpoint_covered_copy(
                                    &input.journal_dir,
                                    track,
                                    chunk.seq,
                                    frames,
                                )?;
                            }
                            has_unverified_open_chunk |= chunk.mark.is_none();
                        }
                    }
                    let sha256 = chunk.mark.as_ref().and_then(|mark| match mark {
                        broscribe_core::ledger::Mark::FullFile { sha256, .. } => {
                            Some(sha256.clone())
                        }
                        broscribe_core::ledger::Mark::File { sha256, .. }
                            if mark.is_full_content() =>
                        {
                            Some(sha256.clone())
                        }
                        _ => None,
                    });
                    current_chunks.push(schema::SavedPartialChunk {
                        track: role,
                        seq: chunk.seq,
                        frames,
                        sha256,
                    });
                    if let Some(&rate) = rates.get(&chunk.segment).filter(|&&r| r > 0) {
                        chunk_durations.insert((role, chunk.seq), frames as f64 / f64::from(rate));
                    }
                    chunk.after_gap |= std::mem::take(&mut gap);
                } else if chunk.frames == Some(0)
                    && let Some(mark) = &chunk.mark
                {
                    let sha256 = match mark {
                        broscribe_core::ledger::Mark::FullFile { sha256, .. } => {
                            Some(sha256.clone())
                        }
                        broscribe_core::ledger::Mark::File { sha256, .. }
                            if mark.is_full_content() =>
                        {
                            Some(sha256.clone())
                        }
                        _ => None,
                    };
                    current_chunks.push(schema::SavedPartialChunk {
                        track: role,
                        seq: chunk.seq,
                        frames: 0,
                        sha256,
                    });
                    chunk_durations.insert((role, chunk.seq), 0.0);
                }
                verified.push(chunk);
            }
            *chunks = verified;
        }
    }
    let cutoff = input.cutoff.as_ref().map(|c| Cutoff {
        mic: c.chunks.get(&broscribe_ipc::Track::Mic).copied(),
        system: c.chunks.get(&broscribe_ipc::Track::System).copied(),
    });
    let timeline = Timeline::plan(
        &input.journal_dir,
        &manifest,
        &TimelineOptions {
            cutoff,
            ..Default::default()
        },
    )?;
    if timeline.frames == 0 {
        if !kept.is_empty() {
            if !provisional
                && let Ok(q) = Queue::open(env.lib.root())
                && let Ok(job) = q.get(lease.id())
                && let Ok(stages) =
                    broscribe_core::queue::existing_recovery_stages(&job, &lease.job_dir(), None)
            {
                for item in stages {
                    if !kept.contains(&item) {
                        kept.push(item);
                    }
                }
            }
            if !provisional {
                let _ = lease.record_recovery(env.lib, &kept);
            }
            let message = "The recording is still waiting to be saved. Restore the original audio files and try again.";
            if let Err(error) = broscribe_core::activity::CleanupReceipt::RecordingRecovery
                .publish_for_job(env.lib, lease.id().as_str(), message.into(), &kept)
            {
                tracing::warn!(
                    code = error.code(),
                    "could not report unverified recording chunks"
                );
            }
            return Err(Error::Service {
                code: "recording_chunks_unverified",
                message: format!("None of the recorded audio could be verified. {message}"),
            });
        }
        let id = existing
            .as_ref()
            .map(|m| m.id.clone())
            .unwrap_or(env.lib.new_meeting_id()?);
        let retained = lease.commit(env.lib, JobState::Done, |tx, _| {
            if provisional {
                return Ok(Vec::new());
            }
            finish_record_journal(tx, input, manifest.started_at, None)
        })?;
        publish_record_recovery(env.lib, lease.id().as_str(), &retained);
        return Ok((id, None));
    }
    let duration = timeline.duration_s();
    if !provisional
        && let Some(prior) = existing
            .as_ref()
            .filter(|m| m.processing.status == ProcessingStatus::Done)
        && !prior.processing.missing_audio_gaps.is_empty()
    {
        let next_gaps = partial_preview
            .as_ref()
            .map(|preview| preview.missing_chunks.as_slice())
            .unwrap_or(&[]);
        if !partial_upgrade_coverage_ok(
            prior,
            next_gaps,
            duration,
            actual_chunk_unverified,
            has_unverified_open_chunk,
            &current_chunks,
            &chunk_durations,
        ) {
            if actual_chunk_unverified {
                let _ = lease.record_recovery(env.lib, &kept);
            } else {
                clear_stale_unverified_chunk_recovery(env.lib, lease);
            }
            return Err(partial_rescue_regression());
        }
    }
    let mut changes = manifest.languages.clone();
    changes.sort_by_key(|l| l.at_ns);
    let languages = session_language_spans(
        manifest
            .meta
            .language
            .clone()
            .or_else(|| env.config.usable_default_language()),
        changes.into_iter().map(|change| {
            (
                timeline.time_map.recording_s(change.at_ns).min(duration),
                change.language,
            )
        }),
        duration,
    );
    // Alignment, echo handling, ASR and embeddings read a 16 kHz timeline;
    // the device-rate one is only streamed to the encoder, never held whole.
    let analysis_timeline = plan_analysis_timeline(&input.journal_dir, &manifest, cutoff)?;
    // The recording's wall-clock interval: its stop (for recovered sessions,
    // derived from `started_at + stopped_ns` so hours-later restarts never
    // stretch into later calendar events), or (still recording) the audio this
    // pass covers.
    let recording_end = recording_end(&manifest, duration);
    let evidence = journal_evidence(env.lib, input, &mut kept)?;
    let calendar = cached_calendar(
        evidence.calendar.as_deref(),
        manifest.started_at,
        recording_end.max(manifest.started_at),
        manifest.meta.app.as_deref(),
        calendar_authority,
    )?;
    let mut hotwords = env.config.hotwords.clone();
    if let Some(event) = calendar.as_ref().and_then(|events| events.first()) {
        hotwords.extend(event.attendees.iter().filter_map(|a| a.name.clone()));
    }
    if models.asr.accepts_hotwords() {
        models.asr.set_hotwords(&hotwords)?;
    }
    let linked = existing.as_ref().map(|meeting| &meeting.id);
    let reserved = read_record_reservation(env.lib, lease, linked)?;
    let id = match linked.cloned().or(reserved) {
        Some(id) => id,
        None => {
            let id = env.lib.new_meeting_id()?;
            lease.write_metadata(MEETING_ID_FILE, id.as_str().as_bytes())?;
            id
        }
    };
    // Reserve the attempt's output before the encoder can create it, keeping
    // any killed private output intact until the new save is durably published
    // from a complete source.
    let scratch = (!provisional)
        .then(|| {
            crate::import::StagedAudio::for_encoder_preserving_private(env.lib, lease, encoder)
        })
        .transpose()?;
    let mut recording = None;
    let publish_res = {
        let pass = Pass {
            input,
            provisional,
            source_complete,
            actual_chunk_unverified,
            has_unverified_open_chunk,
            current_chunks: &current_chunks,
            chunk_durations: &chunk_durations,
            partial_preview: partial_preview.as_ref(),
            manifest: &manifest,
            timeline: &timeline,
            analysis_timeline: &analysis_timeline,
            languages: &languages,
            duration,
            calendar: calendar.as_deref(),
            id: &id,
            source_id: &source_id,
            encoded: scratch.as_ref(),
            evidence: &evidence,
            retained: &std::cell::RefCell::new(kept),
            known: &std::cell::RefCell::new(known),
            saving,
        };
        // Encoded and verified once; a pass analysed again reuses it.
        let mut passes = 0;
        loop {
            passes += 1;
            let outcome = publish_pass(
                env,
                models,
                lease,
                encoder,
                calendar_authority,
                &pass,
                &mut recording,
            );
            match outcome {
                Ok(Some(id)) => break Ok((id, pass.retained.take())),
                Ok(None) if passes < ME_EVIDENCE_PASSES => {
                    tracing::info!("Me evidence changed during analysis; analysing again");
                    continue;
                }
                Ok(None) => {
                    break Err((
                        me_evidence_changed("recording analysis"),
                        pass.retained.take(),
                    ));
                }
                Err(error) => break Err((error, pass.retained.take())),
            }
        }
    };
    let (published, pass_retained) = match publish_res {
        Ok(ok) => ok,
        Err((error, retained_in_pass)) => {
            if matches!(
                error.code(),
                broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS
                    | broscribe_ipc::recording_words::PARTIAL_RESCUE_REGRESSION
            ) {
                drop(scratch);
                if actual_chunk_unverified {
                    let _ = lease.record_recovery(env.lib, &retained_in_pass);
                } else {
                    clear_stale_unverified_chunk_recovery(env.lib, lease);
                }
            }
            return Err(error);
        }
    };
    // Drop this attempt's own sealed scratch now that the canonical recording
    // is durably published, before inspecting or cleaning prior attempts'
    // recovery stages.
    drop(scratch);
    // The canonical meeting and verified audio are now durably published.
    // Clean proven killed private outputs and prior verified sealed stages
    // ONLY when full positive source integrity was verified; never revert an
    // already-published meeting to Failed on a non-lease cleanup error.
    if !provisional && source_complete {
        match lease.clear_killed_stages(env.lib) {
            Ok(()) => {}
            Err(Error::LeaseLost(msg)) => return Err(Error::LeaseLost(msg)),
            Err(cleanup_err) => {
                tracing::warn!(
                    code = cleanup_err.code(),
                    "could not clean killed stages after verified canonical save"
                );
            }
        }
        match lease.clear_verified_stages(env.lib) {
            Ok(()) => {}
            Err(Error::LeaseLost(msg)) => return Err(Error::LeaseLost(msg)),
            Err(cleanup_err) => {
                tracing::warn!(
                    code = cleanup_err.code(),
                    "could not clean prior verified stages after verified canonical save"
                );
            }
        }
    }
    let retained = lease.commit(env.lib, JobState::Done, |tx, job_dir| {
        let mut retained = pass_retained.clone();
        if !provisional {
            let job = Queue::open(tx.root())?.get(lease.id())?;
            if source_complete {
                retained.retain(|item| {
                    item.reason != cleanup::Left::UnverifiedStaging
                        || !item.path.starts_with(job_dir)
                });
                for item in broscribe_core::queue::unverified_staging(&job, job_dir)? {
                    if !retained.contains(&item) {
                        retained.push(item);
                    }
                }
            } else {
                for item in broscribe_core::queue::existing_recovery_stages(&job, job_dir, None)? {
                    if !retained.contains(&item) {
                        retained.push(item);
                    }
                }
            }
            lease.record_recovery_state_in(tx, &retained, source_complete)?;
            if let Some(rescue) = &input.partial_rescue {
                // Confirmed partial rescue preserves the original journal on
                // disk (manifest, WAL, checkpoints, and PCM chunks) so full
                // recovery remains possible if the missing segment returns.
                lease.set_partial_rescue_saved_token_in(tx, Some(rescue.preview_token.clone()))?;
                let journal_item = cleanup::LeftItem {
                    path: input.journal_dir.clone(),
                    reason: cleanup::Left::UnverifiedChunk,
                };
                if !retained.contains(&journal_item) {
                    retained.push(journal_item);
                }
            } else {
                lease.set_partial_rescue_saved_token_in(tx, None)?;
                retained.extend(finish_record_journal(
                    tx,
                    input,
                    manifest.started_at,
                    Some(&published.0),
                )?);
            }
            lease.record_recovery_state_in(tx, &retained, source_complete)?;
        }
        Ok(retained)
    })?;
    if !provisional {
        publish_record_recovery(env.lib, lease.id().as_str(), &retained);
    }
    Ok(published)
}

fn load_record_manifest(
    lib: &Library,
    input: &RecordInput,
) -> Result<(
    journal::SessionManifest,
    Option<journal::PartialRescuePreview>,
)> {
    if let Some(rescue) = &input.partial_rescue {
        let root = lib
            .root()
            .canonicalize()
            .map_err(|e| Error::io_at(lib.root(), e))?;
        let recovered =
            journal::recover_partial_in_memory(&input.journal_dir, &root, &rescue.preview_token)?;
        if recovered.manifest.session_id != input.session_id {
            return Err(Error::InvalidInput(
                "recording session id differs from journal".into(),
            ));
        }
        if recovered.preview.missing_chunks != rescue.missing_chunks {
            return Err(broscribe_core::confirmation::changed());
        }
        return Ok((recovered.manifest, Some(recovered.preview)));
    }
    load_record_journal(lib, input).map(|manifest| (manifest, None))
}

fn load_record_journal(lib: &Library, input: &RecordInput) -> Result<journal::SessionManifest> {
    let manifest = journal::load_manifest(&input.journal_dir)?;
    if manifest.session_id != input.session_id {
        return Err(Error::InvalidInput(
            "recording session id differs from journal".into(),
        ));
    }
    let root = lib
        .root()
        .canonicalize()
        .map_err(|e| Error::io_at(lib.root(), e))?;
    journal::check_library(&manifest, &root)?;
    Ok(manifest)
}

fn finish_record_journal(
    tx: &mut broscribe_core::WriteTx<'_>,
    input: &RecordInput,
    started_at: chrono::DateTime<chrono::Utc>,
    meeting: Option<&MeetingId>,
) -> Result<Vec<cleanup::LeftItem>> {
    let manifest = load_record_journal(tx.library(), input)?;
    if manifest.started_at != started_at || manifest.state != SessionState::Stopped {
        return Err(Error::InvalidInput(
            "the recording journal was replaced".into(),
        ));
    }
    if let Some(id) = meeting {
        verify_final_save(tx, input, Some(started_at), id)?;
    }
    broscribe_core::lifecycle::finish_saved_journal(
        tx,
        &input.journal_dir,
        &input.session_id,
        meeting,
    )
}

fn capture_chunks_present(dir: &std::path::Path) -> std::io::Result<bool> {
    use broscribe_platform::profile_cleanup::is_journal_chunk;
    use std::{fs, io::ErrorKind};

    let plain_dir = |path: &std::path::Path| match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    };
    if !plain_dir(dir)? {
        return Ok(false);
    }
    for track in CaptureTrack::ALL {
        let track_dir = dir.join(track.as_str());
        if !plain_dir(&track_dir)? {
            continue;
        }
        for chunk in fs::read_dir(track_dir)? {
            let chunk = chunk?;
            if chunk
                .file_name()
                .to_str()
                .is_some_and(|name| is_journal_chunk(name, false))
                && chunk.file_type()?.is_file()
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn verify_final_save(
    tx: &mut broscribe_core::WriteTx<'_>,
    input: &RecordInput,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    id: &MeetingId,
) -> Result<()> {
    use broscribe_core::{
        activity::{
            FINAL_SAVE_KEPT_CAPTURE, FINAL_SAVE_MISSING_CAPTURE, FINAL_SAVE_UNKNOWN_CAPTURE,
        },
        ledger::{Owner, Store},
        paths::{MEETING_JSON, MEETING_MD},
        render::{MeetingMdIdentity, is_pending_meeting_md, read_meeting_md_identity},
    };
    let blocked = |reason| {
        let prefix = match capture_chunks_present(&input.journal_dir) {
            Ok(true) => FINAL_SAVE_KEPT_CAPTURE,
            Ok(false) => FINAL_SAVE_MISSING_CAPTURE,
            Err(_) => FINAL_SAVE_UNKNOWN_CAPTURE,
        };
        Error::Service {
            code: "recording_save_unverified",
            message: format!("{prefix} {reason}"),
        }
    };
    // Done JSON can precede both the Markdown write and the index commit.
    let meeting_problem =
        || blocked("The saved meeting could not be verified. Restore it and try again.");
    let dir = tx.meeting_dir(id).map_err(|_| meeting_problem())?;
    let meeting = tx
        .library()
        .load_meeting_at(&dir)
        .map_err(|_| meeting_problem())?;
    if !cleanup::regular_file(&dir.join(MEETING_JSON)).map_err(|_| meeting_problem())?
        || meeting.id != *id
        || meeting.source != Source::Recording
        || meeting.source_id.as_deref() != Some(&format!("recording:{}", input.session_id))
        || started_at.is_some_and(|s| meeting.started_at != s)
        || meeting.processing.status != ProcessingStatus::Done
    {
        return Err(meeting_problem());
    }
    let md = dir.join(MEETING_MD);
    let md_problem = || {
        blocked(
            "The saved meeting.md could not be verified. Check the meeting folder and try again.",
        )
    };
    let missing_md = !cleanup::present(&md).map_err(|_| md_problem())?;
    let own_pending_md = !missing_md
        && cleanup::regular_file(&md).map_err(|_| md_problem())?
        && is_pending_meeting_md(&md, id, meeting.started_at).map_err(|_| md_problem())?;
    if missing_md || own_pending_md {
        tx.save_meeting(&meeting).map_err(|_| md_problem())?;
    }
    if !cleanup::regular_file(&md).map_err(|_| md_problem())?
        || !read_meeting_md_identity(&md)
            .is_ok_and(|found| found == Some(MeetingMdIdentity::of(&meeting)))
    {
        return Err(md_problem());
    }
    let index_problem = || {
        blocked(
            "The search index still needs repair. Choose Repair index in Library and try again.",
        )
    };
    Index::repair_meeting(tx, &meeting, &dir).map_err(|_| index_problem())?;
    let audio_problem = || blocked(broscribe_core::activity::FINAL_SAVE_AUDIO_MISSING);
    // The creation ledger identifies the published path, and the canonical
    // meeting records a digest that covers every byte, including the middle.
    if let Some(recording) = &meeting.recording {
        if recording.state == schema::RecordingState::Deleted {
            return Ok(());
        }
        if recording.handling != Handling::Reference
            && recording.path.components().count() == 1
            && recording.path.file_name().is_some()
        {
            let path = dir.join(&recording.path);
            let store = Store::library(tx.root());
            let owner = Owner::Meeting(id.clone());
            if !store.awaiting_repair(&store.file(&owner)) {
                let _ = store.relocate_meeting(id, &dir);
            }
            if store.recording_mark_matches(&owner, &path)
                && cleanup::StoreRoot::open(tx.root()).is_ok_and(|root| {
                    root.is_some_and(|root| {
                        matches!(root.recording_matches(&path, recording), Ok(true))
                    })
                })
            {
                if recording.state == schema::RecordingState::Missing {
                    let mut index = Index::open(tx.root()).map_err(|_| index_problem())?;
                    if !ops::restore_recording_available(tx, &mut index, id, recording)
                        .map_err(|_| index_problem())?
                    {
                        return Err(audio_problem());
                    }
                }
                return Ok(());
            }
        }
    }
    Err(audio_problem())
}

fn publish_record_recovery(lib: &Library, job_id: &str, retained: &[cleanup::LeftItem]) {
    if retained.is_empty() {
        if let Err(error) =
            broscribe_core::activity::CleanupReceipt::RecordingRecovery.clear_for_job(lib, job_id)
        {
            tracing::warn!(
                code = error.code(),
                "could not clear obsolete recording recovery Activity receipt"
            );
        }
        return;
    }
    let message = if retained
        .iter()
        .any(|item| item.reason == cleanup::Left::UnverifiedChunk)
    {
        "Saved the recording without audio that could not be verified."
    } else if retained
        .iter()
        .any(|item| item.reason == cleanup::Left::UnverifiedStaging)
    {
        "Saved the recording and kept a previous encoded copy in place."
    } else {
        "Finished processing a recording."
    };
    if let Err(error) = broscribe_core::activity::CleanupReceipt::RecordingRecovery.publish_for_job(
        lib,
        job_id,
        message.into(),
        retained,
    ) {
        tracing::warn!(
            code = error.code(),
            "could not save the recording recovery Activity receipt"
        );
    }
}

/// Analysis passes of one job before it gives up because the Me evidence
/// each one used ([`MeEvidence`]) was revoked before it could publish.
pub(crate) const ME_EVIDENCE_PASSES: usize = 3;

/// The error of a job that ran out of [`ME_EVIDENCE_PASSES`]: Me's voice or
/// identity kept changing during `what`. Retryable; nothing was published.
pub(crate) fn me_evidence_changed(what: &str) -> Error {
    Error::Service {
        code: "me_evidence_changed",
        message: format!("Me's voice or identity kept changing during {what}; retry"),
    }
}

/// What every analysis pass of one record job shares.
#[derive(Clone, Copy)]
struct Pass<'a> {
    input: &'a RecordInput,
    provisional: bool,
    source_complete: bool,
    actual_chunk_unverified: bool,
    has_unverified_open_chunk: bool,
    current_chunks: &'a [schema::SavedPartialChunk],
    chunk_durations: &'a std::collections::BTreeMap<(TrackRole, u64), f64>,
    partial_preview: Option<&'a journal::PartialRescuePreview>,
    manifest: &'a journal::SessionManifest,
    /// The device-rate timeline the encoder streams.
    timeline: &'a Timeline,
    analysis_timeline: &'a Timeline,
    languages: &'a [LanguageSpan],
    duration: f64,
    calendar: Option<&'a [broscribe_integrations::CalendarEvent]>,
    id: &'a MeetingId,
    source_id: &'a str,
    /// This attempt's private encoded audio. Provisional passes have none.
    encoded: Option<&'a crate::import::StagedAudio>,
    evidence: &'a JournalEvidence,
    retained: &'a std::cell::RefCell<Vec<cleanup::LeftItem>>,
    known: &'a std::cell::RefCell<KnownMeetings>,
    saving: &'a dyn Fn(),
}

/// The journal's reader and calendar evidence: the exact bytes
/// [`broscribe_core::lifecycle::owned_journal_file`] proved this capture's,
/// or, in a frozen pre-upgrade journal, a file that never had a proof.
/// Anything else is left in place, reported, and never used or copied.
struct JournalEvidence {
    roster: Option<Vec<u8>>,
    captions: Option<Vec<u8>>,
    calendar: Option<Vec<u8>>,
}

fn journal_evidence(
    lib: &Library,
    input: &RecordInput,
    kept: &mut Vec<cleanup::LeftItem>,
) -> Result<JournalEvidence> {
    let dir = &input.journal_dir;
    let mut legacy = None;
    let mut read = |name: &str| -> Result<Option<Vec<u8>>> {
        let path = dir.join(name);
        if !cleanup::present(&path)? {
            return Ok(None);
        }
        if let Some((_, bytes)) = broscribe_core::lifecycle::owned_journal_file(dir, name)? {
            return Ok(Some(bytes));
        }
        let proof = cleanup::present(&cleanup::journal_proof_path(&path))?;
        if !proof && cleanup::regular_file(&path)? {
            let legacy = match legacy {
                Some(legacy) => legacy,
                None => *legacy.insert(match dir.parent() {
                    Some(root) => broscribe_core::lifecycle::journal_is_frozen_legacy(
                        lib,
                        root,
                        &input.session_id,
                    )?,
                    None => false,
                }),
            };
            if legacy {
                return cleanup::read_if_present(&path);
            }
        }
        kept.push(cleanup::LeftItem {
            path,
            reason: if proof {
                cleanup::Left::Changed
            } else {
                cleanup::Left::Unlisted
            },
        });
        Ok(None)
    };
    let roster = read("roster.json")?;
    let captions = {
        let path = dir.join("captions.jsonl");
        let _lock = if input.cutoff.is_some() && cleanup::regular_file(&path)? {
            let file = std::fs::File::open(&path).map_err(|e| Error::io_at(&path, e))?;
            file.lock_shared().map_err(|e| Error::io_at(&path, e))?;
            Some(file)
        } else {
            None
        };
        read("captions.jsonl")?
    };
    Ok(JournalEvidence {
        roster,
        captions,
        calendar: read("calendar.json")?,
    })
}

/// One analysis and publication of a record job, with the Me evidence
/// snapshot before its analysis ([`MeEvidence`]). `None`: that evidence was
/// revoked before publication, which published nothing; analyse again.
/// `recording` is the final pass' verified encoding, made by the first pass
/// that gets that far and reused by later ones.
fn publish_pass(
    env: &Env<'_>,
    models: &mut ModelSet,
    lease: &LeaseHandle,
    encoder: &dyn AudioEncoder,
    calendar_authority: &dyn CalendarAuthority,
    pass: &Pass<'_>,
    recording: &mut Option<schema::Recording>,
) -> Result<Option<(MeetingId, Option<crate::vectors::SearchPublication>)>> {
    let Pass {
        input,
        provisional,
        source_complete,
        partial_preview,
        manifest,
        timeline,
        analysis_timeline,
        languages,
        duration,
        calendar,
        id,
        source_id,
        encoded,
        evidence,
        retained: kept,
        known,
        saving,
        ..
    } = *pass;
    let model = models.embedder.model_id().to_owned();
    // On retry the publication lookup below may have discovered a
    // concurrent preview. Its ID takes precedence over our reservation.
    let mut me = {
        let known = known.borrow();
        let source = known
            .first(|m| matches_session(m, source_id, manifest.started_at))
            .map_or(id, |(_, m)| &m.id);
        MeEvidence::load(env.lib, &model, &[])?.for_meeting(source)
    };
    let [mic, system] = analysis_timeline.read_both_tracks()?;
    env.recognition(Recognition::Tracks(2));
    let setup = crate::setup_final::resolve_final_setup(
        &manifest.meta,
        &system,
        analysis_timeline.sample_rate,
    )?;
    let mut analyze = || {
        analyze_tracks_with(
            env,
            &mic,
            &system,
            analysis_timeline.sample_rate,
            setup,
            session_echo_handling(&manifest.meta),
            models,
            languages,
            &me,
        )
    };
    // On the first final pass, stream-encode and verify the device-rate
    // journal concurrently with 16 kHz echo cancellation and ML inference.
    // Both operate on disjoint inputs (`timeline` vs in-memory `mic`/`system`),
    // and the commit below still checks discard, Me-evidence and calendar fences
    // after both finish.
    let (analysis_res, encode_res) = if !provisional && recording.is_none() {
        let stage = encoded.expect("final encoding path");
        std::thread::scope(|s| {
            let encode_handle =
                s.spawn(|| encode_final(env.lib, env.decoders, lease, timeline, stage, encoder));
            let analysis_res = analyze();
            let encode_res = match encode_handle.join() {
                Ok(res) => Some(res),
                Err(payload) => std::panic::resume_unwind(payload),
            };
            (analysis_res, encode_res)
        })
    } else {
        (analyze(), None)
    };
    let (analysis, echo) = analysis_res?;
    if let Some(encoded_rec) = encode_res {
        *recording = Some(encoded_rec?);
    }
    let mut meeting = Meeting::new(
        id.clone(),
        Source::Recording,
        manifest.started_at.fixed_offset(),
    );
    meeting.source_id = Some(source_id.to_owned());
    meeting.title = manifest.meta.title.clone();
    // The start title has no edit timestamp, like a legacy User title.
    // A later explicit edit wins; an earlier pass's legacy rename is kept.
    // Detected window titles remain replaceable by the calendar.
    if meeting.title.is_some() && !manifest.meta.title_detected {
        meeting.title_source = Some(schema::TitleSource::User);
    } else {
        meeting.title_source = Some(schema::TitleSource::File);
    }
    meeting.app = manifest.meta.app.clone();
    meeting.setup = Some(setup.to_string());
    for tag in &manifest.meta.tags {
        meeting.add_tag(tag);
    }
    meeting.languages = languages.to_vec();
    meeting.duration_s = duration;
    meeting.track_pauses = manifest
        .track_pauses()
        .into_iter()
        .filter_map(|mut pause| {
            let to_s = pause.to_s.unwrap_or(duration).min(duration);
            (pause.from_s < to_s).then(|| {
                pause.to_s = Some(to_s);
                pause
            })
        })
        .collect();
    meeting.bookmarks = manifest
        .bookmarks
        .iter()
        .filter_map(|b| {
            let at_s = timeline.time_map.recording_s(b.at_ns);
            (at_s <= duration).then(|| Bookmark {
                at_s,
                label: b.label.clone(),
            })
        })
        .collect();
    meeting.notes = manifest
        .notes
        .iter()
        .filter_map(|n| {
            let at_s = timeline.time_map.recording_s(n.at_ns);
            (at_s <= duration).then(|| Note {
                at_s,
                text: n.text.clone(),
            })
        })
        .collect();
    meeting.tracks = vec![
        Track {
            id: "mic".into(),
            role: TrackRole::Mic,
        },
        Track {
            id: "system".into(),
            role: TrackRole::System,
        },
    ];
    meeting.segments = analysis.segments;
    meeting.speakers = analysis.speakers;
    let (roster, caption_names) = evidence_names(
        evidence.roster.as_deref(),
        evidence.captions.as_deref(),
        &meeting,
        setup,
    )?;
    let known_people_for_activity = env.lib.list_people()?;
    let self_names = self_names_for(&known_people_for_activity, &roster);
    let activity_mode = env.config.readers.speaker_activity_mode();
    let activity_names = if activity_mode == broscribe_core::config::UiSpeakerNaming::Off {
        Vec::new()
    } else {
        broscribe_readers::evidence::align_activity(
            evidence.captions.as_deref(),
            &meeting,
            reader_setup(setup),
            &self_names,
        )?
        .namings
    };
    // Caption and UI-activity samples come from the agreed clean speech,
    // embedded here, outside the library lock, from the tracks the recording
    // stores.
    let track_audio = |track: &str| {
        Ok(match track {
            "mic" => Some((std::borrow::Cow::Borrowed(mic.as_slice()), 0.0)),
            "system" => Some((std::borrow::Cow::Borrowed(system.as_slice()), 0.0)),
            _ => None,
        })
    };
    let caption_embeddings = crate::caption_replay::embed_caption_ranges(
        &meeting,
        &caption_names,
        models.embedder.as_ref(),
        track_audio,
    )?;
    let activity_embeddings = if activity_mode == broscribe_core::config::UiSpeakerNaming::Auto {
        crate::caption_replay::embed_activity_ranges(
            &meeting,
            &activity_names,
            models.embedder.as_ref(),
            track_audio,
        )?
    } else {
        broscribe_readers::alignment::RangeEmbeddings::new(models.embedder.model_id())
    };
    drop((mic, system));
    let known_people = env.lib.list_people()?;
    let removed: Vec<_> = manifest
        .participants
        .iter()
        .filter(|p| p.removed)
        .map(|p| p.person_ref.as_str())
        .collect();
    for participant in &manifest.participants {
        if participant.removed {
            continue;
        }
        let person_id = broscribe_core::PersonId::parse(&participant.person_ref)?;
        let known = known_people.iter().find(|p| p.id == person_id);
        meeting.participants.push(schema::Participant {
            name: participant
                .name
                .clone()
                .or_else(|| known.map(|p| p.name.clone())),
            // Only a calendar gives a row an address; theirs is in the profile.
            email: None,
            person_id: Some(person_id),
            is_self: known.is_some_and(|p| p.is_self),
            evidence: vec!["user".into()],
        });
    }
    for member in &roster {
        let matched = crate::manifest::match_person(
            &known_people,
            Some(&member.name),
            member.email.as_deref(),
        );
        if matched.is_some_and(|p| removed.contains(&p.id.as_str())) {
            continue;
        }
        if meeting.participants.iter().any(|p| {
            p.person_id
                .as_ref()
                .is_some_and(|id| matched.is_some_and(|known| known.id == *id))
        }) {
            continue;
        }
        meeting.participants.push(schema::Participant {
            name: Some(member.name.clone()),
            email: member.email.clone(),
            person_id: matched.map(|p| p.id.clone()),
            is_self: member.is_self,
            evidence: vec!["roster".into()],
        });
    }
    meeting.models = crate::import::models_used(env, &model, true);
    meeting.processing.status = if provisional {
        ProcessingStatus::Provisional
    } else {
        ProcessingStatus::Done
    };
    meeting.processing.echo_report = Some(echo_report_json(&echo)?);
    meeting.processing.missing_audio_gaps = partial_preview
        .map(|preview| preview.missing_chunks.clone())
        .unwrap_or_default();
    meeting.processing.partial_rescue_token =
        partial_preview.map(|preview| preview.preview_token.clone());
    meeting.processing.partial_rescue_chunks = if partial_preview.is_some() {
        pass.current_chunks.to_vec()
    } else {
        Vec::new()
    };
    if !provisional {
        meeting.recording.clone_from(recording);
    }
    // Inference may have used attendee hotwords: if consent changed while it
    // ran, retry without that prior instead of publishing derived metadata.
    // Query the helper outside the library lock, immediately before commit.
    if let Some(events) = calendar {
        check_calendar_authorities(events, calendar_authority)?;
        events[0].apply_to(&mut meeting);
        // Only a unique, consent-checked occurrence may link back from Today.
        meeting.calendar_occurrence = events[0].recording_policy_id();
        link_calendar_attendees(&mut meeting, &known_people, &removed);
    }
    let thresholds = env.thresholds(&model);
    let mut prepared = (!provisional)
        .then(|| encoded.expect("final encoding path").prepare())
        .transpose()?;
    lease.commit(env.lib, JobState::Running, |tx, job_dir| {
        // The discard fence, under the same lock a discard checks: a session
        // discarded meanwhile (or whose journal is gone) publishes nothing.
        broscribe_core::lifecycle::check_publication(
            tx.root(),
            &input.journal_dir,
            &input.session_id,
        )?;
        let (current_journal, _) = load_record_manifest(tx.library(), input)?;
        // Reconcile under the lock: concurrent process-now inference must
        // neither regress a final transcript nor create another meeting.
        if current_journal.started_at != manifest.started_at {
            return Err(Error::InvalidInput(
                "the recording journal was replaced".into(),
            ));
        }
        let current = session_meeting(
            &mut known.borrow_mut(),
            tx.library(),
            source_id,
            manifest.started_at,
        )?;
        let mut upgrading_partial = false;
        if let Some(current) = &current {
            if provisional && current.duration_s > meeting.duration_s {
                return Ok(Some((current.id.clone(), None)));
            }
            if current.processing.status == ProcessingStatus::Done {
                if current.processing.missing_audio_gaps.is_empty() {
                    return Ok(Some((current.id.clone(), None)));
                }
                if let Some(rescue) = &input.partial_rescue {
                    if current.processing.partial_rescue_token.as_deref()
                        == Some(rescue.preview_token.as_str())
                        && current.processing.missing_audio_gaps == rescue.missing_chunks
                    {
                        return Ok(Some((current.id.clone(), None)));
                    }
                    if !partial_upgrade_coverage_ok(
                        current,
                        &rescue.missing_chunks,
                        meeting.duration_s,
                        pass.actual_chunk_unverified,
                        pass.has_unverified_open_chunk,
                        pass.current_chunks,
                        pass.chunk_durations,
                    ) {
                        return Err(partial_rescue_regression());
                    }
                    upgrading_partial = true;
                } else if !provisional {
                    if !partial_upgrade_coverage_ok(
                        current,
                        &[],
                        meeting.duration_s,
                        pass.actual_chunk_unverified,
                        pass.has_unverified_open_chunk,
                        pass.current_chunks,
                        pass.chunk_durations,
                    ) {
                        return Err(partial_rescue_regression());
                    }
                    upgrading_partial = true;
                } else {
                    return Ok(Some((current.id.clone(), None)));
                }
            }
        }
        // Validate ALL saved user work (structural splits/merges, manual
        // transcript text edits + resulting fingerprint uniqueness, manual
        // per-line person attributions, confirmed speakers, rejections, user
        // speaker groups, not_same, summaries/actions/templates, translations)
        // BEFORE any reservation write, sample migration (`carry_review`),
        // audio move, or publication side effect.
        let upgrade_plan = if upgrading_partial {
            Some(plan_partial_upgrade(
                current.as_ref().expect("upgrading partial requires current"),
                &meeting,
            )?)
        } else {
            None
        };
        let linked = current.as_ref().map(|meeting| &meeting.id);
        let target = linked.unwrap_or(&meeting.id);
        // Check the actual target before publishing. A concurrent preview
        // can make a stored sample our own even if no voice was forgotten.
        me.source_meeting = Some(target.clone());
        if !me.still_current(tx.library())? {
            return Ok(None);
        }
        let existing_dir =
            recording_dir(tx.library(), target, manifest.started_at, current.as_ref())?;
        // The reservation can change while analysis runs. Check it before
        // carry_review migrates samples or any output is published.
        if read_record_reservation(tx.library(), lease, linked)?.as_ref() != Some(target) {
            lease.write_metadata(MEETING_ID_FILE, target.as_str().as_bytes())?;
        }
        let carried = if let Some(current) = &current {
            let pairs = carry_review(
                tx,
                current,
                &mut meeting,
                upgrade_plan.as_ref().map(|p| &p.speaker_map),
            )?;
            if let Some(plan) = upgrade_plan {
                apply_manual_transcript_edits(current, &mut meeting, &plan.edits);
                // Remap forget fences, user groups, not_same, generated
                // content (preserving marked actions & templates, marked
                // stale), hotwords, and user-added participants cleanly.
                meeting.speaker_forget_revisions = current
                    .speaker_forget_revisions
                    .iter()
                    .filter_map(|(old_id, rev)| {
                        plan.speaker_map
                            .get(old_id)
                            .map(|new_id| (*new_id, rev.clone()))
                    })
                    .collect();
                meeting.speaker_groups = plan.user_groups;
                meeting.not_same = plan.not_same;
                meeting.enrichment = plan.enrichment;
                meeting.previous_enrichment = plan.previous_enrichment;
                meeting.template_results = plan.template_results;
                meeting.previous_template_results = plan.previous_template_results;
                meeting
                    .published_generation_runs
                    .clone_from(&current.published_generation_runs);
                meeting.hotwords.clone_from(&current.hotwords);
                for prior_p in current
                    .participants
                    .iter()
                    .filter(|p| p.evidence.iter().any(|e| e == "user"))
                {
                    let existing_slot = meeting.participants.iter_mut().find(|p| {
                        (prior_p.person_id.is_some() && p.person_id == prior_p.person_id)
                            || (prior_p.email.is_some()
                                && p.email.as_deref().map(fold)
                                    == prior_p.email.as_deref().map(fold))
                            || (prior_p.name.is_some()
                                && p.name.as_deref().map(fold)
                                    == prior_p.name.as_deref().map(fold))
                    });
                    if let Some(slot) = existing_slot {
                        if !slot.evidence.iter().any(|e| e == "user") {
                            slot.evidence.push("user".into());
                        }
                        if slot.person_id.is_none() {
                            slot.person_id.clone_from(&prior_p.person_id);
                        }
                        if slot.name.is_none() {
                            slot.name.clone_from(&prior_p.name);
                        }
                        if slot.email.is_none() {
                            slot.email.clone_from(&prior_p.email);
                        }
                        slot.is_self |= prior_p.is_self;
                    } else {
                        meeting.participants.push(prior_p.clone());
                    }
                }
                // Saved edits on the published partial meeting are authoritative
                // over the frozen crashed journal (including deleted bookmarks,
                // notes, tags, and user title). Only journal entries strictly
                // beyond the previously saved duration can be newly added.
                let new_notes: Vec<Note> = meeting
                    .notes
                    .iter()
                    .filter(|note| note.at_s > current.duration_s + 1e-6)
                    .cloned()
                    .collect();
                meeting.notes = current.notes.clone();
                for note in new_notes {
                    if !meeting.notes.contains(&note) {
                        meeting.notes.push(note);
                    }
                }
                let new_bookmarks: Vec<Bookmark> = meeting
                    .bookmarks
                    .iter()
                    .filter(|bookmark| bookmark.at_s > current.duration_s + 1e-6)
                    .cloned()
                    .collect();
                meeting.bookmarks = current.bookmarks.clone();
                for bookmark in new_bookmarks {
                    if !meeting.bookmarks.contains(&bookmark) {
                        meeting.bookmarks.push(bookmark);
                    }
                }
                meeting.title = current.title.clone();
                meeting.title_source = current.title_source;
                meeting.title_set_at = current.title_set_at;
                meeting.tags = current.tags.clone();
                meeting.tags_removed = current.tags_removed.clone();
                meeting.created_at = current.created_at;
                if let (Some(old_rec), Some(new_rec)) =
                    (&current.recording, meeting.recording.as_mut())
                    && old_rec.retention_override.is_some()
                {
                    new_rec.retention_override = old_rec.retention_override;
                }
            }
            Some(pairs)
        } else {
            None
        };
        // A merge can retire a profile before or during this pass. Keep
        // explicit attendance linked to the surviving profile when possible.
        for participant in &mut meeting.participants {
            let Some(id) = participant
                .person_id
                .as_ref()
                .filter(|id| !tx.library().person_dir(id).is_dir())
            else {
                continue;
            };
            if let Some(person) = ops::resolve_merged_person(tx.library(), id)? {
                participant.name.get_or_insert(person.name);
                participant.is_self = person.is_self;
                participant.person_id = Some(person.id);
            } else {
                participant.is_self = false;
                participant.person_id = None;
                participant.email = None;
            }
        }
        // The calendar snapshot still has the address of someone forgotten
        // since the start, whose name can be linked to a namesake now, also on
        // a row that has another name of that namesake.
        let people = tx.people_lookup()?;
        let invited = calendar.map_or(&[][..], |events| &events[0].attendees);
        // A damaged list waits in Activity, but the recording is saved.
        let leaving = ops::people_leaving(tx.library()).unwrap_or_else(|error| {
            tracing::warn!(
                code = error.code(),
                "The pending removal list couldn't be read. Saving the recording without it."
            );
            Default::default()
        });
        for participant in &mut meeting.participants {
            if participant.person_id.is_none() && participant.email.is_none() {
                continue;
            }
            // Without its mark nobody knows, and the recording is saved.
            let forgotten = |address, name| {
                let since = meeting.started_at;
                ops::person_forgotten_since(tx.library(), &leaving, since, address, name)
                    .unwrap_or_else(|error| {
                        tracing::warn!(
                            code = error.code(),
                            "A forget mark couldn't be read. Saving the recording without the address or link it may be about."
                        );
                        true
                    })
            };
            let address = participant.email.as_deref();
            let same = |email: &String| address.is_some_and(|a| fold(email) == fold(a));
            let linked = participant.person_id.as_ref().and_then(|id| people.get(id));
            let by_name = !linked.is_some_and(|person| person.emails.iter().any(same));
            let own_name = participant.name.as_deref().filter(|_| by_name);
            let guests = invited
                .iter()
                .filter(|a| a.email.as_ref().is_some_and(same));
            let names = guests.map(|a| a.name.as_deref().filter(|_| by_name));
            let mut address_gone = false;
            if address.is_some() {
                for name in names
                    .chain([own_name])
                    .collect::<std::collections::BTreeSet<_>>()
                {
                    address_gone |= forgotten(address, name);
                }
            }
            // Unless the user chose that person, or is that person.
            let only = |kinds: &[&str]| {
                let mut evidence = participant.evidence.iter();
                evidence.all(|e| kinds.contains(&e.as_str()))
            };
            let link_gone = by_name
                && !participant.is_self
                && (address_gone && only(&["calendar"])
                    || only(&["calendar", "roster"]) && forgotten(None, own_name));
            if address_gone {
                participant.email = None;
            }
            if link_gone {
                participant.person_id = None;
            }
        }
        if !upgrading_partial {
            // The user's latest title for the session, read under the lock that
            // every title edit takes: the newest explicit edit wins.
            let (title, kept_title) = broscribe_core::lifecycle::recording_title(
                tx.library(),
                &input.journal_dir,
                &input.session_id,
            );
            pass.retained.borrow_mut().extend(kept_title);
            if let Some(title) = title {
                meeting.offer_user_title(&title.title, title.set_at);
            }
            // Tag edits reach the journal before the library: reconcile this
            // job's tags with the journal as it is now, not as the job read it
            // at start, so a tag removed while inference ran stays removed (in
            // `tags_removed`, which later passes keep). Only tags of the
            // session are touched; tags set on the meeting itself stay.
            for tag in &manifest.meta.tags {
                if !current_journal
                    .meta
                    .tags
                    .iter()
                    .any(|t| fold(t) == fold(tag))
                {
                    meeting.remove_tag(tag);
                }
            }
            for tag in &current_journal.meta.tags {
                if !manifest.meta.tags.iter().any(|t| fold(t) == fold(tag)) {
                    meeting.add_tag(tag);
                }
            }
        }
        crate::live_identity::apply_session_or_existing_decisions(
            tx,
            &mut meeting,
            &input.session_id,
            if upgrading_partial {
                current
                    .as_ref()
                    .map(|c| c.live_attributions.as_slice())
                    .unwrap_or(&[])
            } else {
                &[]
            },
            analysis_timeline,
        )?;
        // The meeting folder is created and the audio moved into it only
        // right before `meeting.json` is saved (below).
        // Resolve remote and room speakers through the regular identity resolver.
        // Non-room mic labels are segment-verified above and must not be replaced
        // by a track-wide centroid or inferred name for Unknown (mic).
        let mic_speakers: Vec<_> = if setup.is_room() {
            Vec::new()
        } else {
            meeting
                .speakers
                .iter()
                .filter(|s| s.track == "mic")
                .cloned()
                .collect()
        };
        let before: Vec<_> = meeting
            .speakers
            .iter()
            .map(|s| (s.id, ops::SpeakerState::of(s)))
            .collect();
        let people = ops::load_person_samples(tx.library(), &model)?;
        if people.is_degraded()
            && let (Some(previous), Some(pairs)) = (&current, carried)
        {
            carry_caption_challenges(tx.library(), &people, previous, &mut meeting, pairs, !caption_names.is_empty())?;
        }
        let roster_people =
            meeting.roster_person_ids(env.config.calendar.invitees_for_suggestions());
        ops::resolve_meeting_for_publication(
            &mut meeting,
            &model,
            &people,
            thresholds.as_ref(),
            Some(&roster_people),
            !caption_names.is_empty(),
        )?;
        for speaker in mic_speakers {
            if let Some(s) = meeting.speaker_mut(speaker.id) {
                *s = speaker;
            }
        }
        let mut index = Index::open(tx.root())?;
        let people_now = tx.library().list_people()?;
        let caption_names = crate::caption_replay::drop_forgotten(
            tx.library(),
            &people_now,
            &meeting,
            &roster,
            &caption_names,
        )?;
        let activity_names = crate::caption_replay::drop_forgotten_activity(
            tx.library(),
            &people_now,
            &meeting,
            &roster,
            &activity_names,
        )?;
        apply_caption_names(
            tx,
            &mut index,
            &mut meeting,
            &roster,
            &caption_names,
            &speaking_votes(activity_mode, &activity_names),
            &caption_embeddings,
        )?;
        apply_activity_names(
            tx,
            &mut index,
            &mut meeting,
            &roster,
            &activity_names,
            &activity_embeddings,
            activity_mode,
        )?;
        ops::guard_automatic_names(&mut meeting);
        // The final pass groups over-split voices once names are known
        // (caption-proven speakers count as confirmed), before weak samples
        // are synced, so a grouped member teaches no weak sample.
        let mut recheck = false;
        if !provisional {
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &env.config.live)?;
            let proven = ops::caption_proven(tx.library(), &meeting)?;
            ops::apply_auto_groups(&mut meeting, &model, thresholds.as_ref(), &proven)?;
            // A kept speaker never stays named as someone a member rejected.
            (_, recheck) = ops::resolve_rejected_kept(
                &mut meeting,
                &model,
                &people,
                thresholds.as_ref(),
                Some(&roster_people),
                !caption_names.is_empty(),
            )?;
            ops::guard_automatic_names(&mut meeting);
            ops::reconcile_live_speakers(tx.library(), &mut meeting, &env.config.live)?;
        }
        let changes = crate::caption_replay::speaker_changes(&meeting, before);
        ops::sync_weak_samples(tx, &meeting, &changes)?;
        let dir = match existing_dir {
            Some(dir) => dir,
            None => tx.create_meeting_dir(&meeting)?,
        };
        // What this session created is the meeting's from now on.
        let ledger = broscribe_core::ledger::Store::library(tx.root());
        let owner = broscribe_core::ledger::Owner::Meeting(meeting.id.clone());
        ledger.relocate_meeting(&meeting.id, &dir)?;
        ledger.adopt(&input.session_id, &meeting.id)?;
        if let Some(journals) = input.journal_dir.parent() {
            broscribe_core::ledger::Store::journal(journals, tx.root())
                .adopt(&input.session_id, &meeting.id)?;
        }
        let mut prior_partial_audio: Option<(std::path::PathBuf, schema::Recording)> = None;
        if !provisional {
            prior_partial_audio = upgrading_partial
                .then(|| {
                    current
                        .as_ref()
                        .and_then(|c| c.recording.as_ref())
                        .filter(|r| {
                            r.handling != Handling::Reference
                                && r.path.components().count() == 1
                                && r.path.file_name().is_some()
                        })
                        .map(|r| (dir.join(&r.path), r.clone()))
                })
                .flatten();
            let recording = meeting.recording.as_mut().expect("final recording");
            let stage = encoded.expect("final encoding path");
            let mut retained = kept.borrow_mut();
            let mark = stage.mark().expect("marked final encoding");
            for slot in 1.. {
                let name = if slot == 1 {
                    format!("audio.{}", encoder.extension())
                } else {
                    format!("audio-{slot}.{}", encoder.extension())
                };
                let audio = dir.join(&name);
                use broscribe_core::ledger::Kind;
                let same = ledger
                    .current_mark(&owner, &audio, Kind::Recording)
                    .as_ref()
                    == Some(mark)
                    && file_sha256(&audio).is_ok_and(|(sha, bytes)| {
                        sha == recording.sha256 && bytes == recording.bytes
                    });
                if same {
                    recording.path = name.into();
                    break;
                }
                if let Some(published_id) = prepared
                    .as_mut()
                    .expect("prepared final encoding")
                    .publish(&audio)?
                {
                    ledger.record_owned_mark(
                        &owner,
                        &audio,
                        Kind::Recording,
                        mark.clone(),
                        published_id,
                    )?;
                    recording.path = name.into();
                    break;
                }
                if prior_partial_audio
                    .as_ref()
                    .map(|(path, _)| path.as_path())
                    != Some(audio.as_path())
                {
                    retained.push(cleanup::LeftItem {
                        path: audio,
                        reason: cleanup::Left::Unlisted,
                    });
                }
            }
            let delete_after = broscribe_core::retention::delete_after(&meeting, env.config);
            if let Some(rec) = meeting.recording.as_mut() {
                rec.delete_after = delete_after;
            }
            prepared.take();
            let job = Queue::open(tx.root())?.get(lease.id())?;
            if source_complete {
                for item in broscribe_core::queue::unverified_staging(&job, job_dir)? {
                    if !retained.contains(&item) {
                        retained.push(item);
                    }
                }
            } else {
                for item in broscribe_core::queue::existing_recovery_stages(
                    &job,
                    job_dir,
                    encoded.map(|s| s.path.as_path()),
                )? {
                    if !retained.contains(&item) {
                        retained.push(item);
                    }
                }
            }
            for (name, bytes) in [
                ("roster.json", &evidence.roster),
                ("captions.jsonl", &evidence.captions),
            ] {
                if let Some(bytes) = bytes {
                    let dest = dir.join(name);
                    use broscribe_core::ledger::{Kind, check_file_write, full_bytes_mark};
                    let before = ledger.current_mark(&owner, &dest, Kind::Sidecar);
                    match broscribe_core::fsutil::write_atomic_checked(&dest, bytes, || {
                        check_file_write(&dest, before.as_ref())
                    }) {
                        Ok(()) => ledger.record_mark(
                            &owner,
                            &dest,
                            Kind::Sidecar,
                            full_bytes_mark(bytes),
                        )?,
                        Err(Error::AlreadyExists(_)) => {
                            let listed = ledger.read(&owner)?.is_some_and(|files| {
                                files
                                    .entries
                                    .iter()
                                    .any(|entry| ledger.resolve(entry) == dest)
                            });
                            retained.push(cleanup::LeftItem {
                                path: dest,
                                reason: if listed {
                                    cleanup::Left::Changed
                                } else {
                                    cleanup::Left::Unlisted
                                },
                            });
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            if let Some(rescue) = &input.partial_rescue {
                lease.set_partial_rescue_saved_token_in(tx, Some(rescue.preview_token.clone()))?;
            }
            lease.record_recovery_state_in(tx, &retained, source_complete)?;
            crate::batch::failpoint(crate::batch::FailPoint::RecordAfterRename)?;
            ops::sync_live_promotions(tx, current.as_ref(), &meeting, &model)?;
            saving();
        }
        let publication = if provisional {
            None
        } else {
            let revision = broscribe_core::publication::TranscriptRevision::capture(&meeting)?;
            if recheck {
                broscribe_core::learning::request_for_publication(tx, &model, &revision)?;
            }
            Some(revision)
        };
        if current.is_some() {
            tx.save_meeting(&meeting)?;
        } else {
            tx.save_recovered_meeting(&meeting, dir.clone())?;
        }
        // The meeting holds the decisions now; the sidecar goes with a full
        // final commit (both provisional passes and partial rescues preserve
        // it so a later full recovery can remap live decisions cleanly).
        if !provisional {
            if input.partial_rescue.is_none()
                && let Some(kept_sidecar) = broscribe_core::live_identity::remove_consumed_sidecar(
                    tx.root(),
                    &input.session_id,
                    &meeting,
                )?
            {
                let mut retained = kept.borrow_mut();
                if !retained.contains(&kept_sidecar) {
                    retained.push(kept_sidecar);
                }
            }
            crate::batch::failpoint(crate::batch::FailPoint::RecordBeforeIndex)?;
        }
        index.upsert_meeting(tx, &meeting)?;
        if let Some((prior_path, prior_rec)) = prior_partial_audio
            && let Some(rec) = &meeting.recording
            && prior_path != dir.join(&rec.path)
        {
            let can_remove_prior_partial = if input.partial_rescue.is_none() {
                source_complete
                    && !pass.actual_chunk_unverified
                    && !pass.has_unverified_open_chunk
            } else {
                !pass.actual_chunk_unverified
                    && !pass.has_unverified_open_chunk
                    && current.as_ref().is_some_and(|prior| {
                        schema::partial_rescue_chunks_preserved(
                            &prior.processing.partial_rescue_chunks,
                            pass.current_chunks,
                        )
                    })
            };
            let removed = can_remove_prior_partial
                && ledger
                    .current_entry(&owner, &prior_path, broscribe_core::ledger::Kind::Recording)
                    .filter(|entry| entry.mark.is_full_content())
                    .and_then(|entry| {
                        let expected_id = entry
                            .file_id
                            .as_deref()
                            .and_then(cleanup::FileIdentity::from_journal)?;
                        Some((entry.mark, expected_id))
                    })
                    .is_some_and(|(mark, expected_id)| {
                        cleanup::StoreRoot::open(tx.root())
                            .ok()
                            .flatten()
                            .is_some_and(|store| {
                                matches!(store.recording_matches(&prior_path, &prior_rec), Ok(true))
                                    && matches!(
                                        store.remove_owned_file(&prior_path, &mark, expected_id),
                                        Ok(true)
                                    )
                            })
                    });
            if !removed && cleanup::present_or_unknown(&prior_path) {
                let mut retained = kept.borrow_mut();
                let item = cleanup::LeftItem {
                    path: prior_path,
                    reason: cleanup::Left::UnverifiedStaging,
                };
                if !retained.contains(&item) {
                    retained.push(item);
                }
                lease.record_recovery_state_in(tx, &retained, source_complete)?;
            }
        }
        Ok(Some((meeting.id, publication)))
    })
}

fn matches_session(
    m: &crate::finish::KnownMeeting,
    source_id: &str,
    started: chrono::DateTime<chrono::Utc>,
) -> bool {
    m.source == Source::Recording
        && m.source_id.as_deref() == Some(source_id)
        && m.started_at == started
}

/// The recording meeting of session `source_id`. An unreadable meeting file
/// of another meeting is skipped; one whose folder starts with the session's
/// start minute (`started`) may be this session's own meeting, so the lookup
/// fails rather than publishing a second meeting for the session.
fn session_meeting(
    known: &mut KnownMeetings,
    lib: &Library,
    source_id: &str,
    started: chrono::DateTime<chrono::Utc>,
) -> Result<Option<Meeting>> {
    let prefix = started.format("%Y-%m-%d-%H%M").to_string();
    known.find(
        lib,
        |m| matches_session(m, source_id, started),
        |dir| {
            Ok(dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.starts_with(&prefix))
                .then_some(Suspicion::Named))
        },
    )
}

/// Check every claim to the reserved ID under the publication lock. An
/// interrupted save before the canonical record can reuse its original folder.
fn recording_dir(
    lib: &Library,
    id: &MeetingId,
    started: chrono::DateTime<chrono::Utc>,
    current: Option<&Meeting>,
) -> Result<Option<std::path::PathBuf>> {
    use broscribe_core::{lifecycle::meeting_id_of_folder, paths};

    let expected = lib
        .root()
        .join(paths::meeting_rel_dir(&started.fixed_offset(), None, id));
    let minute = started.format("%Y-%m-%d-%H%M-").to_string();
    let folders: Vec<_> = lib
        .list_meeting_folders()?
        .into_iter()
        .filter(|dir| meeting_id_of_folder(dir).as_ref() == Some(id))
        .collect();
    match folders.as_slice() {
        [] if current.is_none() => Ok(None),
        [] => lib.meeting_dir(id).map(Some),
        [dir] if current.is_some() && lib.load_meeting_candidate(dir)?.as_ref() == current => {
            Ok(Some(dir.clone()))
        }
        [dir]
            if current.is_none()
                && dir.parent() == expected.parent()
                && dir
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&minute))
                && !cleanup::present(&dir.join(paths::MEETING_JSON))?
                && !cleanup::present(&dir.join(paths::MEETING_MD))? =>
        {
            Ok(Some(dir.clone()))
        }
        _ => {
            let conflicts = folders
                .iter()
                .map(|dir| dir.display().to_string())
                .collect::<Vec<_>>()
                .join("\n");
            Err(Error::Service {
                code: "recording_reservation_unmatched",
                message: format!(
                    "{} The recording audio was kept.\n{conflicts}",
                    broscribe_ipc::recording_words::RECORDING_FOLDER_CONFLICT,
                ),
            })
        }
    }
}

/// Marks the output as soon as the encoder completes, before verification
/// and the meeting commit.
fn encode_final(
    lib: &Library,
    decoders: &broscribe_platform::DecoderChain,
    lease: &LeaseHandle,
    timeline: &Timeline,
    stage: &crate::import::StagedAudio,
    encoder: &dyn AudioEncoder,
) -> Result<schema::Recording> {
    // Written in a private folder; the stage is that very file, marked
    // through its own handle ([`crate::import::StagedAudio::encode_preserving_private`]).
    let mut report = stage
        .encode_preserving_private(lib, lease, |out| finalize::encode(timeline, out, encoder))?;
    report.path.clone_from(&stage.path);
    finalize::verify(decoders, &report)?;
    let (sha, bytes) = stage.sha256()?;
    Ok(crate::import::recording(
        &stage.path,
        &sha,
        bytes,
        Handling::Copy,
        encoder.extension(),
    ))
}

/// Maximum timing difference (seconds) when mapping a manually edited segment
/// onto an identical original ASR segment during a partial-recording upgrade.
const MANUAL_EDIT_TIME_TOLERANCE_S: f64 = 0.05;

fn upgrade_edits_ambiguous() -> Error {
    Error::Service {
        code: broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS,
        message: broscribe_core::activity::RECORDING_UPGRADE_EDITS_AMBIGUOUS_CAUSE.into(),
    }
}

fn partial_rescue_regression() -> Error {
    Error::Service {
        code: broscribe_ipc::recording_words::PARTIAL_RESCUE_REGRESSION,
        message: broscribe_core::activity::PARTIAL_RESCUE_REGRESSION_CAUSE.into(),
    }
}

/// Checks whether a candidate upgrade (partial or full) over a saved partial
/// meeting strictly preserves every previously verified chunk and does not
/// replace missing or corrupted audio with silence.
fn partial_upgrade_coverage_ok(
    current: &Meeting,
    next_gaps: &[schema::MissingAudioGap],
    next_duration_s: f64,
    actual_chunk_unverified: bool,
    has_unverified_open_chunk: bool,
    current_chunks: &[schema::SavedPartialChunk],
    chunk_durations: &std::collections::BTreeMap<(TrackRole, u64), f64>,
) -> bool {
    if actual_chunk_unverified || has_unverified_open_chunk {
        return false;
    }
    if !schema::partial_rescue_chunks_preserved(
        &current.processing.partial_rescue_chunks,
        current_chunks,
    ) {
        return false;
    }
    if next_gaps.is_empty() {
        if next_duration_s + 0.05 < current.duration_s {
            return false;
        }
        // Every previously disclosed gap with a checkpoint-proven minimum
        // duration must now be present at least at that verified length.
        for gap in &current.processing.missing_audio_gaps {
            let Some(&dur) = chunk_durations.get(&(gap.track, gap.seq)) else {
                return false;
            };
            if let Some(min_s) = gap.known_min_duration_s
                && dur + 0.01 < min_s
            {
                return false;
            }
        }
        return true;
    }
    schema::partial_rescue_is_strict_improvement(
        &current.processing.missing_audio_gaps,
        next_gaps,
        current.duration_s,
        next_duration_s,
    )
}

/// Clears stale `Left::UnverifiedChunk` recovery items and obsolete
/// `RecordingRecovery` receipts when an upgrade failed for an edit conflict or
/// regression with verified audio, so the UI never displays a contradictory
/// "audio could not be verified" diagnostic.
fn clear_stale_unverified_chunk_recovery(lib: &Library, lease: &LeaseHandle) {
    let Ok(queue) = Queue::open(lib.root()) else {
        return;
    };
    let Ok(job) = queue.get(lease.id()) else {
        return;
    };
    let filtered: Vec<cleanup::LeftItem> = job
        .recording_recovery
        .iter()
        .filter(|item| item.reason != cleanup::Left::UnverifiedChunk)
        .cloned()
        .collect();
    if filtered != job.recording_recovery
        && let Err(err) = lease.record_recovery(lib, &filtered)
    {
        tracing::warn!(
            code = err.code(),
            "could not clear stale unverified-chunk recovery items"
        );
    }
    let has_stages = broscribe_core::queue::existing_recovery_stages(&job, &lease.job_dir(), None)
        .map(|stages| !stages.is_empty())
        .unwrap_or(true);
    if filtered.is_empty()
        && !has_stages
        && let Err(err) = broscribe_core::activity::CleanupReceipt::RecordingRecovery
            .clear_for_job(lib, lease.id().as_str())
    {
        tracing::warn!(
            code = err.code(),
            "could not clear stale recording recovery Activity receipt"
        );
    }
}

#[derive(Default)]
struct PlannedManualEdits {
    text_edits: Vec<(usize, usize)>,
    utterance_people: Vec<(usize, usize)>,
}

struct PlannedPartialUpgrade {
    edits: PlannedManualEdits,
    speaker_map: std::collections::BTreeMap<SpeakerId, SpeakerId>,
    user_groups: Vec<schema::SpeakerGroup>,
    not_same: Vec<[SpeakerId; 2]>,
    enrichment: Option<schema::Enrichment>,
    previous_enrichment: Option<schema::Enrichment>,
    template_results: Vec<schema::TemplateResult>,
    previous_template_results: std::collections::BTreeMap<String, schema::TemplateResult>,
}

/// Validates that ALL saved user work on a published partial meeting can be
/// carried onto `new` without loss or heuristics; refuses conservatively with
/// `recording_upgrade_edits_ambiguous` before any side effect on any doubt.
fn plan_partial_upgrade(old: &Meeting, new: &Meeting) -> Result<PlannedPartialUpgrade> {
    if old.processing.transcript_structure_edited || !old.translations.is_empty() {
        return Err(upgrade_edits_ambiguous());
    }
    let edits = plan_manual_transcript_edits(old, new)?;
    let speaker_map = compute_strict_speaker_map(old, new);
    for sp in &old.speakers {
        let protected = (sp.assignment == Assignment::Confirmed && sp.live_promotion.is_none())
            || !sp.rejected_person_ids.is_empty()
            || sp.live_speaker_override
            || sp.review_dismissed_at.is_some()
            || old.speaker_forget_revisions.contains_key(&sp.id)
            || old
                .speaker_groups
                .iter()
                .any(|g| g.origin == schema::GroupOrigin::User && g.contains(sp.id))
            || old.not_same.iter().any(|pair| pair.contains(&sp.id));
        if protected && !speaker_map.contains_key(&sp.id) {
            return Err(upgrade_edits_ambiguous());
        }
    }
    let mut user_groups = Vec::new();
    for g in old
        .speaker_groups
        .iter()
        .filter(|g| g.origin == schema::GroupOrigin::User)
    {
        let kept = *speaker_map
            .get(&g.kept)
            .ok_or_else(upgrade_edits_ambiguous)?;
        let mut members = Vec::with_capacity(g.members.len());
        for m in &g.members {
            let mapped = *speaker_map.get(m).ok_or_else(upgrade_edits_ambiguous)?;
            if mapped == kept {
                return Err(upgrade_edits_ambiguous());
            }
            members.push(mapped);
        }
        members.sort();
        members.dedup();
        if members.len() != g.members.len() {
            return Err(upgrade_edits_ambiguous());
        }
        user_groups.push(schema::SpeakerGroup {
            id: schema::SpeakerGroup::id_for(kept),
            kept,
            members,
            origin: g.origin,
            at: g.at,
        });
    }
    let mut not_same = Vec::with_capacity(old.not_same.len());
    for &[a, b] in &old.not_same {
        let na = *speaker_map.get(&a).ok_or_else(upgrade_edits_ambiguous)?;
        let nb = *speaker_map.get(&b).ok_or_else(upgrade_edits_ambiguous)?;
        if na == nb {
            return Err(upgrade_edits_ambiguous());
        }
        not_same.push([na.min(nb), na.max(nb)]);
    }
    not_same.sort();
    not_same.dedup();
    if !user_groups.is_empty() || !not_same.is_empty() {
        let mut trial = new.clone();
        for old_sp in &old.speakers {
            if let Some(&new_id) = speaker_map.get(&old_sp.id)
                && let Some(sp) = trial.speaker_mut(new_id)
            {
                sp.rejected_person_ids = old_sp.rejected_person_ids.clone();
                if old_sp.assignment == Assignment::Confirmed && old_sp.live_promotion.is_none() {
                    sp.assignment = Assignment::Confirmed;
                    sp.person_id = old_sp.person_id.clone();
                }
            }
        }
        trial.speaker_groups = user_groups.clone();
        trial.not_same = not_same.clone();
        if ops::check_overlay(&trial, None).is_err() {
            return Err(upgrade_edits_ambiguous());
        }
    }
    let map_fn = |s: SpeakerId| speaker_map.get(&s).copied();
    let mut enrichment = old.enrichment.clone();
    if let Some(e) = enrichment.as_mut() {
        if !crate::enrich::remap_speakers(e, &map_fn).is_empty() {
            return Err(upgrade_edits_ambiguous());
        }
        e.stale = true;
    }
    let mut previous_enrichment = old.previous_enrichment.clone();
    if let Some(e) = previous_enrichment.as_mut() {
        if !crate::enrich::remap_speakers(e, &map_fn).is_empty() {
            return Err(upgrade_edits_ambiguous());
        }
        e.stale = true;
    }
    let mut template_results = old.template_results.clone();
    for r in &mut template_results {
        if !crate::enrich::remap_speakers(r, &map_fn).is_empty() {
            return Err(upgrade_edits_ambiguous());
        }
        r.stale = true;
    }
    let mut previous_template_results = old.previous_template_results.clone();
    for r in previous_template_results.values_mut() {
        if !crate::enrich::remap_speakers(r, &map_fn).is_empty() {
            return Err(upgrade_edits_ambiguous());
        }
        r.stale = true;
    }
    Ok(PlannedPartialUpgrade {
        edits,
        speaker_map,
        user_groups,
        not_same,
        enrichment,
        previous_enrichment,
        template_results,
        previous_template_results,
    })
}

/// Strict 1-to-1 overlap mapping from `old.speakers` to `new.speakers` on the
/// same track: rejects speakers split across multiple new speakers or merged
/// from multiple old speakers.
fn compute_strict_speaker_map(
    old: &Meeting,
    new: &Meeting,
) -> std::collections::BTreeMap<SpeakerId, SpeakerId> {
    let earlier = IntervalIndex::new(
        old.segments
            .iter()
            .filter_map(|s| s.speaker.map(|id| (s.start, s.end, id)))
            .collect(),
    );
    let mut overlaps: std::collections::BTreeMap<(SpeakerId, SpeakerId), f64> =
        std::collections::BTreeMap::new();
    for span in &new.segments {
        let Some(new_id) = span.speaker else {
            continue;
        };
        let Some(new_track) = new.speaker(new_id).map(|s| s.track.as_str()) else {
            continue;
        };
        for &(start, end, old_id) in earlier.touching(span.start, span.end) {
            if old.speaker(old_id).map(|s| s.track.as_str()) != Some(new_track) {
                continue;
            }
            let ov = (end.min(span.end) - start.max(span.start)).max(0.0);
            if ov > 0.0 {
                *overlaps.entry((old_id, new_id)).or_default() += ov;
            }
        }
    }
    let mut prior_talk: std::collections::BTreeMap<SpeakerId, f64> =
        std::collections::BTreeMap::new();
    for s in &old.segments {
        if let Some(id) = s.speaker {
            *prior_talk.entry(id).or_default() += (s.end - s.start).max(0.0);
        }
    }
    let mut out = std::collections::BTreeMap::new();
    let mut claimed_new = std::collections::BTreeSet::new();
    for old_sp in &old.speakers {
        let talk = prior_talk.get(&old_sp.id).copied().unwrap_or(0.0);
        if talk <= 0.0 {
            continue;
        }
        let mut candidates: Vec<(SpeakerId, f64)> = overlaps
            .iter()
            .filter(|((o, _), _)| *o == old_sp.id)
            .map(|((_, n), &ov)| (*n, ov))
            .collect();
        candidates.sort_by(|a, b| b.1.total_cmp(&a.1));
        let Some(&(best_new, best_ov)) = candidates.first() else {
            continue;
        };
        let other_new_ov: f64 = candidates.iter().skip(1).map(|(_, ov)| *ov).sum();
        if best_ov < talk * 0.8 || other_new_ov > 0.05 {
            continue;
        }
        let other_old_on_new: f64 = overlaps
            .iter()
            .filter(|((o, n), _)| *n == best_new && *o != old_sp.id)
            .map(|(_, &ov)| ov)
            .sum();
        let total_old_on_new = best_ov + other_old_on_new;
        if other_old_on_new > 0.05
            || other_old_on_new >= best_ov
            || best_ov < total_old_on_new * 0.8
            || !claimed_new.insert(best_new)
        {
            continue;
        }
        out.insert(old_sp.id, best_new);
    }
    out
}

/// Strictly validates that every manually edited segment (`original_text`
/// present) and every manual per-line person attribution (`utterance_people`
/// with `live_decision.is_none()`) in `old` maps 1-to-1 onto a unique segment
/// in `new` with the same track, matching text, and start/end within 50 ms,
/// and that no edited or attributed segment collides in resulting fingerprint
/// with any other segment in `new` (including unedited segments).
/// Never approximates, transfers an edit to another utterance, or blocks on
/// automatic/live identification.
fn plan_manual_transcript_edits(old: &Meeting, new: &Meeting) -> Result<PlannedManualEdits> {
    // Match in both directions. An untouched line can be the true source
    // of the only new candidate for a short, repeated utterance.
    let same_words = |before: &schema::Segment, after: &schema::Segment| {
        before.track == after.track
            && before.original_text.as_deref().unwrap_or(&before.text) == after.text
    };
    let close = |a: &schema::Segment, b: &schema::Segment| {
        (a.start - b.start).abs() <= MANUAL_EDIT_TIME_TOLERANCE_S
            && (a.end - b.end).abs() <= MANUAL_EDIT_TIME_TOLERANCE_S
    };
    // Compare at journal precision so rounding cannot break a tie.
    let overlap_ns = |a: &schema::Segment, b: &schema::Segment| {
        ((a.end.min(b.end) - a.start.max(b.start)) * 1e9).round()
    };
    let destination = |before: &schema::Segment| {
        let (idx, after) = new
            .segments
            .iter()
            .enumerate()
            .find(|(_, s)| close(before, s) && same_words(before, s))
            .ok_or_else(upgrade_edits_ambiguous)?;
        // A longer repetition may overlap more even with an endpoint outside 50 ms.
        let shared = overlap_ns(before, after);
        let competes = |a: &schema::Segment, b: &schema::Segment| {
            same_words(a, b) && (close(a, b) || overlap_ns(a, b) >= shared)
        };
        if shared <= 0.0
            || old
                .segments
                .iter()
                .filter(|s| competes(s, after))
                .nth(1)
                .is_some()
            || new
                .segments
                .iter()
                .filter(|s| competes(before, s))
                .nth(1)
                .is_some()
        {
            return Err(upgrade_edits_ambiguous());
        }
        Ok(idx)
    };
    let mut text_edits = Vec::new();
    for (idx, seg) in old.segments.iter().enumerate() {
        if seg.original_text.is_some() {
            text_edits.push((idx, destination(seg)?));
        }
    }
    let mut claimed_attr = vec![false; new.segments.len()];
    let mut utterance_people = Vec::new();
    for (up_idx, up) in old.utterance_people.iter().enumerate() {
        if up.live_decision.is_some() {
            continue;
        }
        // The attribution identifies a saved line exactly, including any text edit.
        let mut sources = old.segments.iter().filter(|seg| {
            seg.track == up.track
                && seg.start.to_bits() == up.start.to_bits()
                && seg.end.to_bits() == up.end.to_bits()
                && schema::sha256_hex(seg.text.as_bytes()) == up.text_sha256
        });
        let new_idx = destination(sources.next().ok_or_else(upgrade_edits_ambiguous)?)?;
        if sources.next().is_some() || claimed_attr[new_idx] {
            return Err(upgrade_edits_ambiguous());
        }
        claimed_attr[new_idx] = true;
        utterance_people.push((up_idx, new_idx));
    }
    // Reject any collision in resulting fingerprints after applying text edits
    // across ALL segments in `new` (including unedited segments), matching
    // `ops::edit_transcript_text` so a line attribution can never spill onto
    // another segment.
    if !text_edits.is_empty() || !utterance_people.is_empty() {
        let mut final_text_by_new: std::collections::HashMap<usize, &str> =
            std::collections::HashMap::with_capacity(text_edits.len());
        for &(old_idx, new_idx) in &text_edits {
            final_text_by_new.insert(new_idx, old.segments[old_idx].text.as_str());
        }
        let mut resulting_counts: std::collections::HashMap<(String, u64, u64, String), usize> =
            std::collections::HashMap::with_capacity(new.segments.len());
        for (new_idx, seg) in new.segments.iter().enumerate() {
            let text = final_text_by_new
                .get(&new_idx)
                .copied()
                .unwrap_or(seg.text.as_str());
            let key = (
                seg.track.clone(),
                seg.start.to_bits(),
                seg.end.to_bits(),
                schema::sha256_hex(text.as_bytes()),
            );
            *resulting_counts.entry(key).or_default() += 1;
        }
        for new_idx in text_edits
            .iter()
            .map(|&(_, idx)| idx)
            .chain(utterance_people.iter().map(|&(_, idx)| idx))
        {
            let seg = &new.segments[new_idx];
            let text = final_text_by_new
                .get(&new_idx)
                .copied()
                .unwrap_or(seg.text.as_str());
            let key = (
                seg.track.clone(),
                seg.start.to_bits(),
                seg.end.to_bits(),
                schema::sha256_hex(text.as_bytes()),
            );
            if resulting_counts.get(&key).copied().unwrap_or(0) != 1 {
                return Err(upgrade_edits_ambiguous());
            }
        }
    }
    Ok(PlannedManualEdits {
        text_edits,
        utterance_people,
    })
}

/// Applies validated 1-to-1 manual transcript edits and manual per-line person
/// attributions from `old` onto `new`, preserving `original_text` and
/// realigning word timings only for text-edited segments. Live-preview
/// decisions are reconciled separately through `analysis_timeline` under the
/// exact 2-sample contract rather than carried by a 50 ms heuristic.
fn apply_manual_transcript_edits(old: &Meeting, new: &mut Meeting, plan: &PlannedManualEdits) {
    for &(old_idx, new_idx) in &plan.text_edits {
        let old_seg = &old.segments[old_idx];
        let new_seg = &mut new.segments[new_idx];
        new_seg.original_text = old_seg.original_text.clone();
        new_seg.words =
            ops::realign_words(&new_seg.words, new_seg.start, new_seg.end, &old_seg.text);
        new_seg.text = old_seg.text.clone();
    }
    for &(up_idx, new_idx) in &plan.utterance_people {
        let up = &old.utterance_people[up_idx];
        let seg = &new.segments[new_idx];
        let mut carried = up.clone();
        carried.start = seg.start;
        carried.end = seg.end;
        carried.text_sha256 = ops::segment_fingerprint(seg).text_sha256;
        if !new.utterance_people.contains(&carried) {
            new.utterance_people.push(carried);
        }
    }
}

/// Carries the review of the meeting an earlier pass published into
/// `meeting`, and moves the samples learned on that pass to the matching new
/// speakers (unmatched or ambiguous ones fall back to range attribution).
fn carry_review(
    tx: &mut broscribe_core::WriteTx<'_>,
    earlier: &Meeting,
    meeting: &mut Meeting,
    strict_map: Option<&std::collections::BTreeMap<SpeakerId, SpeakerId>>,
) -> Result<Vec<(SpeakerId, SpeakerId)>> {
    let carried = preserve_review_with_map(earlier, meeting, strict_map);
    meeting.id.clone_from(&earlier.id);
    meeting
        .speaker_namespace
        .clone_from(&earlier.speaker_namespace);
    meeting
        .speaker_forget_revisions
        .clone_from(&earlier.speaker_forget_revisions);
    let published: Vec<_> = earlier.speakers.iter().map(|s| s.id).collect();
    ops::migrate_sample_speakers(tx, meeting, &published, |old| {
        let mut new = carried.iter().filter(|(o, _)| *o == old).map(|l| l.1);
        new.next().filter(|_| new.next().is_none())
    })?;
    Ok(carried)
}

// The final pass must still save the recording when a profile breaks
// after Process Now. Carry only a mapped challenge as a suggestion,
// never a provisional name or an old voice vector.
fn carry_caption_challenges(
    lib: &Library,
    people: &ops::PeopleSamples,
    previous: &Meeting,
    meeting: &mut Meeting,
    pairs: Vec<(SpeakerId, SpeakerId)>,
    check_captions: bool,
) -> Result<()> {
    for (old, new) in pairs {
        let Some(prior) = previous.speaker(old) else {
            continue;
        };
        let Some(person) = people.retained_caption_voice(prior, check_captions) else {
            continue;
        };
        if prior.centroid.is_none()
            && ops::forgotten_since(lib, person.as_str())?
                .is_some_and(|at| at >= previous.started_at)
        {
            continue;
        }
        if let Some(s) = meeting.speaker_mut(new)
            && s.assignment == Assignment::None
            && let Some(score) = ops::SpeakerState::of(prior).score
        {
            ops::apply_resolution(
                s,
                &broscribe_core::identity::Resolution {
                    assignment: Assignment::Suggested,
                    person_id: Some(person.clone()),
                    score: Some(score),
                    runner_up_score: None,
                },
            );
            s.caption_review = prior
                .caption_review
                .or(Some(schema::CaptionReview::Pending));
        }
    }
    Ok(())
}

/// Carries the user's review from the meeting an earlier pass published,
/// and the participants its captions linked (so a rename or forget since
/// that pass is honoured). Returns the (earlier, new) speaker pairs it matched.
#[cfg(test)]
pub(crate) fn preserve_review(old: &Meeting, new: &mut Meeting) -> Vec<(SpeakerId, SpeakerId)> {
    preserve_review_with_map(old, new, None)
}

fn copy_speaker_review(prior: &schema::Speaker, speaker: &mut schema::Speaker) {
    speaker.rejected_person_ids = prior.rejected_person_ids.clone();
    speaker.live_speaker_override = prior.live_speaker_override;
    speaker.review_dismissed_at = prior.review_dismissed_at;
    if prior.assignment == Assignment::Confirmed {
        speaker.assignment = prior.assignment;
        speaker.person_id = prior.person_id.clone();
        speaker.score = prior.score;
        speaker.suggestion = None;
        speaker.live_promotion = prior.live_promotion.clone();
    }
}

fn preserve_review_with_map(
    old: &Meeting,
    new: &mut Meeting,
    strict_map: Option<&std::collections::BTreeMap<SpeakerId, SpeakerId>>,
) -> Vec<(SpeakerId, SpeakerId)> {
    let mut carried = Vec::new();
    // A calendar title is recomputed from the currently authorized snapshot.
    // Only independent metadata can survive a revoked provisional prior.
    if old.title_source != Some(schema::TitleSource::Calendar) {
        new.keep_stronger_title(old);
    }
    if let Some(strict_map) = strict_map {
        let reverse: std::collections::BTreeMap<SpeakerId, SpeakerId> = strict_map
            .iter()
            .map(|(&old_id, &new_id)| (new_id, old_id))
            .collect();
        for speaker in &mut new.speakers {
            if let Some(&old_id) = reverse.get(&speaker.id)
                && let Some(prior) = old.speaker(old_id)
                && prior.track == speaker.track
            {
                carried.push((prior.id, speaker.id));
                copy_speaker_review(prior, speaker);
            }
        }
    } else {
        // Each new speaker's overlap with each earlier speaker, found through an
        // ordered index of the earlier segments instead of a scan per span.
        let earlier = IntervalIndex::new(
            old.segments
                .iter()
                .filter_map(|s| s.speaker.map(|id| (s.start, s.end, id)))
                .collect(),
        );
        let mut overlaps: std::collections::BTreeMap<(SpeakerId, SpeakerId), f64> =
            std::collections::BTreeMap::new();
        for span in &new.segments {
            let Some(id) = span.speaker else {
                continue;
            };
            for &(start, end, prior) in earlier.touching(span.start, span.end) {
                *overlaps.entry((id, prior)).or_default() +=
                    (end.min(span.end) - start.max(span.start)).max(0.0);
            }
        }
        let mut prior_talk: std::collections::BTreeMap<SpeakerId, f64> =
            std::collections::BTreeMap::new();
        for s in &old.segments {
            if let Some(id) = s.speaker {
                *prior_talk.entry(id).or_default() += s.end - s.start;
            }
        }
        for speaker in &mut new.speakers {
            let best = old
                .speakers
                .iter()
                .filter(|s| s.track == speaker.track)
                .map(|prior| {
                    let overlap = overlaps
                        .get(&(speaker.id, prior.id))
                        .copied()
                        .unwrap_or(0.0);
                    (prior, overlap)
                })
                .max_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((prior, overlap)) = best {
                let prior_talk = prior_talk.get(&prior.id).copied().unwrap_or(0.0);
                if overlap > 0.0 && overlap >= prior_talk * 0.8 {
                    carried.push((prior.id, speaker.id));
                    copy_speaker_review(prior, speaker);
                }
            }
        }
    }
    let added: Vec<_> = old
        .tags
        .iter()
        .filter(|tag| !new.tags.contains(tag))
        .cloned()
        .collect();
    new.tags.extend(added);
    new.tags_removed = old.tags_removed.clone();
    // Saved Notes are the user's own words and live only in the record.
    new.notes_body.clone_from(&old.notes_body);
    new.live_attributions.clone_from(&old.live_attributions);
    ops::carry_live_speaker_overrides(old, new);
    carry_caption_participants(old, new);
    carried
}

fn carry_caption_participants(old: &Meeting, new: &mut Meeting) {
    use broscribe_readers::captions::folded_name;
    for tag in ["captions", "ui_activity"] {
        let has_tag = |p: &schema::Participant| p.evidence.iter().any(|e| e == tag);
        for prior in old.participants.iter().filter(|p| has_tag(p)) {
            let Some(name) = prior.name.as_deref().map(folded_name) else {
                continue;
            };
            let same_name =
                |p: &schema::Participant| p.name.as_deref().is_some_and(|n| folded_name(n) == name);
            // Preserve competing and cleared links as well as the first.
            // Otherwise a final publish could turn a dispute into a match.
            let merged = merged_into_self(prior);
            let same_link = |p: &schema::Participant| {
                p.person_id == prior.person_id && same_name(p) && merged_into_self(p) == merged
            };
            if new.participants.iter().any(|p| has_tag(p) && same_link(p)) {
                continue;
            }
            // A forgotten link (no person) stays separate: it must not mark an
            // unlinked roster entry of the same name. So does a merge into the
            // local user, whose own row would hide it.
            let linked = new
                .participants
                .iter_mut()
                .find(|p| prior.person_id.is_some() && same_link(p));
            match linked {
                Some(p) => p.evidence.push(tag.into()),
                None => new.participants.push(schema::Participant {
                    name: prior.name.clone(),
                    person_id: prior.person_id.clone(),
                    evidence: vec![tag.into()],
                    is_self: merged,
                    ..schema::Participant::default()
                }),
            }
        }
    }
}

#[cfg(test)]
fn reader_evidence(
    dir: &std::path::Path,
    meeting: &Meeting,
    setup: Setup,
) -> Result<(
    Vec<broscribe_readers::RosterMember>,
    Vec<broscribe_readers::alignment::CaptionNaming>,
)> {
    let roster = cleanup::read_if_present(&dir.join("roster.json")).unwrap_or_else(|error| {
        tracing::warn!(%error, "skipping unreadable roster");
        None
    });
    let captions = cleanup::read_if_present(&dir.join("captions.jsonl"))?;
    evidence_names(roster.as_deref(), captions.as_deref(), meeting, setup)
}

/// The roster members and caption namings of reader evidence `roster` and
/// `captions` (the bytes of `roster.json` and `captions.jsonl`).
pub(crate) fn evidence_names(
    roster: Option<&[u8]>,
    captions: Option<&[u8]>,
    meeting: &Meeting,
    setup: Setup,
) -> Result<(
    Vec<broscribe_readers::RosterMember>,
    Vec<broscribe_readers::alignment::CaptionNaming>,
)> {
    use broscribe_readers::{
        ReaderEvent, RosterEvent,
        alignment::{AsrSpan, CaptionAligner, Track as ReaderTrack},
    };
    // The roster is the additive union of every snapshot, stamped with the
    // last one. It is a prior, not timed evidence: a process-now pass keeps it
    // even when the roster changed after the cutoff.
    let roster = match roster.map(serde_json::from_slice::<RosterEvent>) {
        Some(Ok(event)) => event.members,
        Some(Err(error)) => {
            tracing::warn!(%error, "skipping invalid roster journal");
            Vec::new()
        }
        None => Vec::new(),
    };
    let mut aligner = CaptionAligner::default();
    if let Some(captions) = captions {
        use std::io::BufRead;
        for line in captions.lines() {
            let line = line.map_err(|e| Error::Schema(format!("captions: {e}")))?;
            if line.trim().is_empty() {
                continue;
            }
            let event: ReaderEvent = match serde_json::from_str(&line) {
                Ok(event) => event,
                Err(error) => {
                    tracing::warn!(%error, "skipping invalid caption journal line");
                    continue;
                }
            };
            if let ReaderEvent::Caption(caption) = event
                && caption.observed_s <= meeting.duration_s
            {
                aligner.ingest(caption);
            }
        }
    }
    let spans: Vec<_> = meeting
        .segments
        .iter()
        .filter_map(|s| {
            s.speaker.map(|speaker_id| AsrSpan {
                id: format!("{}:{}", s.track, s.id),
                speaker_id,
                track: if s.track == "mic" {
                    ReaderTrack::Mic
                } else {
                    ReaderTrack::System
                },
                start_s: s.start,
                end_s: s.end,
                text: s.text.clone(),
            })
        })
        .collect();
    Ok((roster, aligner.names(&spans, reader_setup(setup))))
}

pub(crate) use broscribe_readers::evidence::self_names_for;

pub(crate) fn reader_activity_evidence_bytes(
    captions: Option<&[u8]>,
    meeting: &Meeting,
    setup: Setup,
    self_names: &[String],
    groups: &[schema::SpeakerGroup],
) -> Result<Vec<broscribe_readers::ActivityNaming>> {
    Ok(broscribe_readers::evidence::align_grouped_activity(
        captions,
        meeting,
        reader_setup(setup),
        self_names,
        groups,
    )?
    .namings)
}

fn reader_setup(setup: Setup) -> broscribe_readers::alignment::Setup {
    use broscribe_readers::alignment::Setup as ReaderSetup;
    match setup {
        Setup::Headphones | Setup::BluetoothCall => ReaderSetup::Headphones,
        Setup::HybridRoom => ReaderSetup::HybridRoom,
        Setup::InPerson => ReaderSetup::InPerson,
        _ => ReaderSetup::Speakerphone,
    }
}

fn new_reader_participant(
    person: &schema::Person,
    name: &str,
    evidence: &str,
) -> schema::Participant {
    schema::Participant {
        name: Some(broscribe_readers::captions::normalize_name(name)),
        person_id: Some(person.id.clone()),
        evidence: vec![evidence.into()],
        ..schema::Participant::default()
    }
}

/// Records that `evidence` named `person` as `name` in this meeting, so
/// replay keeps that person after a rename and notices a forget. A
/// participant already linked to `person` under the same name gains the
/// evidence; otherwise a participant is added.
fn link_reader_participant(
    meeting: &mut Meeting,
    person: &schema::Person,
    name: &str,
    evidence: &str,
) {
    use broscribe_readers::captions::folded_name;
    let folded = folded_name(name);
    let same = meeting.participants.iter_mut().find(|p| {
        p.person_id.as_ref() == Some(&person.id)
            && p.name.as_deref().is_some_and(|n| folded_name(n) == folded)
    });
    match same {
        Some(p) => p.evidence.push(evidence.into()),
        None => meeting
            .participants
            .push(new_reader_participant(person, name, evidence)),
    }
}

fn reader_name_taken(people: &[schema::Person], name: &str) -> bool {
    use broscribe_readers::captions::folded_name;
    let folded = folded_name(name);
    people.iter().any(|p| {
        folded_name(&p.name) == folded || p.aliases.iter().any(|a| folded_name(a) == folded)
    })
}

/// A name-only person for an unknown name, marked for review. `None` when
/// someone has that name already: the match was ambiguous, not unknown.
fn new_reader_person(
    lib: &broscribe_core::Library,
    people: &[schema::Person],
    name: &str,
) -> Option<schema::Person> {
    use broscribe_readers::captions::normalize_name;
    if reader_name_taken(people, name) {
        return None;
    }
    let mut id = lib.new_person_id();
    while people.iter().any(|p| p.id == id) {
        id = lib.new_person_id();
    }
    let mut person = schema::Person::new(id, normalize_name(name));
    person.needs_review = true;
    Some(person)
}

/// What the user's own lines say about a meeting's voices, also with the
/// speaker groups of `view` folded.
struct UserLines<'a> {
    own: ops::UserSpeakerEvidence,
    folded: Option<(ops::UserSpeakerEvidence, &'a Meeting)>,
}

impl<'a> UserLines<'a> {
    fn of(meeting: &Meeting, view: Option<&'a Meeting>) -> Self {
        Self {
            own: ops::UserSpeakerEvidence::of(meeting),
            folded: view.map(|view| (ops::UserSpeakerEvidence::of(view), view)),
        }
    }

    fn conflict(
        &self,
        meeting: &Meeting,
        speaker: SpeakerId,
        person: &schema::Person,
    ) -> Option<ops::IdentityConflict> {
        self.own
            .conflict(meeting, speaker, Some(&person.id))
            .or_else(|| {
                let (lines, view) = self.folded.as_ref()?;
                lines.conflict(view, speaker, Some(&person.id))
            })
    }

    fn has_live_line(&self, speaker: SpeakerId) -> bool {
        self.own.has_live_line(speaker)
            || self
                .folded
                .as_ref()
                .is_some_and(|(lines, _)| lines.has_live_line(speaker))
    }
}

/// Holds a voice for review because the user's lines conflict with a
/// reader's name for it. A name already on the voice is also held.
/// `created`: `person` is new, so there is nobody to offer yet.
fn hold_for_review(
    speaker: &mut schema::Speaker,
    mut conflict: ops::IdentityConflict,
    person: &schema::Person,
    created: bool,
) {
    if created {
        conflict.candidate = None;
        conflict.unlinked_caption = Some(person.name.clone());
    }
    speaker.identity_conflict = Some(conflict);
    clear_reader_choice(speaker);
}

fn clear_reader_choice(speaker: &mut schema::Speaker) {
    speaker.assignment = Assignment::None;
    speaker.caption_review = None;
    speaker.person_id = None;
    speaker.auto_source = None;
    speaker.suggestion = None;
    speaker.live_suggestion_lines = None;
    speaker.score = None;
}

/// The speaker a reader sample is made from: it stands for every range the
/// naming was aligned on, so the centroid of `view` wins.
fn sampled_speaker(speaker: &schema::Speaker, view: Option<&Meeting>) -> schema::Speaker {
    let mut sampled = speaker.clone();
    if let Some(c) = view
        .and_then(|v| v.speaker(speaker.id))
        .and_then(|s| s.centroid.clone())
    {
        sampled.centroid = Some(c);
    }
    sampled
}

fn apply_activity_names(
    tx: &mut broscribe_core::WriteTx<'_>,
    index: &mut Index,
    meeting: &mut Meeting,
    roster: &[broscribe_readers::RosterMember],
    names: &[broscribe_readers::ActivityNaming],
    embeddings: &broscribe_readers::alignment::RangeEmbeddings,
    mode: broscribe_core::config::UiSpeakerNaming,
) -> Result<()> {
    if names.is_empty() || mode == broscribe_core::config::UiSpeakerNaming::Off {
        return Ok(());
    }
    let mut people = tx.library().list_people()?;
    let mut writes = CaptionWrites::default();
    plan_activity_names(
        tx.library(),
        &mut people,
        meeting,
        None,
        roster,
        names,
        embeddings,
        mode,
        &mut writes,
    )?;
    write_caption_names(tx, index, &people, &writes)
}

// A recheck without a usable voice vector starts from the saved name.
// Withdraw only a decision from the disputed reader, never a confirmation,
// a voice match or a different source's suggestion.
fn withdraw_reader_name(meeting: &mut Meeting, id: SpeakerId, source: schema::AutoNameSource) {
    if let Some(s) = meeting.speaker_mut(id)
        && matches!(s.assignment, Assignment::Auto | Assignment::Suggested)
        && s.auto_source == Some(source)
    {
        clear_reader_choice(s);
    }
}

fn activity_match<'m, 'p>(
    meeting: &'m Meeting,
    name: &str,
    people: &'p [schema::Person],
    roster: &[broscribe_readers::RosterMember],
) -> (
    Candidate<&'m schema::Participant>,
    Candidate<&'p schema::Person>,
) {
    reader_match(meeting, Some(name), "ui_activity", people, || {
        broscribe_readers::activity::activity_candidate(name, people, roster, &meeting.participants)
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_activity_names(
    lib: &broscribe_core::Library,
    people: &mut Vec<schema::Person>,
    meeting: &mut Meeting,
    view: Option<&Meeting>,
    roster: &[broscribe_readers::RosterMember],
    names: &[broscribe_readers::ActivityNaming],
    embeddings: &broscribe_readers::alignment::RangeEmbeddings,
    mode: broscribe_core::config::UiSpeakerNaming,
    writes: &mut CaptionWrites,
) -> Result<()> {
    use broscribe_core::config::UiSpeakerNaming;
    use broscribe_readers::activity;
    if names.is_empty() || mode == UiSpeakerNaming::Off {
        return Ok(());
    }
    let user = UserLines::of(meeting, view);
    for naming in names {
        let Some(existing_speaker) = meeting.speaker(naming.speaker_id) else {
            continue;
        };
        if existing_speaker.assignment == Assignment::Confirmed
            || existing_speaker.has_caption_hold()
            || ops::is_grouped_member(meeting, naming.speaker_id)
        {
            continue;
        }
        let (link, matched) = activity_match(meeting, &naming.name, people, roster);
        let needs_link = matches!(link, Candidate::Unknown);
        if matches!(matched, Candidate::Ambiguous) || matched.unique().is_some_and(|p| p.is_self) {
            if mode == UiSpeakerNaming::Auto
                && naming.source == broscribe_readers::ActivitySource::SpeakingIndicator
            {
                withdraw_reader_name(
                    meeting,
                    naming.speaker_id,
                    schema::AutoNameSource::UiActivity,
                );
            }
            continue;
        }
        let Some(effective_mode) = activity::eligible_activity_mode(existing_speaker, naming, mode)
        else {
            continue;
        };
        let (person, created) = match matched {
            Candidate::One(person) => (person.clone(), false),
            Candidate::Unknown if effective_mode == UiSpeakerNaming::Auto => {
                let Some(person) = new_reader_person(lib, people, &naming.name) else {
                    continue;
                };
                (person, true)
            }
            _ => continue,
        };
        if view.is_some() {
            if !broscribe_readers::evidence::members_allow_activity(
                meeting,
                naming.speaker_id,
                &person.id,
            ) {
                continue;
            }
            // A new remote participant raises the grouping floor by one
            // (also count the user when the roster was previously empty).
            // Never make the vote invalidate the group it depends on.
            if effective_mode == UiSpeakerNaming::Auto
                && !meeting
                    .participants
                    .iter()
                    .any(|p| !p.is_self && p.person_id.as_ref() == Some(&person.id))
                && ops::effective_speakers(meeting).count() <= meeting.roster_floor().unwrap_or(1)
            {
                continue;
            }
        }
        if let Some(conflict) = user.conflict(meeting, naming.speaker_id, &person) {
            if effective_mode == UiSpeakerNaming::Suggest {
                // Suggestion-only sources never clear state or raise conflicts.
                continue;
            }
            let speaker = meeting
                .speaker_mut(naming.speaker_id)
                .expect("checked above");
            hold_for_review(speaker, conflict, &person, created);
            continue;
        }
        if user.has_live_line(naming.speaker_id) {
            continue;
        }
        let (meeting_id, namespace) = (meeting.id.clone(), meeting.speaker_namespace.clone());
        let Some(speaker) = meeting.speaker_mut(naming.speaker_id) else {
            continue;
        };
        if !activity::apply_activity_naming(speaker, &person, naming, effective_mode) {
            continue;
        }
        if effective_mode == UiSpeakerNaming::Auto {
            let print = activity::activity_voiceprint(
                &sampled_speaker(speaker, view),
                &person.id,
                &meeting_id,
                &namespace,
                naming,
                embeddings,
            );
            if created {
                meeting.participants.push(new_reader_participant(
                    &person,
                    &naming.name,
                    "ui_activity",
                ));
                writes.created.push(person.clone());
                people.push(person.clone());
            } else if needs_link {
                link_reader_participant(meeting, &person, &naming.name, "ui_activity");
            }
            writes.prints.extend(print.map(|p| (person.id.clone(), p)));
        }
    }
    Ok(())
}

/// A strong indicator is an independent check on a caption only when
/// the user permits automatic naming. Presence is always suggestion-only.
pub(crate) type SpeakingVotes<'a> = std::collections::BTreeMap<SpeakerId, &'a str>;

// Activity labels already have role and pronoun suffixes removed. Compare
// the same spelling without changing the saved caption or its prior links.
fn same_reader_label(caption: &str, indicator: &str) -> bool {
    use broscribe_core::names::{clean_ui_speaker_name, folded_name};
    let clean = clean_ui_speaker_name(caption);
    folded_name(clean.as_deref().unwrap_or(caption)) == folded_name(indicator)
}

pub(crate) fn speaking_votes(
    mode: broscribe_core::config::UiSpeakerNaming,
    names: &[broscribe_readers::ActivityNaming],
) -> SpeakingVotes<'_> {
    if mode != broscribe_core::config::UiSpeakerNaming::Auto {
        return SpeakingVotes::new();
    }
    names
        .iter()
        .filter(|n| n.source == broscribe_readers::ActivitySource::SpeakingIndicator)
        .map(|n| (n.speaker_id, n.name.as_str()))
        .collect()
}

/// Apply the individual caption votes from this recording. Replay can
/// additionally align a provisional group (see `plan_caption_names`).
fn apply_caption_names(
    tx: &mut broscribe_core::WriteTx<'_>,
    index: &mut Index,
    meeting: &mut Meeting,
    roster: &[broscribe_readers::RosterMember],
    names: &[broscribe_readers::alignment::CaptionNaming],
    speaking: &SpeakingVotes<'_>,
    embeddings: &broscribe_readers::alignment::RangeEmbeddings,
) -> Result<()> {
    if names.is_empty() {
        return Ok(());
    }
    let mut people = tx.library().list_people()?;
    let mut writes = CaptionWrites::default();
    plan_caption_names(
        tx.library(),
        &mut people,
        meeting,
        None,
        roster,
        names,
        speaking,
        embeddings,
        &mut writes,
    )?;
    ops::withdraw_disputed_samples(tx, meeting, &people)?;
    write_caption_names(tx, index, &people, &writes)
}

/// Only an automatic voice match can contest a caption. An uncalibrated
/// model suggests its top candidate even when the match is weak. Recheck
/// saved decisions too, since a speaker may no longer have a usable vector.
fn hold_voice_conflict(
    lib: &Library,
    meeting: &mut Meeting,
    id: SpeakerId,
    caption: &schema::Person,
    people: &[schema::Person],
    user: &ops::UserSpeakerEvidence,
) -> Result<bool> {
    let Some(s) = meeting.speaker(id) else {
        return Ok(false);
    };
    let Some(pid) = s.caption_voice().filter(|p| **p != caption.id).cloned() else {
        return Ok(false);
    };
    let voice = ops::SpeakerState::of(s);
    // Voice matches use person IDs, not the reader's name or address.
    // Forget Voice leaves the old name in place but erases its centroid.
    // A fresh match after confirmation can use the same ID again.
    // The tolerant people list skips unreadable profiles. Only absence
    // on disk establishes that this voice's person is gone.
    let present = people.iter().any(|p| p.id == pid)
        || broscribe_core::cleanup::present_or_unknown(
            &lib.person_dir(&pid).join(broscribe_core::paths::PERSON_MD),
        );
    if present
        && voice.score.is_some()
        && user.conflict(meeting, id, Some(&pid)).is_none()
        && (s.centroid.is_some()
            || ops::forgotten_since(lib, pid.as_str())?.is_none_or(|at| at < meeting.started_at))
    {
        let speaker = meeting.speaker_mut(id).expect("existing voice");
        ops::apply_resolution(
            speaker,
            &broscribe_core::identity::Resolution {
                assignment: Assignment::Suggested,
                person_id: Some(pid),
                score: voice.score,
                runner_up_score: None,
            },
        );
        speaker.caption_review = Some(broscribe_core::schema::CaptionReview::Disputed);
        Ok(true)
    } else {
        withdraw_reader_name(meeting, id, schema::AutoNameSource::Voice);
        Ok(false)
    }
}

/// What caption naming writes besides the meeting: the people it creates
/// and the caption samples it adds (with their person), in naming order.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CaptionWrites {
    pub created: Vec<schema::Person>,
    pub prints: Vec<(broscribe_core::PersonId, schema::Voiceprint)>,
}

/// [`apply_caption_names`] without writing: names `meeting`'s speakers in
/// memory and adds to `writes` what [`write_caption_names`] must store.
/// `people` is the library's people, extended with those created here, so
/// later namings (of this or another meeting) find them.
#[allow(clippy::too_many_arguments)]
pub(crate) fn plan_caption_names(
    lib: &broscribe_core::Library,
    people: &mut Vec<schema::Person>,
    meeting: &mut Meeting,
    folded: Option<(&Meeting, &[schema::SpeakerGroup])>,
    roster: &[broscribe_readers::RosterMember],
    names: &[broscribe_readers::alignment::CaptionNaming],
    speaking: &SpeakingVotes<'_>,
    embeddings: &broscribe_readers::alignment::RangeEmbeddings,
    writes: &mut CaptionWrites,
) -> Result<()> {
    use broscribe_readers::alignment;
    if names.is_empty() {
        return Ok(());
    }
    let view = folded.map(|(view, _)| view);
    let user = UserLines::of(meeting, view);
    for naming in names {
        let id = naming.speaker_id;
        let group = folded.and_then(|(_, groups)| groups.iter().find(|g| g.kept == id));
        let Some(speaker) = meeting.speaker(id) else {
            continue;
        };
        // A combined vote agreeing with a confirmed leader still has to
        // account for independent voice matches on the other clusters.
        let confirmed = speaker.assignment == Assignment::Confirmed;
        if (confirmed && group.is_none()) || ops::is_grouped_member(meeting, id) {
            continue;
        }
        // A person this meeting's captions already named keeps the naming
        // even after the user renamed them.
        let (link, matched) = reader_match(
            meeting,
            (!naming.is_self).then_some(naming.name.as_str()),
            "captions",
            people,
            || alignment::caption_candidate(naming, people, roster),
        );
        let needs_link = !naming.is_self && matches!(link, Candidate::Unknown);
        // Earlier versions linked other people's captions to the local user.
        // Without proof of a merge the voice stays unnamed and the link as it is:
        // matching the name anew would pass a forget filter that checked the link.
        if matches!(matched, Candidate::Ambiguous) {
            withdraw_reader_name(meeting, naming.speaker_id, schema::AutoNameSource::Captions);
            continue;
        }
        if !naming.is_self
            && let Candidate::One(me) = matched
            && me.is_self
            && !link.unique().is_some_and(merged_into_self)
        {
            if meeting
                .speaker(naming.speaker_id)
                .and_then(ops::auto_person)
                == Some(&me.id)
            {
                withdraw_reader_name(meeting, naming.speaker_id, schema::AutoNameSource::Captions);
            }
            continue;
        }
        let (person, created) = match matched {
            Candidate::One(person) => (person.clone(), false),
            Candidate::Unknown if !naming.is_self => {
                // Retry a matching tile spelling before making a duplicate.
                // Only activity can use its old link or an email local part.
                if let Some(&name) = speaking.get(&id)
                    && same_reader_label(&naming.name, name)
                    && let Candidate::One(person) = activity_match(meeting, name, people, roster).1
                    && !person.is_self
                {
                    let clean = alignment::CaptionNaming {
                        name: name.into(),
                        ..naming.clone()
                    };
                    if alignment::match_person(&clean, people, roster)
                        .is_none_or(|p| p.id != person.id)
                    {
                        // Let the indicator stand on its own evidence.
                        continue;
                    }
                    (person.clone(), false)
                } else if let Some(person) = new_reader_person(lib, people, &naming.name) {
                    (person, true)
                } else {
                    continue;
                }
            }
            _ => continue,
        };
        if confirmed && speaker.person_id.as_ref() != Some(&person.id) {
            continue;
        }
        // The group is provisional. A member's own line or rejection can
        // prevent the combined vote, but cannot clear another voice's name.
        if let Some(group) = group
            && group.members.iter().any(|&member| {
                meeting.speaker(member).is_none_or(|s| {
                    s.identity_conflict.is_some()
                        || user
                            .own
                            .conflict(meeting, member, Some(&person.id))
                            .is_some()
                        || (s.assignment == Assignment::Confirmed
                            && s.person_id.as_ref() != Some(&person.id))
                })
            })
        {
            continue;
        }
        if let Some(conflict) = user.conflict(meeting, id, &person) {
            if !confirmed {
                let speaker = meeting.speaker_mut(id).expect("checked above");
                hold_for_review(speaker, conflict, &person, created);
            }
            continue;
        }
        if let Some(group) = group {
            let mut disputed = false;
            for member in group.speakers() {
                if !user.own.has_live_line(member) {
                    disputed |=
                        hold_voice_conflict(lib, meeting, member, &person, people, &user.own)?;
                }
            }
            if disputed || confirmed {
                continue;
            }
        }
        if user.has_live_line(id)
            || (group.is_none()
                && hold_voice_conflict(lib, meeting, id, &person, people, &user.own)?)
        {
            continue;
        }
        // A combined caption cannot settle a member's individual vote.
        // Leave the separate voices to their own evidence in that case.
        let disagrees = |speaker_id| {
            let Some(&name) = speaking.get(&speaker_id) else {
                return false;
            };
            let (_, candidate) = activity_match(meeting, name, people, roster);
            match candidate {
                Candidate::Ambiguous => false,
                Candidate::One(other) => {
                    !other.is_self
                        && other.id != person.id
                        && user
                            .own
                            .conflict(meeting, speaker_id, Some(&other.id))
                            .is_none()
                }
                Candidate::Unknown => {
                    !same_reader_label(&naming.name, name)
                        && user.own.lines(speaker_id).is_empty()
                        && !reader_name_taken(people, name)
                }
            }
        };
        if !naming.is_self && !person.is_self {
            if let Some(group) = group {
                if group.speakers().any(disagrees) {
                    continue;
                }
            } else if meeting.speaker(id).is_some_and(|s| {
                s.caption_voice().is_none()
                    && s.auto_source != Some(schema::AutoNameSource::Microphone)
            }) && disagrees(id)
            {
                let speaker = meeting.speaker_mut(id).expect("checked above");
                clear_reader_choice(speaker);
                speaker.caption_review = Some(schema::CaptionReview::Disputed);
                continue;
            }
        }
        let (meeting_id, namespace) = (meeting.id.clone(), meeting.speaker_namespace.clone());
        let speaker = meeting
            .speaker_mut(naming.speaker_id)
            .expect("checked above");
        if !alignment::apply_naming(speaker, &person, naming) {
            continue;
        }
        speaker.caption_review = None;
        let print = alignment::caption_voiceprint(
            &sampled_speaker(speaker, view),
            &person.id,
            &meeting_id,
            &namespace,
            naming,
            embeddings,
        );
        if created {
            meeting
                .participants
                .push(new_reader_participant(&person, &naming.name, "captions"));
            writes.created.push(person.clone());
            people.push(person.clone());
        } else if needs_link {
            link_reader_participant(meeting, &person, &naming.name, "captions");
        }
        writes.prints.extend(print.map(|p| (person.id.clone(), p)));
    }
    Ok(())
}

/// Stores what [`plan_caption_names`] planned: the created people, then each
/// caption sample (promoted against everyone else's samples of its model,
/// `people` being every person known after the plan).
pub(crate) fn write_caption_names(
    tx: &mut broscribe_core::WriteTx<'_>,
    index: &mut Index,
    people: &[schema::Person],
    writes: &CaptionWrites,
) -> Result<()> {
    use broscribe_readers::alignment;
    for person in &writes.created {
        tx.save_person(person)?;
        index.upsert_person(tx, person)?;
    }
    // Cache decoded voiceprint vectors per `(model, person)` so naming multiple
    // speakers in one commit loads each other person's `voiceprints.json` once
    // instead of once per named speaker inside the exclusive `WriteTx`.
    let mut model_vectors: std::collections::HashMap<
        String,
        std::collections::BTreeMap<broscribe_core::PersonId, Vec<Vec<f32>>>,
    > = std::collections::HashMap::new();
    for (person, print) in &writes.prints {
        let model = print.model.clone();
        let mut prints = tx.library().load_voiceprints(person)?;
        if !ops::voiceprints_match(person, &prints) || prints.explicitly_removed(print) {
            continue;
        }
        prints.upsert(vec![print.clone()]);
        let by_person = match model_vectors.entry(model.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(vacant) => {
                let mut loaded: std::collections::BTreeMap<
                    broscribe_core::PersonId,
                    Vec<Vec<f32>>,
                > = std::collections::BTreeMap::new();
                for p in people {
                    let mut vecs = Vec::new();
                    for vp in tx.library().load_voiceprints(&p.id)?.embeddings {
                        if vp.model == model {
                            vecs.push(vp.vector()?);
                        }
                    }
                    if !vecs.is_empty() {
                        loaded.insert(p.id.clone(), vecs);
                    }
                }
                vacant.insert(loaded)
            }
        };
        let mut between = Vec::new();
        for (other_id, vecs) in by_person.iter() {
            if other_id != person {
                between.extend(vecs.iter().cloned());
            }
        }
        alignment::promote_captions(&mut prints.embeddings, &model, &between, false)?;
        broscribe_readers::activity::promote_activity(
            &mut prints.embeddings,
            &model,
            &between,
            false,
        )?;
        tx.save_voiceprints(&prints)?;
        let mut updated_vecs = Vec::new();
        for vp in &prints.embeddings {
            if vp.model == model {
                updated_vecs.push(vp.vector()?);
            }
        }
        by_person.insert(person.clone(), updated_vecs);
    }
    Ok(())
}

/// The timeline inference reads: the journal up to `cutoff`, resampled to
/// [`TARGET_RATE`], so a long recording is never held at the device rate.
fn plan_analysis_timeline(
    dir: &std::path::Path,
    manifest: &journal::SessionManifest,
    cutoff: Option<Cutoff>,
) -> Result<Timeline> {
    Timeline::plan(
        dir,
        manifest,
        &TimelineOptions {
            sample_rate: Some(TARGET_RATE),
            cutoff,
            ..Default::default()
        },
    )
}

/// File in a record job's folder holding the meeting ID the job publishes.
use broscribe_core::lifecycle::RECORD_MEETING_ID_FILE as MEETING_ID_FILE;

/// A pre-upgrade job's unmarked reservation stays frozen. A folder claiming
/// its ID is checked before any publication, as for a current reservation.
fn read_record_reservation(
    lib: &Library,
    lease: &LeaseHandle,
    linked: Option<&MeetingId>,
) -> Result<Option<MeetingId>> {
    match lease.read_metadata(MEETING_ID_FILE) {
        Ok(Some((bytes, _))) => {
            let text = std::str::from_utf8(&bytes).map_err(|e| Error::Schema(e.to_string()))?;
            MeetingId::parse(text.trim()).map(Some)
        }
        Ok(None) => Ok(None),
        Err(error @ Error::AlreadyExists(_)) => {
            let job = Queue::open(lib.root())?.get(&lease.claimed_job().id)?;
            if job.owned_staging
                || job.owned_files.contains_key(MEETING_ID_FILE)
                || job.pending_metadata.contains_key(MEETING_ID_FILE)
            {
                return Err(error);
            }
            let path = lease.job_dir().join(MEETING_ID_FILE);
            if let Some(id) = cleanup::read_recorded_meeting_id(&path).ok().flatten()
                && linked.is_none_or(|linked| linked == &id)
            {
                return Ok(Some(id));
            }
            Err(Error::Service {
                code: "recording_reservation_unmatched",
                message: format!(
                    "{} The recording audio was kept.",
                    broscribe_ipc::recording_words::RECORDING_REFERENCE_UNMATCHED,
                ),
            })
        }
        Err(error) => Err(error),
    }
}

/// Wall-clock end of a recording interval for calendar matching.
///
/// Recovered stops derive the endpoint from `started_at` plus the host-relative
/// `stopped_ns` (or the manifest's last host endpoint, retaining pauses), which
/// also fixes manifests recovered before `recover_manifest` derived `stopped_at`.
/// Normal sessions keep their recorded `stopped_at`.
fn recording_end(
    manifest: &journal::SessionManifest,
    duration_s: f64,
) -> chrono::DateTime<chrono::Utc> {
    if manifest.stop_reason.as_deref() == Some("recovered") {
        let end_ns = manifest
            .stopped_ns
            .unwrap_or_else(|| manifest.last_host_ns());
        if let Some(end) = manifest.host_wall_time(end_ns) {
            return end;
        }
    }
    manifest.stopped_at.unwrap_or_else(|| {
        let fallback_ms = if duration_s.is_finite() && duration_s >= 0.0 {
            (duration_s * 1000.0).round() as i64
        } else {
            0
        };
        chrono::TimeDelta::try_milliseconds(fallback_ms)
            .and_then(|delta| manifest.started_at.checked_add_signed(delta))
            .unwrap_or(manifest.started_at)
    })
}

/// The calendar meeting(s) of the recording interval `start..end` from the
/// session's durable snapshot, after dropping every event its provider's live
/// authority no longer covers ([`fence_native_events`]).
fn cached_calendar(
    snapshot: Option<&[u8]>,
    start: chrono::DateTime<chrono::Utc>,
    end: chrono::DateTime<chrono::Utc>,
    app: Option<&str>,
    authority: &dyn CalendarAuthority,
) -> Result<Option<Vec<broscribe_integrations::CalendarEvent>>> {
    let Some(snapshot) = snapshot else {
        return Ok(None);
    };
    // Like bad roster and caption lines, an unreadable cache only loses the
    // calendar prior; it never fails finalization.
    let mut cache: broscribe_integrations::CalendarCache = match serde_json::from_slice(snapshot) {
        Ok(cache) => cache,
        Err(error) => {
            tracing::warn!(%error, "skipping unreadable calendar journal");
            return Ok(None);
        }
    };
    fence_native_events(&mut cache, authority);
    match cache.match_recording(start, end, None, app) {
        Ok(events) => Ok(events.map(|events| events.into_iter().cloned().collect())),
        Err(error) if error.code() == "calendar_match_ambiguous" => {
            tracing::warn!(
                code = error.code(),
                "calendar match ambiguous; using no calendar prior"
            );
            Ok(None)
        }
        Err(error) => Err(Error::Service {
            code: error.code(),
            message: "calendar matching failed".into(),
        }),
    }
}

/// Why a native event stamped with `stamped` is no longer covered by its
/// provider's `live` generation; `None` while it is.
fn generation_mismatch(
    live: &broscribe_platform::Result<Option<u64>>,
    stamped: Option<u64>,
) -> Option<&'static str> {
    match (live, stamped) {
        (Ok(Some(live)), Some(generation)) if *live == generation => None,
        (_, None) => Some("calendar_generation_missing"),
        (Err(error), _) => Some(error.code()),
        (Ok(None), _) => Some("calendar_inactive"),
        (Ok(Some(_)), _) => Some("calendar_generation_changed"),
    }
}

/// Why a Google event stamped with `stamped` is no longer covered by Google's
/// `live` authority; `None` only while both its account and its calendar
/// selection generations are the live ones. A legacy event carrying only a
/// scalar `account_generation` has no pair and never counts.
fn google_mismatch(
    live: &broscribe_platform::Result<Option<broscribe_core::calendar::GoogleCalendarStamp>>,
    stamped: Option<broscribe_core::calendar::GoogleCalendarStamp>,
) -> Option<&'static str> {
    match (live, stamped) {
        (Ok(Some(live)), Some(stamp)) if *live == stamp => None,
        (_, None) => Some("calendar_generation_missing"),
        (Err(error), _) => Some(error.code()),
        (Ok(None), _) => Some("calendar_inactive"),
        (Ok(Some(live)), Some(stamp)) if live.generation != stamp.generation => {
            Some("calendar_generation_changed")
        }
        (Ok(Some(_)), Some(_)) => Some("calendar_selection_changed"),
    }
}

/// Cache the provider lookups for one pass only. Publication must check again
/// even if the snapshot was current when analysis started.
fn calendar_mismatch(
    authority: &dyn CalendarAuthority,
) -> impl FnMut(&broscribe_integrations::CalendarEvent) -> Option<&'static str> + '_ {
    let mut native = std::collections::BTreeMap::new();
    let mut remote = std::collections::BTreeMap::new();
    let mut google = None;
    move |event| {
        if let Some(provider) = event.integration.calendar_provider() {
            let live = native
                .entry(provider)
                .or_insert_with(|| authority.active_generation(provider));
            generation_mismatch(live, event.account_generation)
        } else if event.integration == broscribe_integrations::IntegrationId::Google {
            // Google priors were read under one account and one calendar
            // selection generation; a scalar-stamped or unstamped (older) Google
            // event never counts.
            let live = google.get_or_insert_with(|| authority.google_authority());
            google_mismatch(live, event.google)
        } else {
            // An unstamped snapshot cannot identify an authorized account.
            let valid = event.remote.as_ref().is_some_and(|stamp| {
                let live = remote
                    .entry(stamp.account.clone())
                    .or_insert_with(|| authority.remote_authority(&stamp.account));
                remote_stamp_matches(
                    event.integration,
                    stamp,
                    live.as_ref().ok().and_then(|live| live.as_ref()),
                )
            });
            (!valid).then_some("calendar_provenance_unverified")
        }
    }
}

fn check_calendar_authorities(
    events: &[broscribe_integrations::CalendarEvent],
    authority: &dyn CalendarAuthority,
) -> Result<()> {
    let mut mismatch = calendar_mismatch(authority);
    for event in events {
        if mismatch(event).is_some() {
            return Err(Error::Service {
                code: "calendar_authority_changed",
                message:
                    "calendar access changed during recording analysis; retry without the old prior"
                        .into(),
            });
        }
    }
    Ok(())
}

fn remote_stamp_matches(
    integration: broscribe_integrations::IntegrationId,
    stamp: &broscribe_core::calendar::RemoteCalendarStamp,
    live: Option<&broscribe_core::calendar::AccountAuthority>,
) -> bool {
    let integration_matches = matches!(
        (integration, stamp.account.integration),
        (
            broscribe_integrations::IntegrationId::MicrosoftGraph,
            broscribe_core::calendar::RemoteIntegration::MicrosoftGraph
        )
    );
    integration_matches
        && live.is_some_and(|live| {
            live.account == stamp.account
                && live.generation == stamp.generation
                && live.selection_generation == stamp.selection_generation
                && live.selected_calendars.contains(&stamp.target)
        })
}

/// Native and Google events in a durable session snapshot were consented
/// under their provider's authority: the EventKit opt-in generation, or the
/// Google account AND calendar-selection generations. Revoking access,
/// disconnecting, signing in again or reselecting calendars since then moves
/// it. So every consumption, also after a worker restart, asks the helper for
/// each present provider's live authority now (at most once per provider) and
/// keeps only that provider's events stamped with exactly it. Without an
/// answer (helper down, error, not active) or a stamp, that provider's events
/// are dropped; other providers' events never are. A snapshot without such
/// events asks nothing.
fn fence_native_events(
    cache: &mut broscribe_integrations::CalendarCache,
    authority: &dyn CalendarAuthority,
) {
    use std::collections::BTreeMap;
    let mut mismatch = calendar_mismatch(authority);
    let mut excluded: BTreeMap<(&'static str, &'static str), usize> = BTreeMap::new();
    cache.events.retain(|e| {
        let Some(code) = mismatch(e) else {
            return true;
        };
        *excluded.entry((e.integration.as_str(), code)).or_default() += 1;
        false
    });
    for ((integration, code), excluded) in excluded {
        tracing::warn!(
            integration,
            code,
            excluded,
            "excluding calendar events no longer covered by that provider's live authority"
        );
    }
}

/// Joins calendar-only attendees to known people (exact e-mail, then name, as
/// [`crate::manifest::match_person`]) so they reach the resolver's roster prior.
/// A person the user removed from the session is never re-added by the calendar,
/// and an attendee already present under another identity merges into it.
fn link_calendar_attendees(meeting: &mut Meeting, people: &[schema::Person], removed: &[&str]) {
    let mut i = 0;
    while i < meeting.participants.len() {
        let attendee = &meeting.participants[i];
        if attendee.person_id.is_some() || !attendee.evidence.iter().any(|e| e == "calendar") {
            i += 1;
            continue;
        }
        let Some(known) = crate::manifest::match_person(
            people,
            attendee.name.as_deref(),
            attendee.email.as_deref(),
        ) else {
            i += 1;
            continue;
        };
        if removed.contains(&known.id.as_str()) {
            if attendee.evidence.iter().all(|e| e == "calendar") {
                meeting.participants.remove(i);
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(at) = meeting
            .participants
            .iter()
            .position(|p| p.person_id.as_ref() == Some(&known.id))
        {
            let merged = meeting.participants.remove(i);
            let target = &mut meeting.participants[if at > i { at - 1 } else { at }];
            target.is_self |= merged.is_self;
            // From here on the row has the address the calendar gave, or none.
            if target.email.is_none() || !target.evidence.iter().any(|e| e == "calendar") {
                target.email = merged.email;
            }
            for evidence in merged.evidence {
                if !target.evidence.contains(&evidence) {
                    target.evidence.push(evidence);
                }
            }
            continue;
        }
        let attendee = &mut meeting.participants[i];
        attendee.person_id = Some(known.id.clone());
        attendee.is_self |= known.is_self;
        i += 1;
    }
}

/// The audio check's echo handling saved with the session; an unknown name
/// (written by a newer version) falls back to the setup default.
fn session_echo_handling(meta: &journal::SessionMeta) -> Option<EchoHandling> {
    let name = meta.echo_handling.as_deref()?;
    match serde_json::from_value(serde_json::Value::String(name.to_owned())) {
        Ok(handling) => Some(handling),
        Err(_) => {
            tracing::warn!(
                handling = name,
                "unknown echo handling; using the setup default"
            );
            None
        }
    }
}

/// The recording's language spans: `initial` from the start, then each
/// change (recording seconds, in order) until the next one. An `auto`
/// language (Automatic chosen at start or mid-recording) overrides the
/// default with detection: it bounds the spans around it and keeps no span
/// of its own.
fn session_language_spans(
    initial: Option<String>,
    changes: impl IntoIterator<Item = (f64, String)>,
    duration: f64,
) -> Vec<LanguageSpan> {
    let mut languages = Vec::new();
    let mut from = 0.0;
    let mut language = initial;
    for (at, next) in changes {
        if at > from
            && let Some(lang) = language.take()
        {
            languages.push(LanguageSpan {
                lang,
                from_s: from,
                to_s: at,
            });
        }
        from = at;
        language = Some(next);
    }
    if let Some(lang) = language
        && duration > from
    {
        languages.push(LanguageSpan {
            lang,
            from_s: from,
            to_s: duration,
        });
    }
    languages.retain(|span| !span.lang.trim().eq_ignore_ascii_case("auto"));
    languages
}

#[cfg(test)]
mod tests {
    #[test]
    fn auto_language_spans_override_the_default_with_detection() {
        let spans = |initial: Option<&str>, changes: &[(f64, &str)]| {
            session_language_spans(
                initial.map(str::to_owned),
                changes.iter().map(|(at, lang)| (*at, (*lang).to_owned())),
                30.,
            )
            .into_iter()
            .map(|span| (span.lang, span.from_s, span.to_s))
            .collect::<Vec<_>>()
        };
        assert!(spans(Some("auto"), &[]).is_empty());
        assert_eq!(
            spans(Some("pt-BR"), &[(10., "auto"), (20., "fr")]),
            [("pt-BR".to_owned(), 0., 10.), ("fr".to_owned(), 20., 30.)]
        );
        assert_eq!(
            spans(Some("AUTO"), &[(10., "en")]),
            [("en".to_owned(), 10., 30.)]
        );
    }

    #[test]
    fn invalid_default_language_is_ignored_in_recording_spans() {
        let run_case =
            |session: &str, default_language: Option<String>, journal_language: Option<String>| {
                let mut fixture = Fixture::new();
                fixture.config.default_language = default_language;
                fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
                let mut w = JournalWriter::create(
                    &fixture._tmp.path().join("journal"),
                    session,
                    SessionMeta {
                        library_root: Some(fixture.lib.root().canonicalize().unwrap()),
                        setup: Some("headphones".into()),
                        language: journal_language,
                        ..Default::default()
                    },
                    2.0,
                    std::process::id(),
                )
                .unwrap();
                for track in CaptureTrack::ALL {
                    w.begin_segment(track, 0, None, 16000, 0).unwrap();
                    w.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
                }
                broscribe_core::ledger::Store::journal(&journal_root(&fixture), fixture.lib.root())
                    .record(
                        &broscribe_core::ledger::Owner::Session(session.into()),
                        w.dir(),
                        broscribe_core::ledger::Kind::Journal,
                    )
                    .unwrap();
                let input = RecordInput {
                    session_id: session.into(),
                    journal_dir: w.dir().to_owned(),
                    cutoff: None,
                    partial_rescue: None,
                };
                w.finish(2_000_000_000, "user").unwrap();
                let lease = claim(&fixture, &input, false);
                let encoder = FakeEncoder::default();
                let id = run(
                    &fixture.env(),
                    &mut models(),
                    &lease,
                    &input,
                    false,
                    &encoder,
                    &NoQuery,
                )
                .unwrap();
                lease.release(&fixture.lib).unwrap();
                fixture.lib.load_meeting(&id).unwrap().languages
            };

        let too_long = format!("en{}", "-abcdefgh".repeat(7));
        assert_eq!(
            too_long.len(),
            broscribe_core::config::MAX_LANGUAGE_BYTES + 1
        );
        assert!(run_case("s-overlong", Some(too_long), None).is_empty());

        let max_len = format!("en{}-abcde", "-abcdefg".repeat(7));
        assert_eq!(max_len.len(), broscribe_core::config::MAX_LANGUAGE_BYTES);
        let spans = run_case("s-max", Some(max_len.clone()), None);
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].lang, max_len);

        // Explicit `auto` in the journal still overrides a valid default.
        assert!(run_case("s-auto", Some("pt-BR".into()), Some("auto".into())).is_empty());
    }

    #[test]
    fn record_empty_timeline_finishes_without_creating_meeting() {
        let fixture = Fixture::new();
        let writer = writer(&fixture);
        let dir = writer.dir().to_owned();
        writer.finish(0, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let encoder = FakeEncoder::default();
        run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
        assert!(!dir.exists());
        assert!(encoder.calls.lock().unwrap().is_empty());
    }

    #[test]
    fn record_short_keep_mic_segment_is_me_only_when_enrolled_non_room() {
        let mut fixture = Fixture::new();
        enroll_me(&mut fixture);
        let near = speech(0.5, -8.0, 2);
        let (analysis, _) = analyze_tracks(
            &fixture.env(),
            &near,
            &vec![0.0; near.len()],
            16000,
            Setup::Headphones,
            None,
            &mut models(),
            &[],
            &[],
        )
        .unwrap();
        let mic = analysis.speakers.iter().find(|s| s.track == "mic").unwrap();
        assert!(mic.person_id.is_some());
        assert_eq!(mic.assignment, Assignment::Auto);
    }

    #[test]
    fn record_invalid_reader_evidence_is_skipped() {
        let fixture = Fixture::new();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("roster.json"), b"{incomplete").unwrap();
        std::fs::write(
            dir.path().join("captions.jsonl"),
            b"{incomplete\n\n{\"other\":true}\n",
        )
        .unwrap();
        let meeting = Meeting::new(
            fixture.lib.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        let (roster, names) = reader_evidence(dir.path(), &meeting, Setup::Headphones).unwrap();
        assert!(roster.is_empty() && names.is_empty());
    }

    fn caption_name(speaker_id: SpeakerId) -> broscribe_readers::alignment::CaptionNaming {
        broscribe_readers::alignment::CaptionNaming {
            speaker_id,
            name: "Alex Example".into(),
            is_self: false,
            distinct_spans: 1,
            purity: 1.0,
            start_s: 0.0,
            end_s: 3.0,
            ranges: vec![[0.0, 3.0]],
        }
    }

    #[test]
    fn record_caption_ambiguous_name_and_confirmed_speaker_create_no_people() {
        let fixture = Fixture::new();
        let speaker_id = SpeakerId::new(1).unwrap();
        let mut meeting = Meeting::new(
            fixture.lib.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        let mut speaker = schema::Speaker::new(speaker_id, "system");
        speaker.assignment = Assignment::Confirmed;
        meeting.speakers.push(speaker);
        fixture
            .lib
            .write(|tx| {
                let mut index = Index::open(tx.root())?;
                apply_caption_names(
                    tx,
                    &mut index,
                    &mut meeting,
                    &[],
                    &[caption_name(speaker_id)],
                    &Default::default(),
                    &broscribe_readers::alignment::RangeEmbeddings::default(),
                )
            })
            .unwrap();
        assert!(fixture.lib.list_people().unwrap().is_empty());
        meeting.speakers[0].assignment = Assignment::None;
        fixture
            .lib
            .write(|tx| {
                for _ in 0..2 {
                    tx.save_person(&Person::new(tx.library().new_person_id(), "Alex Example"))?;
                }
                let mut index = Index::open(tx.root())?;
                apply_caption_names(
                    tx,
                    &mut index,
                    &mut meeting,
                    &[],
                    &[caption_name(speaker_id)],
                    &Default::default(),
                    &broscribe_readers::alignment::RangeEmbeddings::default(),
                )
            })
            .unwrap();
        assert_eq!(fixture.lib.list_people().unwrap().len(), 2);
        assert!(meeting.speakers[0].person_id.is_none());
    }

    fn activity_for(
        caption: &broscribe_readers::alignment::CaptionNaming,
    ) -> broscribe_readers::ActivityNaming {
        broscribe_readers::ActivityNaming {
            speaker_id: caption.speaker_id,
            name: caption.name.clone(),
            source: broscribe_readers::ActivitySource::SpeakingIndicator,
            cues: Default::default(),
            overlap_s: 12.,
            dominance: 1.,
            ranges: vec![[0., 12.]],
        }
    }

    #[test]
    fn record_visual_votes_compare_people_and_preserve_stronger_decisions() {
        use broscribe_core::config::UiSpeakerNaming::Auto;
        use broscribe_readers::ActivitySource::{SoleVisiblePresence, SpeakingIndicator};
        let fx = Fixture::new();
        let id = SpeakerId::new(1).unwrap();
        let caption = caption_name(id);
        let mut alex = Person::new(fx.lib.new_person_id(), &caption.name);
        alex.aliases.push("Lex Example".into());
        let sam = Person::new(fx.lib.new_person_id(), "Sam Example");
        let system = schema::Speaker::new(id, "system");
        let mut rejected = system.clone();
        rejected.rejected_person_ids.push(sam.id.clone());
        let mut voice = system.clone();
        voice.assignment = Assignment::Auto;
        voice.person_id = Some(alex.id.clone());
        voice.auto_source = Some(schema::AutoNameSource::Voice);
        voice.score = Some(0.99);
        for (speaker, name, source, disputed) in [
            (system.clone(), "Sam Example", SpeakingIndicator, true),
            (system.clone(), "Lex Example", SpeakingIndicator, false),
            (system, "Sam Example", SoleVisiblePresence, false),
            (rejected, "Sam Example", SpeakingIndicator, false),
            (voice, "Sam Example", SpeakingIndicator, false),
        ] {
            let mut meeting = Meeting::new(
                fx.lib.new_meeting_id().unwrap(),
                Source::Recording,
                schema::now(),
            );
            meeting.speakers.push(speaker);
            let mut cue = activity_for(&caption);
            cue.name = name.into();
            cue.source = source;
            let activity = [cue];
            let mut people = vec![alex.clone(), sam.clone()];
            let mut writes = CaptionWrites::default();
            plan_caption_names(
                &fx.lib,
                &mut people,
                &mut meeting,
                None,
                &[],
                std::slice::from_ref(&caption),
                &speaking_votes(Auto, &activity),
                &Default::default(),
                &mut writes,
            )
            .unwrap();
            plan_activity_names(
                &fx.lib,
                &mut people,
                &mut meeting,
                None,
                &[],
                &activity,
                &Default::default(),
                Auto,
                &mut writes,
            )
            .unwrap();
            let checked = &meeting.speakers[0];
            assert_eq!(checked.has_caption_dispute(), disputed);
            assert_eq!(checked.named_person(), (!disputed).then_some(&alex.id));
            assert_eq!(meeting.participants.len(), usize::from(!disputed));
            assert!(writes.created.is_empty());
        }
    }

    #[test]
    fn reader_names_with_multiple_address_owners_cannot_create_a_third_person() {
        use broscribe_readers::RosterMember;

        let fixture = Fixture::new();
        let lib = &fixture.lib;
        let id = SpeakerId::new(1).unwrap();
        let caption = caption_name(id);
        let activity = activity_for(&caption);
        let mut people = ["North", "South"]
            .map(|name| {
                let mut p = Person::new(lib.new_person_id(), name);
                p.emails = vec![
                    format!("alex.example@{name}.invalid"),
                    "team@example.invalid".into(),
                ];
                p
            })
            .to_vec();
        let roster = [RosterMember {
            name: caption.name.clone(),
            email: Some("team@example.invalid".into()),
            is_self: false,
        }];
        let mut meeting = Meeting::new(
            lib.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        meeting.speakers.push(schema::Speaker::new(id, "system"));
        let mut writes = CaptionWrites::default();
        plan_activity_names(
            lib,
            &mut people,
            &mut meeting,
            None,
            &[],
            std::slice::from_ref(&activity),
            &Default::default(),
            broscribe_core::config::UiSpeakerNaming::Auto,
            &mut writes,
        )
        .unwrap();
        assert!(
            writes.created.is_empty(),
            "ambiguous address prefix created a profile"
        );
        plan_caption_names(
            lib,
            &mut people,
            &mut meeting,
            None,
            &roster,
            &[caption],
            &Default::default(),
            &Default::default(),
            &mut writes,
        )
        .unwrap();
        assert!(
            writes.created.is_empty(),
            "ambiguous roster address created a profile"
        );
        assert_eq!(meeting.speakers[0].assignment, Assignment::None);
        assert!(meeting.participants.is_empty());

        // A forgotten third party must not remove this voice's veto on
        // borrowing its audio for a group vote. Its label already has
        // competing links, so the prefix isn't available for a fresh match.
        let mut other = Person::new(lib.new_person_id(), "West");
        other.emails.push("alex.example@west.invalid".into());
        lib.write(|tx| tx.save_person(&other)).unwrap();
        ops::with_index(lib, |tx, index| {
            ops::forget_voice(tx, index, other.id.as_str())
        })
        .unwrap();
        for person in &mut people {
            person.emails.clear();
            meeting.participants.push(new_reader_participant(
                person,
                &activity.name,
                "ui_activity",
            ));
        }
        people.push(other);
        let votes = crate::caption_replay::drop_forgotten_activity(
            lib,
            &people,
            &meeting,
            &[],
            &[activity],
        )
        .unwrap();
        assert_eq!(votes.len(), 1);
    }

    #[test]
    fn reader_links_in_dispute_stay_unresolved_on_replay_and_final_publish() {
        let fixture = Fixture::new();
        let lib = &fixture.lib;
        let id = SpeakerId::new(1).unwrap();
        let mut people = ["North", "South"]
            .map(|name| Person::new(lib.new_person_id(), name))
            .to_vec();
        let mut saved = Meeting::new(
            lib.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        saved.speakers.push(schema::Speaker::new(id, "system"));
        let name = caption_name(id);
        let prior = new_reader_participant(&people[0], &name.name, "captions");
        let mut cleared = new_reader_participant(&people[1], &name.name, "captions");
        let rival = cleared.clone();
        cleared.person_id = None;
        // A single link is still valid for its own reader after a rename.
        // The other reader must neither inherit it nor create a namesake.
        let activity = new_reader_participant(&people[0], &name.name, "ui_activity");
        for (rows, alias_owner, caption_ok, activity_ok) in [
            (vec![prior.clone(), rival], None, false, false),
            (vec![prior.clone(), cleared], None, false, false),
            (vec![prior.clone()], None, true, false),
            (vec![activity], None, false, true),
            (vec![prior.clone()], Some(1), true, false),
            (vec![prior], Some(0), true, true),
        ] {
            for (i, person) in people.iter_mut().enumerate() {
                person.aliases.clear();
                if alias_owner == Some(i) {
                    person.aliases.push(name.name.clone());
                }
            }
            saved.participants = rows;
            let mut last = saved.clone();
            last.participants.clear();
            carry_caption_participants(&saved, &mut last);
            for mut meeting in [saved.clone(), last] {
                let mut writes = CaptionWrites::default();
                plan_caption_names(
                    lib,
                    &mut people,
                    &mut meeting,
                    None,
                    &[],
                    std::slice::from_ref(&name),
                    &Default::default(),
                    &Default::default(),
                    &mut writes,
                )
                .unwrap();
                assert_eq!(
                    meeting.speakers[0].person_id.as_ref(),
                    caption_ok.then_some(&people[0].id)
                );
                // Replay the other signal on an as-yet unnamed voice.
                meeting.speakers[0] = schema::Speaker::new(id, "system");
                plan_activity_names(
                    lib,
                    &mut people,
                    &mut meeting,
                    None,
                    &[],
                    &[activity_for(&name)],
                    &Default::default(),
                    broscribe_core::config::UiSpeakerNaming::Auto,
                    &mut writes,
                )
                .unwrap();
                assert!(writes.created.is_empty());
                assert_eq!(
                    meeting.speakers[0].person_id.as_ref(),
                    activity_ok.then_some(&people[0].id)
                );
                assert_eq!(meeting.participants.len(), saved.participants.len());
            }
        }
    }

    /// Replay and the final pass agree on a caption link to the local user: it
    /// names them only when they merged that person into their own profile.
    #[test]
    fn record_caption_link_to_the_local_user_needs_their_merge() {
        let fixture = Fixture::new();
        let speaker_id = SpeakerId::new(1).unwrap();
        let mut me = Person::new(fixture.lib.new_person_id(), "Alex Example");
        me.is_self = true;
        let row = |evidence: &[&str], is_self| schema::Participant {
            name: Some("Alex Example".into()),
            person_id: Some(me.id.clone()),
            evidence: evidence.iter().map(|e| (*e).to_owned()).collect(),
            is_self,
            ..schema::Participant::default()
        };
        let meeting_with = |rows: &[schema::Participant]| {
            let mut meeting = Meeting::new(
                fixture.lib.new_meeting_id().unwrap(),
                Source::Recording,
                schema::now(),
            );
            meeting
                .speakers
                .push(schema::Speaker::new(speaker_id, "system"));
            meeting.participants = rows.to_vec();
            meeting
        };
        for (link, merged) in [
            // v0.6.0: a namesake's captions, without and with the user's own row.
            (row(&["captions"], false), false),
            (row(&["calendar", "captions"], true), false),
            (row(&["captions"], true), true),
            (row(&["captions", "ui_activity"], true), true),
        ] {
            let replayed = meeting_with(std::slice::from_ref(&link));
            let mut last = meeting_with(&[]);
            let mut last_with_own_row = meeting_with(&[row(&["calendar"], true)]);
            carry_caption_participants(&replayed, &mut last);
            carry_caption_participants(&replayed, &mut last_with_own_row);
            for mut meeting in [replayed, last, last_with_own_row] {
                let rows = meeting.participants.clone();
                fixture
                    .lib
                    .write(|tx| {
                        tx.save_person(&me)?;
                        let mut index = Index::open(tx.root())?;
                        apply_caption_names(
                            tx,
                            &mut index,
                            &mut meeting,
                            &[],
                            &[caption_name(speaker_id)],
                            &Default::default(),
                            &broscribe_readers::alignment::RangeEmbeddings::default(),
                        )
                    })
                    .unwrap();
                let named = meeting.speakers[0].person_id.as_ref();
                assert_eq!(named, merged.then_some(&me.id), "{link:?} in {rows:?}");
                assert_eq!(meeting.participants, rows, "the link stays");
                assert_eq!(fixture.lib.list_people().unwrap().len(), 1);
            }
        }
    }

    #[test]
    fn record_caption_second_meeting_promotes_samples_under_transaction() {
        let fixture = Fixture::new();
        let person = Person::new(fixture.lib.new_person_id(), "Alex Example");
        let other = Person::new(fixture.lib.new_person_id(), "Casey Example");
        fixture
            .lib
            .write(|tx| {
                tx.save_person(&person)?;
                tx.save_person(&other)?;
                let mut prints = Voiceprints::empty(other.id.clone());
                prints.embeddings.push(Voiceprint {
                    id: "synthetic-other".into(),
                    model: "synthetic-level".into(),
                    dim: 2,
                    vector_b64: schema::encode_vector(&[0.0, 1.0]),
                    source: VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 3.0),
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: schema::now(),
                });
                tx.save_voiceprints(&prints)
            })
            .unwrap();
        let speaker_id = SpeakerId::new(1).unwrap();
        for _ in 0..2 {
            let mut embeddings =
                broscribe_readers::alignment::RangeEmbeddings::new("synthetic-level");
            embeddings.insert("system", [0.0, 3.0], vec![1.0, 0.0]);
            let mut meeting = Meeting::new(
                fixture.lib.new_meeting_id().unwrap(),
                Source::Recording,
                schema::now(),
            );
            let mut speaker = schema::Speaker::new(speaker_id, "system");
            speaker.centroid = Some(schema::Centroid::new("synthetic-level", &[1.0, 0.0], 1));
            meeting.speakers.push(speaker);
            fixture
                .lib
                .write(|tx| {
                    let mut index = Index::open(tx.root())?;
                    apply_caption_names(
                        tx,
                        &mut index,
                        &mut meeting,
                        &[],
                        &[caption_name(speaker_id)],
                        &Default::default(),
                        &embeddings,
                    )
                })
                .unwrap();
            fixture
                .lib
                .write(|tx| {
                    tx.create_meeting_dir(&meeting)?;
                    tx.save_meeting(&meeting)
                })
                .unwrap();
        }
        let prints = fixture.lib.load_voiceprints(&person.id).unwrap();
        assert_eq!(prints.embeddings.len(), 2);
        assert!(
            prints
                .embeddings
                .iter()
                .all(|p| p.strength == Strength::Confirmed)
        );
    }

    #[test]
    fn record_cached_calendar_sets_prior_and_hotwords_before_asr() {
        use std::sync::{Arc, Mutex};
        struct Words(Arc<Mutex<Vec<String>>>);
        impl broscribe_models::Asr for Words {
            fn transcribe(&self, _: &[f32]) -> Result<broscribe_models::AsrOutput> {
                assert!(self.0.lock().unwrap().iter().any(|w| w == "Casey Example"));
                Ok(broscribe_models::AsrOutput {
                    text: "synthetic words".into(),
                    tokens: Vec::new(),
                })
            }
            fn accepts_hotwords(&self) -> bool {
                true
            }
            fn set_hotwords(&mut self, words: &[String]) -> Result<()> {
                *self.0.lock().unwrap() = words.to_vec();
                Ok(())
            }
        }
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        let at = writer.manifest().started_at;
        writer.finish(2_000_000_000, "user").unwrap();
        let event = broscribe_integrations::CalendarEvent {
            id: "synthetic-event".into(),
            integration: broscribe_integrations::IntegrationId::Google,
            title: Some("Synthetic planning".into()),
            start: at,
            end: at + chrono::Duration::hours(1),
            join_links: Vec::new(),
            app: None,
            account_generation: None,
            google: Some(GOOGLE_AUTHORITY),
            remote: None,
            ical_uid: Some("synthetic-occurrence".into()),
            series_id: None,
            occurrence_id: Some(at.to_rfc3339()),
            attendees: vec![broscribe_integrations::Attendee {
                name: Some("Casey Example".into()),
                email: Some("casey@example.invalid".into()),
                is_self: false,
            }],
        };
        let occurrence = event.recording_policy_id().unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &dir.join("calendar.json"),
            &broscribe_integrations::CalendarCache {
                events: vec![event],
            },
        )
        .unwrap();
        prove(&dir.join("calendar.json"));
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let mut models = models();
        models.asr = Box::new(Words(Arc::new(Mutex::new(Vec::new()))));
        let id = run(
            &fixture.env(),
            &mut models,
            &lease,
            &input,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert_eq!(meeting.title.as_deref(), Some("Synthetic planning"));
        assert_eq!(
            meeting.calendar_occurrence.as_deref(),
            Some(occurrence.as_str())
        );
        assert_eq!(meeting.title_source, Some(schema::TitleSource::Calendar));
        assert!(
            meeting
                .participants
                .iter()
                .any(|p| p.email.as_deref() == Some("casey@example.invalid")
                    && p.evidence.iter().any(|e| e == "calendar"))
        );
        assert!(meeting.hotwords.iter().any(|w| w == "Casey Example"));
    }

    #[test]
    fn record_finalization_preserves_user_title_over_calendar_prior() {
        let fixture = Fixture::new();
        let mut old = Meeting::new(
            fixture.lib.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        old.title = Some("User title".into());
        old.title_source = Some(schema::TitleSource::User);
        let mut final_meeting = old.clone();
        final_meeting.title = Some("Calendar title".into());
        final_meeting.title_source = Some(schema::TitleSource::Calendar);
        preserve_review(&old, &mut final_meeting);
        assert_eq!(final_meeting.title, old.title);
        assert_eq!(final_meeting.title_source, old.title_source);
    }

    #[test]
    fn record_finalization_carries_saved_notes_from_the_provisional_meeting() {
        let fixture = Fixture::new();
        let mut old = Meeting::new(
            fixture.lib.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        old.notes_body = Some("Written while the transcript was provisional".into());
        let mut final_meeting = Meeting::new(old.id.clone(), Source::Recording, schema::now());
        preserve_review(&old, &mut final_meeting);
        assert_eq!(final_meeting.notes_body, old.notes_body);

        // A later clear is carried as a clear.
        old.notes_body = None;
        final_meeting.notes_body = Some("stale copy".into());
        preserve_review(&old, &mut final_meeting);
        assert_eq!(final_meeting.notes_body, None);
    }

    #[test]
    fn record_finalization_retry_after_migration_keeps_renumbered_samples() {
        let fixture = Fixture::new();
        let sid = |n: u32| SpeakerId::new(n).unwrap();
        let seg = |id: u32, speaker: u32, start: f64| schema::Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id,
            track: "t0".into(),
            speaker: Some(sid(speaker)),
            start,
            end: start + 4.0,
            text: "synthetic words".into(),
            words: Vec::new(),
        };
        let mut earlier = Meeting::new(
            fixture.lib.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        earlier.speakers = vec![
            schema::Speaker::new(sid(1), "t0"),
            schema::Speaker::new(sid(2), "t0"),
        ];
        earlier.segments = vec![seg(0, 1, 0.0), seg(1, 2, 5.0)];
        // The final pass labels the two voices the other way round.
        let mut final_meeting = earlier.clone();
        final_meeting.segments = vec![seg(0, 2, 0.0), seg(1, 1, 5.0)];
        let ana = Person::new(fixture.lib.new_person_id(), "Ana Invented");
        let print = |speaker: u32, start: f64| Voiceprint {
            id: format!("synthetic-{speaker}"),
            model: "test-embedder".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource {
                meeting_id: Some(earlier.id.clone()),
                speaker_id: Some(sid(speaker)),
                speaker_namespace: earlier.speaker_namespace.clone(),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, start, start + 4.0)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        fixture
            .lib
            .write(|tx| {
                tx.save_person(&ana)?;
                tx.create_meeting_dir(&earlier)?;
                tx.save_meeting(&earlier)?;
                // Speaker 7 no longer exists: its sample falls back to ranges.
                tx.upsert_voiceprints(&ana.id, vec![print(1, 0.0), print(2, 5.0), print(7, 9.0)])
            })
            .unwrap();
        let failed: Result<()> = fixture.lib.write(|tx| {
            carry_review(tx, &earlier, &mut final_meeting, None)?;
            Err(Error::Internal(
                "synthetic failure before meeting publication".into(),
            ))
        });
        assert!(failed.is_err());
        let namespace = final_meeting.speaker_namespace.clone();
        assert!(!namespace.is_empty());
        let once = fixture.lib.load_voiceprints(&ana.id).unwrap();
        // A new worker sees the old meeting, not the candidate whose write failed.
        let published = fixture.lib.load_meeting(&earlier.id).unwrap();
        assert_eq!(published, earlier);
        let mut retry = published.clone();
        retry.segments = vec![seg(0, 2, 0.0), seg(1, 1, 5.0)];
        fixture
            .lib
            .write(|tx| {
                carry_review(tx, &published, &mut retry, None)?;
                tx.save_meeting(&retry)
            })
            .unwrap();
        assert_eq!(retry.speaker_namespace, namespace);
        assert_eq!(fixture.lib.load_voiceprints(&ana.id).unwrap(), once);
        assert_eq!(
            fixture
                .lib
                .load_meeting(&earlier.id)
                .unwrap()
                .speaker_namespace,
            namespace
        );
        let moved: Vec<_> = fixture
            .lib
            .load_voiceprints(&ana.id)
            .unwrap()
            .embeddings
            .into_iter()
            .map(|v| {
                assert_eq!(v.source.speaker_namespace, namespace);
                (v.source.start, v.source.speaker_id.map(SpeakerId::number))
            })
            .collect();
        assert_eq!(moved, vec![(0.0, Some(2)), (5.0, Some(1)), (9.0, None)]);
    }

    /// Records two seconds of synthetic speech with `meta`, `attendees` cached
    /// for the session and `removed` people dropped by the user mid-recording.
    fn record_with_calendar(
        fixture: &mut Fixture,
        meta: SessionMeta,
        attendees: Vec<broscribe_integrations::Attendee>,
        removed: &[&broscribe_core::PersonId],
    ) -> Meeting {
        record_with_snapshot(fixture, meta, &[], removed, &NoQuery, |at| {
            vec![google_event(
                "Synthetic planning",
                at,
                Some(GOOGLE_AUTHORITY),
                attendees,
            )]
        })
    }

    /// Records two seconds of synthetic speech with `meta` and people the user
    /// `added` or `removed` mid-recording. `snapshot` (given the session start)
    /// gives the durable session calendar snapshot, which the final job then
    /// consumes under `authority`.
    fn record_with_snapshot(
        fixture: &mut Fixture,
        meta: SessionMeta,
        added: &[&broscribe_core::PersonId],
        removed: &[&broscribe_core::PersonId],
        authority: &dyn CalendarAuthority,
        snapshot: impl FnOnce(
            chrono::DateTime<chrono::Utc>,
        ) -> Vec<broscribe_integrations::CalendarEvent>,
    ) -> Meeting {
        record_with_snapshot_models(
            fixture,
            meta,
            added,
            removed,
            authority,
            &mut models(),
            snapshot,
        )
    }

    /// [`record_with_snapshot`] analysing with `analysis` models.
    fn record_with_snapshot_models(
        fixture: &mut Fixture,
        meta: SessionMeta,
        added: &[&broscribe_core::PersonId],
        removed: &[&broscribe_core::PersonId],
        authority: &dyn CalendarAuthority,
        analysis: &mut ModelSet,
        snapshot: impl FnOnce(
            chrono::DateTime<chrono::Utc>,
        ) -> Vec<broscribe_integrations::CalendarEvent>,
    ) -> Meeting {
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(fixture);
        writer.set_meta(meta).unwrap();
        for id in added {
            writer
                .set_participant(id.as_str(), "Synthetic Example", true)
                .unwrap();
        }
        for id in removed {
            writer
                .set_participant(id.as_str(), "Synthetic Example", true)
                .unwrap();
            writer
                .set_participant(id.as_str(), "Synthetic Example", false)
                .unwrap();
        }
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        let at = writer.manifest().started_at;
        writer.finish(2_000_000_000, "user").unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &dir.join("calendar.json"),
            &broscribe_integrations::CalendarCache {
                events: snapshot(at),
            },
        )
        .unwrap();
        prove(&dir.join("calendar.json"));
        let input = final_input(&dir);
        let lease = claim(fixture, &input, false);
        let id = run(
            &fixture.env(),
            analysis,
            &lease,
            &input,
            false,
            &FakeEncoder::default(),
            authority,
        )
        .unwrap();
        fixture.lib.load_meeting(&id).unwrap()
    }

    fn calendar_event(
        integration: broscribe_integrations::IntegrationId,
        title: &str,
        start: chrono::DateTime<chrono::Utc>,
        account_generation: Option<u64>,
        attendees: Vec<broscribe_integrations::Attendee>,
    ) -> broscribe_integrations::CalendarEvent {
        broscribe_integrations::CalendarEvent {
            id: format!("synthetic {title}"),
            integration,
            title: Some(title.into()),
            start,
            end: start + chrono::Duration::hours(1),
            join_links: Vec::new(),
            app: None,
            attendees,
            account_generation,
            google: None,
            remote: None,
            ical_uid: None,
            series_id: None,
            occurrence_id: None,
        }
    }

    /// A Google event of the session snapshot stamped with `google`, the
    /// account and calendar-selection pair it was read under (no scalar stamp).
    fn google_event(
        title: &str,
        start: chrono::DateTime<chrono::Utc>,
        google: Option<broscribe_core::calendar::GoogleCalendarStamp>,
        attendees: Vec<broscribe_integrations::Attendee>,
    ) -> broscribe_integrations::CalendarEvent {
        broscribe_integrations::CalendarEvent {
            google,
            ..calendar_event(
                broscribe_integrations::IntegrationId::Google,
                title,
                start,
                None,
                attendees,
            )
        }
    }

    fn remote_account(handle: char) -> broscribe_core::calendar::AccountRef {
        broscribe_core::calendar::AccountRef {
            integration: broscribe_core::calendar::RemoteIntegration::MicrosoftGraph,
            account_id: broscribe_core::calendar::AccountId::parse(&handle.to_string().repeat(32))
                .unwrap(),
        }
    }

    fn remote_live(
        account: broscribe_core::calendar::AccountRef,
    ) -> broscribe_core::calendar::AccountAuthority {
        broscribe_core::calendar::AccountAuthority {
            account,
            generation: 7,
            selection_generation: 11,
            selected_calendars: vec![broscribe_core::calendar::CalendarTarget::Own {
                calendar_id: "same-calendar".into(),
            }],
        }
    }

    fn remote_event(
        account: broscribe_core::calendar::AccountRef,
        at: chrono::DateTime<chrono::Utc>,
    ) -> broscribe_integrations::CalendarEvent {
        let mut event = calendar_event(
            broscribe_integrations::IntegrationId::MicrosoftGraph,
            "Remote shared planning",
            at,
            None,
            vec![attendee("Remote Example", Some("remote@example.invalid"))],
        );
        event.ical_uid = Some("same-meeting-uid".into());
        event.occurrence_id = Some(at.to_rfc3339());
        event.remote = Some(broscribe_core::calendar::RemoteCalendarStamp {
            account,
            generation: 7,
            selection_generation: 11,
            target: broscribe_core::calendar::CalendarTarget::Own {
                calendar_id: "same-calendar".into(),
            },
        });
        event
    }

    #[test]
    fn record_remote_accounts_with_equal_generations_and_ids_never_exchange_authority() {
        for invalid in [
            "absent",
            "wrong-account",
            "reconnected",
            "reselected",
            "denied-target",
            "unstamped",
        ] {
            let mut fixture = Fixture::new();
            let people = fence_people(&fixture);
            let authority = FakeCalendarAuthority::default();
            authority
                .remote
                .lock()
                .unwrap()
                .insert(remote_account('b'), remote_live(remote_account('b')));
            let mut live_a = remote_live(remote_account('a'));
            match invalid {
                "wrong-account" => live_a.account = remote_account('b'),
                "reconnected" => live_a.generation += 1,
                "reselected" => live_a.selection_generation += 1,
                "denied-target" => live_a.selected_calendars.clear(),
                _ => {}
            }
            if invalid != "absent" {
                authority
                    .remote
                    .lock()
                    .unwrap()
                    .insert(remote_account('a'), live_a);
            }
            let meeting = record_fence(&mut fixture, &people, &authority, |at| {
                let mut a = remote_event(remote_account('a'), at);
                a.title = Some("Invalid account A".into());
                if invalid == "unstamped" {
                    a.remote = None;
                }
                vec![
                    a,
                    remote_event(remote_account('b'), at - chrono::Duration::minutes(5)),
                ]
            });
            assert_eq!(
                meeting.title.as_deref(),
                Some("Remote shared planning"),
                "{invalid}"
            );
            assert!(has_email(&meeting, "remote@example.invalid"));
            assert_user_choices_kept(&meeting, &people);
        }
    }

    #[test]
    fn record_duplicate_copies_are_order_invariant_but_conflicting_or_distinct_ties_have_no_hint() {
        for scenario in ["copies", "distinct", "conflicting"] {
            for reverse in [false, true] {
                let mut fixture = Fixture::new();
                let authority = FakeCalendarAuthority::default();
                for handle in ['a', 'b'] {
                    authority
                        .remote
                        .lock()
                        .unwrap()
                        .insert(remote_account(handle), remote_live(remote_account(handle)));
                }
                let meeting = record_with_snapshot(
                    &mut fixture,
                    meta(None, false),
                    &[],
                    &[],
                    &authority,
                    |at| {
                        let a = remote_event(remote_account('a'), at);
                        let mut b = remote_event(remote_account('b'), at);
                        match scenario {
                            "distinct" => b.ical_uid = Some("another-meeting".into()),
                            "conflicting" => b.title = Some("Conflicting title".into()),
                            _ => {}
                        }
                        let mut events = vec![a, b];
                        if reverse {
                            events.reverse();
                        }
                        events
                    },
                );
                if scenario == "copies" {
                    assert_eq!(meeting.title.as_deref(), Some("Remote shared planning"));
                    assert!(has_email(&meeting, "remote@example.invalid"));
                    assert!(meeting.hotwords.iter().any(|word| word == "Remote Example"));
                } else {
                    assert_ne!(meeting.title_source, Some(schema::TitleSource::Calendar));
                    assert!(!has_email(&meeting, "remote@example.invalid"));
                    assert!(!meeting.hotwords.iter().any(|word| word == "Remote Example"));
                }
            }
        }
    }

    fn attendee(name: &str, email: Option<&str>) -> broscribe_integrations::Attendee {
        broscribe_integrations::Attendee {
            name: Some(name.into()),
            email: email.map(Into::into),
            is_self: false,
        }
    }

    fn meta(title: Option<&str>, title_detected: bool) -> SessionMeta {
        SessionMeta {
            setup: Some("headphones".into()),
            language: Some("en".into()),
            title: title.map(Into::into),
            title_detected,
            ..Default::default()
        }
    }

    /// The live Google authority synthetic Google snapshots are stamped with:
    /// account generation and calendar-selection generation.
    const GOOGLE_AUTHORITY: broscribe_core::calendar::GoogleCalendarStamp =
        broscribe_core::calendar::GoogleCalendarStamp {
            generation: 7,
            selection_generation: 11,
        };

    /// Snapshots without native or Microsoft events never reach those
    /// authorities; Google answers [`GOOGLE_AUTHORITY`].
    struct NoQuery;
    impl CalendarAuthority for NoQuery {
        fn active_generation(&self, _: CalendarProvider) -> Result<Option<u64>> {
            panic!("a calendar snapshot without native events must not query the helper")
        }
        fn remote_authority(
            &self,
            _: &broscribe_core::calendar::AccountRef,
        ) -> Result<Option<broscribe_core::calendar::AccountAuthority>> {
            panic!("a Google snapshot must not query remote account authority")
        }
        fn google_authority(
            &self,
        ) -> Result<Option<broscribe_core::calendar::GoogleCalendarStamp>> {
            Ok(Some(GOOGLE_AUTHORITY))
        }
    }

    /// The helper is not running.
    struct HelperDown;
    impl CalendarAuthority for HelperDown {
        fn active_generation(&self, _: CalendarProvider) -> Result<Option<u64>> {
            Err(Error::DaemonUnavailable("synthetic helper down".into()))
        }
        fn remote_authority(
            &self,
            _: &broscribe_core::calendar::AccountRef,
        ) -> Result<Option<broscribe_core::calendar::AccountAuthority>> {
            Err(Error::DaemonUnavailable("synthetic helper down".into()))
        }
        fn google_authority(
            &self,
        ) -> Result<Option<broscribe_core::calendar::GoogleCalendarStamp>> {
            Err(Error::DaemonUnavailable("synthetic helper down".into()))
        }
    }

    /// Known people of the native-fence scenarios: Me, a person the user added
    /// and one the user removed during the recording.
    struct FencePeople {
        me: Person,
        casey: Person,
        sam: Person,
    }

    fn fence_people(fixture: &Fixture) -> FencePeople {
        let mut me = Person::new(fixture.lib.new_person_id(), "Me Example");
        me.is_self = true;
        me.emails = vec!["me@example.invalid".into()];
        let casey = Person::new(fixture.lib.new_person_id(), "Casey Example");
        let mut sam = Person::new(fixture.lib.new_person_id(), "Sam Example");
        sam.emails = vec!["sam@example.invalid".into()];
        fixture
            .lib
            .write(|tx| {
                tx.save_person(&me)?;
                tx.save_person(&casey)?;
                tx.save_person(&sam)
            })
            .unwrap();
        FencePeople { me, casey, sam }
    }

    /// A remote event and, closer to the session start (so it wins when
    /// eligible), a native event stamped with `generation`.
    fn fence_snapshot(
        at: chrono::DateTime<chrono::Utc>,
        generation: Option<u64>,
    ) -> Vec<broscribe_integrations::CalendarEvent> {
        let mut me = attendee("Me Example", Some("me@example.invalid"));
        me.is_self = true;
        vec![
            google_event(
                "Remote planning",
                at - chrono::Duration::minutes(5),
                Some(GOOGLE_AUTHORITY),
                vec![attendee("Jordan Example", Some("jordan@example.invalid"))],
            ),
            calendar_event(
                broscribe_integrations::IntegrationId::SystemCalendar,
                "Native planning",
                at,
                generation,
                vec![
                    me,
                    attendee("Riley Example", Some("riley@example.invalid")),
                    attendee("Sam Example", Some("sam@example.invalid")),
                ],
            ),
        ]
    }

    fn record_fence(
        fixture: &mut Fixture,
        people: &FencePeople,
        authority: &dyn CalendarAuthority,
        snapshot: impl FnOnce(
            chrono::DateTime<chrono::Utc>,
        ) -> Vec<broscribe_integrations::CalendarEvent>,
    ) -> Meeting {
        record_with_snapshot(
            fixture,
            meta(None, false),
            &[&people.casey.id],
            &[&people.sam.id],
            authority,
            snapshot,
        )
    }

    /// The helper stamps the snapshot with its live generation 3; `change`
    /// then happens to the helper before the final job consumes the snapshot.
    fn record_after_helper_change(
        change: impl FnOnce(&FakeCalendarAuthority),
    ) -> (Meeting, FencePeople) {
        let mut fixture = Fixture::new();
        let people = fence_people(&fixture);
        let authority = FakeCalendarAuthority::default();
        *authority.generation.lock().unwrap() = Some(3);
        *authority.google_authority.lock().unwrap() = Some(GOOGLE_AUTHORITY);
        let meeting = record_fence(&mut fixture, &people, &authority, |at| {
            let snapshot = fence_snapshot(
                at,
                authority
                    .active_generation(CalendarProvider::EventKit)
                    .unwrap(),
            );
            change(&authority);
            snapshot
        });
        (meeting, people)
    }

    fn has_email(meeting: &Meeting, email: &str) -> bool {
        meeting
            .participants
            .iter()
            .any(|p| p.email.as_deref() == Some(email))
    }

    /// The user's additions and removals hold whichever calendar context applied.
    fn assert_user_choices_kept(meeting: &Meeting, people: &FencePeople) {
        let roster = meeting.roster_person_ids(true);
        assert!(meeting.participants.iter().any(|p| {
            p.person_id.as_ref() == Some(&people.casey.id) && p.evidence.iter().any(|e| e == "user")
        }));
        assert!(roster.contains(&people.casey.id));
        assert!(!roster.contains(&people.sam.id));
        assert!(!has_email(meeting, "sam@example.invalid"));
    }

    fn assert_remote_context_only(meeting: &Meeting, people: &FencePeople) {
        assert_eq!(meeting.title.as_deref(), Some("Remote planning"));
        assert_eq!(meeting.title_source, Some(schema::TitleSource::Calendar));
        assert!(meeting.participants.iter().any(|p| {
            p.email.as_deref() == Some("jordan@example.invalid")
                && p.evidence.iter().any(|e| e == "calendar")
        }));
        assert!(meeting.hotwords.iter().any(|w| w == "Jordan Example"));
        assert!(!has_email(meeting, "riley@example.invalid"));
        assert!(!has_email(meeting, "me@example.invalid"));
        assert!(!meeting.roster_person_ids(true).contains(&people.me.id));
        assert!(
            !meeting
                .hotwords
                .iter()
                .any(|w| w == "Riley Example" || w == "Me Example")
        );
        assert_user_choices_kept(meeting, people);
    }

    #[test]
    fn record_native_snapshot_under_the_live_generation_gives_title_roster_and_me_priors() {
        let (meeting, people) = record_after_helper_change(|_| {});
        assert_eq!(meeting.title.as_deref(), Some("Native planning"));
        assert_eq!(meeting.title_source, Some(schema::TitleSource::Calendar));
        let calendar = |p: &schema::Participant| p.evidence.iter().any(|e| e == "calendar");
        assert!(
            meeting
                .participants
                .iter()
                .any(|p| p.email.as_deref() == Some("riley@example.invalid") && calendar(p))
        );
        let me = meeting
            .participants
            .iter()
            .find(|p| p.person_id.as_ref() == Some(&people.me.id))
            .unwrap();
        assert!(me.is_self && calendar(me));
        assert!(meeting.roster_person_ids(true).contains(&people.me.id));
        // Invitees off: calendar-only attendance leaves the suggestion roster
        // while its stored evidence and recognition words stay.
        assert!(!meeting.roster_person_ids(false).contains(&people.me.id));
        assert!(meeting.roster_person_ids(false).contains(&people.casey.id));
        assert!(meeting.hotwords.iter().any(|w| w == "Riley Example"));
        assert!(!has_email(&meeting, "jordan@example.invalid"));
        assert_user_choices_kept(&meeting, &people);
    }

    #[test]
    fn record_native_snapshot_revoked_disconnected_or_reconnected_before_use_keeps_remote_context()
    {
        // Revoking access and disconnecting leave no active generation;
        // reconnecting or reselecting calendars moves to a new one.
        for live in [None, Some(4)] {
            let (meeting, people) = record_after_helper_change(|authority| {
                *authority.generation.lock().unwrap() = live
            });
            assert_remote_context_only(&meeting, &people);
        }
    }

    #[test]
    fn record_snapshot_without_helper_answer_keeps_no_unverified_calendar_context() {
        // Without an answer neither the native nor the Google prior is
        // verified: both are dropped (fail closed); the user's choices stay.
        let unavailable: [&dyn CalendarAuthority; 2] = [&HelperDown, &UnsupportedCalendarAuthority];
        for authority in unavailable {
            let mut fixture = Fixture::new();
            let people = fence_people(&fixture);
            let meeting = record_fence(&mut fixture, &people, authority, |at| {
                fence_snapshot(at, Some(3))
            });
            assert_ne!(meeting.title_source, Some(schema::TitleSource::Calendar));
            assert!(!has_email(&meeting, "jordan@example.invalid"));
            assert!(!has_email(&meeting, "riley@example.invalid"));
            assert!(
                meeting
                    .participants
                    .iter()
                    .all(|p| !p.evidence.iter().any(|e| e == "calendar"))
            );
            assert_user_choices_kept(&meeting, &people);
        }
        // An unstamped native event is never accepted, even while opted in.
        let mut fixture = Fixture::new();
        let people = fence_people(&fixture);
        let authority = FakeCalendarAuthority::default();
        *authority.generation.lock().unwrap() = Some(3);
        *authority.google_authority.lock().unwrap() = Some(GOOGLE_AUTHORITY);
        let meeting = record_fence(&mut fixture, &people, &authority, |at| {
            fence_snapshot(at, None)
        });
        assert_remote_context_only(&meeting, &people);
    }

    /// Records the hotwords the recording's ASR is given before inference.
    struct HotwordAsr {
        inner: Box<dyn broscribe_models::Asr + Send>,
        words: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }
    impl broscribe_models::Asr for HotwordAsr {
        fn transcribe(&self, audio: &[f32]) -> Result<broscribe_models::AsrOutput> {
            self.inner.transcribe(audio)
        }
        fn accepts_hotwords(&self) -> bool {
            true
        }
        fn set_hotwords(&mut self, words: &[String]) -> Result<()> {
            self.words.lock().unwrap().extend_from_slice(words);
            Ok(())
        }
    }

    /// Google priors count only under the exact live pair: an unstamped event,
    /// a legacy event with only a scalar account generation (even the live
    /// one), one read under an older calendar selection or an older sign-in,
    /// one while Google is disconnected and one without a helper answer never
    /// reach inference (no title, attendee or hotword); the current pair does.
    /// Neither the native nor a Microsoft authority is asked to stand in.
    #[test]
    fn record_google_snapshot_needs_the_live_account_and_selection_pair_before_inference() {
        use broscribe_core::calendar::GoogleCalendarStamp;
        let previous_selection = GoogleCalendarStamp {
            selection_generation: GOOGLE_AUTHORITY.selection_generation - 1,
            ..GOOGLE_AUTHORITY
        };
        let previous_account = GoogleCalendarStamp {
            generation: GOOGLE_AUTHORITY.generation - 1,
            ..GOOGLE_AUTHORITY
        };
        for (case, live, accepted) in [
            ("current pair", Some(GOOGLE_AUTHORITY), true),
            ("unstamped", Some(GOOGLE_AUTHORITY), false),
            ("legacy scalar", Some(GOOGLE_AUTHORITY), false),
            ("previous selection", Some(GOOGLE_AUTHORITY), false),
            ("previous account", Some(GOOGLE_AUTHORITY), false),
            ("disconnected", None, false),
            ("helper down", Some(GOOGLE_AUTHORITY), false),
        ] {
            let mut fixture = Fixture::new();
            let authority = FakeCalendarAuthority::default();
            *authority.google_authority.lock().unwrap() = live;
            if case == "helper down" {
                *authority.google_error.lock().unwrap() = Some("helper_required");
            }
            let words = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let mut analysis = models();
            analysis.asr = Box::new(HotwordAsr {
                inner: analysis.asr,
                words: words.clone(),
            });
            let meeting = record_with_snapshot_models(
                &mut fixture,
                meta(None, false),
                &[],
                &[],
                &authority,
                &mut analysis,
                |at| {
                    let attendees = vec![attendee(
                        "Planning Example",
                        Some("planning@example.invalid"),
                    )];
                    let stamp = match case {
                        "unstamped" | "legacy scalar" => None,
                        "previous selection" => Some(previous_selection),
                        "previous account" => Some(previous_account),
                        _ => Some(GOOGLE_AUTHORITY),
                    };
                    let mut event = google_event("Google planning", at, stamp, attendees);
                    if case == "legacy scalar" {
                        // A pre-pair prior: the live account generation only.
                        event.account_generation = Some(GOOGLE_AUTHORITY.generation);
                    }
                    vec![event]
                },
            );
            assert!(
                authority.remote_queries.lock().unwrap().is_empty(),
                "{case}"
            );
            assert!(authority.queries.lock().unwrap().is_empty(), "{case}");
            assert_eq!(
                words
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|w| w == "Planning Example"),
                accepted,
                "{case}: hotwords given to ASR before inference"
            );
            assert_eq!(
                meeting.title.as_deref() == Some("Google planning"),
                accepted,
                "{case}"
            );
            assert_eq!(
                has_email(&meeting, "planning@example.invalid"),
                accepted,
                "{case}"
            );
            assert_eq!(
                meeting.hotwords.iter().any(|w| w == "Planning Example"),
                accepted,
                "{case}"
            );
        }
    }

    fn journal_root(fixture: &Fixture) -> std::path::PathBuf {
        fixture._tmp.path().join("journal")
    }

    fn provisional_input(
        dir: &std::path::Path,
        cutoff: broscribe_capture::journal::Cutoff,
    ) -> RecordInput {
        RecordInput {
            session_id: "synthetic-session".into(),
            journal_dir: dir.to_owned(),
            cutoff: Some(broscribe_ipc::ChunkCutoff {
                chunks: BTreeMap::from([
                    (broscribe_ipc::Track::Mic, cutoff.mic.unwrap()),
                    (broscribe_ipc::Track::System, cutoff.system.unwrap()),
                ]),
                recording_s: 2.0,
            }),
            partial_rescue: None,
        }
    }

    #[test]
    fn r37_delayed_provisional_finishes_after_the_final_job() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir();
        let preview = provisional_input(dir, writer.cutoff());
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let key =
            RecordInput::provisional_key(&preview.session_id, preview.cutoff.as_ref().unwrap());
        let queued = fixture
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_PROVISIONAL_KIND,
                    &key,
                    serde_json::to_value(&preview).unwrap(),
                )
            })
            .unwrap();
        let final_input = final_input(dir);
        writer.finish(2_000_000_000, "user").unwrap();
        let encoder = FakeEncoder::default();
        let final_lease = claim(&fixture, &final_input, false);
        let meeting = run(
            &fixture.env(),
            &mut models(),
            &final_lease,
            &final_input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        final_lease.release(&fixture.lib).unwrap();
        assert!(!preview.journal_dir.exists());

        let lease = queue
            .claim(&fixture.lib, &queued, &fixture.probe)
            .unwrap()
            .unwrap();
        let saved = fixture.lib.load_meeting(&meeting).unwrap();
        let (id, publication) = run_with_publication(
            &fixture.env(),
            &mut models(),
            &lease,
            &preview,
            true,
            &encoder,
            &NoQuery,
            &|| {},
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        assert_eq!(id, meeting);
        assert!(publication.is_none());
        assert_eq!(queue.get(&queued).unwrap().state, JobState::Done);
        assert_eq!(fixture.lib.load_meeting(&id).unwrap(), saved);
    }

    #[test]
    fn r37_title_from_a_copied_profile_keeps_the_peers_meeting() {
        use broscribe_core::ledger::{Kind, Owner, Store};
        use broscribe_core::lifecycle::{self, SessionTitleOutcome};
        let fixture = Fixture::new();
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let preview = provisional_input(writer.dir(), writer.cutoff());
        let journals = Store::journal(&journal_root(&fixture), fixture.lib.root());
        let session = Owner::Session(preview.session_id.clone());
        journals
            .record(&session, writer.dir(), Kind::Journal)
            .unwrap();
        let lease = claim(&fixture, &preview, true);
        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &preview,
            true,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        let root = fixture._tmp.path().join("copied-profile").join("journal");
        let copy = root.join(&preview.session_id);
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::copy(writer.dir().join("session.json"), copy.join("session.json")).unwrap();
        let copied_journals = Store::journal(&root, fixture.lib.root());
        for owner in [session, Owner::Meeting(id.clone())] {
            copied_journals
                .write(&journals.read(&owner).unwrap().unwrap())
                .unwrap();
        }
        let title = fixture.lib.load_meeting(&id).unwrap().title;

        let result = lifecycle::set_session_title(
            &fixture.lib,
            &root,
            &preview.session_id,
            "Local copy",
            || Ok(()),
        )
        .unwrap();
        assert_eq!(fixture.lib.load_meeting(&id).unwrap().title, title);
        assert!(matches!(
            result,
            SessionTitleOutcome::Saved {
                meeting_id: None,
                ..
            }
        ));
        assert_eq!(
            lifecycle::read_session_title(&copy).unwrap().unwrap().title,
            "Local copy"
        );
        assert!(
            lifecycle::read_session_title(writer.dir())
                .unwrap()
                .is_none()
        );
    }

    /// Title edits on the provisional meeting (t1), the stopped session (t2)
    /// and none from the calendar: the latest explicit edit wins in the final
    /// meeting, and an edit after saving is routed to the meeting.
    #[test]
    fn record_latest_user_title_wins_across_provisional_session_and_final() {
        use broscribe_core::lifecycle::{self, SessionTitleOutcome};
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        writer
            .set_meta(meta(Some("Typed at start"), false))
            .unwrap();
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        let input = provisional_input(&dir, writer.cutoff());
        let lease = claim(&fixture, &input, true);
        let encoder = FakeEncoder::default();
        let provisional = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            true,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        let t1 = lifecycle::set_meeting_title(
            &fixture.lib,
            &journal_root(&fixture),
            &provisional,
            "Provisional rename",
        )
        .unwrap();
        assert_eq!(t1.session_id.as_deref(), Some("synthetic-session"));
        writer.finish(2_000_000_000, "user").unwrap();
        // Stopped, final job not run yet: the session is still renamable.
        lifecycle::set_session_title(
            &fixture.lib,
            &journal_root(&fixture),
            "synthetic-session",
            "Renamed after stop",
            || Ok(()),
        )
        .unwrap();
        let input = RecordInput {
            cutoff: None,
            ..input
        };
        let lease = claim(&fixture, &input, false);
        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        assert_eq!(
            id, provisional,
            "the provisional meeting became the final one"
        );
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert_eq!(meeting.title.as_deref(), Some("Renamed after stop"));
        assert_eq!(meeting.title_source, Some(schema::TitleSource::User));
        assert!(!dir.exists());
        assert_eq!(
            lifecycle::set_session_title(
                &fixture.lib,
                &journal_root(&fixture),
                "synthetic-session",
                "Too late",
                || Ok(()),
            )
            .unwrap(),
            SessionTitleOutcome::AlreadyPublished { meeting_id: id }
        );
    }

    /// Encodes like [`FakeEncoder`], then the user discards the session
    /// while the final job is still working (before its commit).
    struct DiscardDuringEncode {
        inner: FakeEncoder,
        journal_root: std::path::PathBuf,
    }

    impl AudioEncoder for DiscardDuringEncode {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn extension(&self) -> &str {
            self.inner.extension()
        }
        fn encode(
            &self,
            out: &std::path::Path,
            settings: &broscribe_platform::encoder::EncodeSettings,
            tracks: &mut [broscribe_platform::encoder::EncoderTrack<'_>],
        ) -> broscribe_platform::Result<Vec<broscribe_platform::encoder::EncodedTrack>> {
            let encoded = self.inner.encode(out, settings, tracks)?;
            // The encoder writes in the stage's private folder; the stage
            // name and that folder are both reserved in the job record.
            let private = out.parent().unwrap();
            let dir = private.parent().unwrap();
            let job: broscribe_core::queue::Job =
                broscribe_core::fsutil::read_json(&dir.join(broscribe_core::queue::JOB_JSON))?;
            for name in [out.file_name().unwrap(), private.file_name().unwrap()] {
                assert_eq!(
                    job.owned_files.get(name.to_str().unwrap()),
                    Some(&broscribe_core::ledger::Mark::UnfinishedStage)
                );
            }
            broscribe_core::lifecycle::write_discard_intent(
                &self.journal_root,
                "synthetic-session",
            )
            .unwrap();
            Ok(encoded)
        }
    }

    fn assert_no_staged_audio(lease: &LeaseHandle) {
        for entry in std::fs::read_dir(lease.job_dir()).unwrap() {
            let name = entry.unwrap().file_name();
            let name = name.to_string_lossy();
            assert!(
                !name.starts_with("audio.") && !name.starts_with(".broscribe-out-"),
                "encoded audio left in the job folder: {name}"
            );
        }
    }

    #[test]
    fn record_discarded_session_never_publishes_or_keeps_encoded_audio() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        // Discarded during inference/encoding: the commit refuses.
        let lease = claim(&fixture, &input, false);
        let encoder = DiscardDuringEncode {
            inner: FakeEncoder::default(),
            journal_root: journal_root(&fixture),
        };
        let err = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        assert_eq!(err.code(), broscribe_core::lifecycle::RECORDING_DISCARDED);
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
        assert_no_staged_audio(&lease);
        assert!(
            dir.exists(),
            "the discard cleanup, not the job, removes the journal"
        );
        // A retry (failed-retryable job) refuses before any work.
        let err = run_final(&fixture, &lease, &input).unwrap_err();
        assert_eq!(err.code(), broscribe_core::lifecycle::RECORDING_DISCARDED);
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
    }

    #[test]
    fn damaged_cleanup_list_does_not_block_final_recording_publication() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let list = fixture
            .lib
            .root()
            .join(broscribe_core::cleanup::PENDING_FILE);
        std::fs::write(&list, b"{").unwrap();

        let id = run_final(&fixture, &lease, &input).unwrap();
        assert_eq!(
            fixture.lib.load_meeting(&id).unwrap().processing.status,
            ProcessingStatus::Done
        );
        assert!(!dir.exists());
    }

    #[test]
    fn record_calendar_attendees_join_known_people_in_roster_except_removed() {
        let mut fixture = Fixture::new();
        let mut casey = Person::new(fixture.lib.new_person_id(), "Casey Example");
        casey.emails = vec!["casey@example.invalid".into()];
        let robin = Person::new(fixture.lib.new_person_id(), "Robin Example");
        let mut sam = Person::new(fixture.lib.new_person_id(), "Sam Example");
        sam.emails = vec!["sam@example.invalid".into()];
        fixture
            .lib
            .write(|tx| {
                tx.save_person(&casey)?;
                tx.save_person(&robin)?;
                tx.save_person(&sam)
            })
            .unwrap();
        let meeting = record_with_calendar(
            &mut fixture,
            meta(None, false),
            vec![
                // Exact e-mail wins over a differently written display name.
                attendee("C. Example", Some("CASEY@example.invalid")),
                // A person without e-mails matches by name.
                attendee("Robin Example", Some("robin@example.invalid")),
                attendee("Sam Example", Some("sam@example.invalid")),
                attendee("Unknown Example", Some("unknown@example.invalid")),
            ],
            &[&sam.id],
        );
        let roster = meeting.roster_person_ids(true);
        assert!(roster.contains(&casey.id));
        assert!(roster.contains(&robin.id));
        assert!(!roster.contains(&sam.id));
        assert!(
            !meeting
                .participants
                .iter()
                .any(|p| p.email.as_deref() == Some("sam@example.invalid")),
            "the calendar never re-adds a person removed during the recording"
        );
        let unknown = meeting
            .participants
            .iter()
            .find(|p| p.email.as_deref() == Some("unknown@example.invalid"))
            .unwrap();
        assert!(unknown.person_id.is_none());
        assert_eq!(
            meeting
                .participants
                .iter()
                .filter(|p| p.person_id.as_ref() == Some(&casey.id))
                .count(),
            1
        );
    }

    #[test]
    fn a_row_holds_the_address_of_an_invitation_or_none() {
        let mut ada = Person::new(broscribe_core::PersonId::parse("p-a1a1a1").unwrap(), "Ada");
        ada.emails = vec!["ada@home.invalid".into(), "ada@work.invalid".into()];
        let row = |evidence: &str, email: Option<&str>| schema::Participant {
            name: Some("Ada".into()),
            email: email.map(Into::into),
            person_id: (evidence != "calendar").then(|| ada.id.clone()),
            evidence: vec![evidence.into()],
            ..Default::default()
        };
        let joined = |rows: Vec<schema::Participant>| {
            let id = broscribe_core::MeetingId::parse("m-a1a1a1").unwrap();
            let mut meeting = Meeting::new(id, schema::Source::Recording, schema::now());
            meeting.participants = rows;
            link_calendar_attendees(&mut meeting, std::slice::from_ref(&ada), &[]);
            assert_eq!(meeting.participants.len(), 1, "{:?}", meeting.participants);
            meeting.participants.remove(0)
        };
        let work = || row("calendar", Some("ada@work.invalid"));
        let home = row("calendar", Some("ada@home.invalid"));
        for evidence in ["user", "roster"] {
            let app = || row(evidence, Some("ada@home.invalid"));
            let first = joined(vec![app(), work(), home.clone()]);
            assert_eq!(first.email.as_deref(), Some("ada@work.invalid"));
            // The calendar gave a name only.
            assert_eq!(joined(vec![app(), row("calendar", None)]).email, None);
        }
    }

    #[test]
    fn a_row_joined_by_the_users_own_invitation_is_the_users() {
        // Invited at an address that is not in the profile.
        let ada = Person::new(broscribe_core::PersonId::parse("p-a1a1a1").unwrap(), "Ada");
        let id = broscribe_core::MeetingId::parse("m-a1a1a1").unwrap();
        let mut meeting = Meeting::new(id, schema::Source::Recording, schema::now());
        meeting.participants = vec![
            schema::Participant {
                person_id: Some(ada.id.clone()),
                evidence: vec!["user".into()],
                ..Default::default()
            },
            schema::Participant {
                name: Some("Ada".into()),
                email: Some("ada@work.invalid".into()),
                is_self: true,
                evidence: vec!["calendar".into()],
                ..Default::default()
            },
        ];
        link_calendar_attendees(&mut meeting, std::slice::from_ref(&ada), &[]);
        assert_eq!(meeting.participants.len(), 1);
        assert!(meeting.participants[0].is_self);
    }

    #[test]
    fn record_copies_no_address_of_a_profile_into_the_meeting() {
        let mut fixture = Fixture::new();
        let mut casey = Person::new(fixture.lib.new_person_id(), "Casey Example");
        casey.emails = vec!["casey@example.invalid".into()];
        fixture.lib.write(|tx| tx.save_person(&casey)).unwrap();
        let meeting = record_with_snapshot(
            &mut fixture,
            meta(None, false),
            &[&casey.id],
            &[],
            &NoQuery,
            |at| {
                let named = vec![attendee("Casey Example", None)];
                vec![google_event(
                    "Synthetic planning",
                    at,
                    Some(GOOGLE_AUTHORITY),
                    named,
                )]
            },
        );
        let [row] = &meeting.participants[..] else {
            panic!("one person: {:?}", meeting.participants)
        };
        assert_eq!(row.person_id.as_ref(), Some(&casey.id));
        assert_eq!(
            (row.email.as_deref(), &row.evidence[..]),
            (None, &["user".into(), "calendar".into()][..])
        );
        // The rendered record shows the one the profile has now.
        let dir = fixture.lib.meeting_dir(&meeting.id).unwrap();
        let shown = std::fs::read_to_string(dir.join("meeting.md")).unwrap();
        assert!(shown.contains("casey@example.invalid"), "{shown}");
    }

    /// The addresses a finished recording keeps: the same in the meeting, the
    /// index and the Follow-up drafts.
    fn kept_addresses(lib: &Library, meeting: &Meeting) -> Vec<String> {
        let rows = meeting.participants.iter();
        let kept: Vec<String> = rows.filter_map(|p| p.email.clone()).collect();
        let index = Index::open_readonly(lib.root()).unwrap();
        for domain in ["one.invalid", "two.invalid", "three.invalid"] {
            let query = broscribe_core::index::SearchQuery {
                text: Some(domain.into()),
                ..Default::default()
            };
            let found = index.search_meetings(&query).unwrap().len();
            let expected = kept.iter().filter(|a| a.ends_with(domain)).count();
            assert_eq!(found, expected, "{domain}");
        }
        let offered = broscribe_core::follow_up::FollowUp::participant_addresses(lib, meeting);
        assert_eq!(offered.unwrap(), kept);
        kept
    }

    fn save_people(lib: &Library, people: &[&Person]) {
        ops::with_index(lib, |tx, index| {
            for person in people {
                tx.save_person(person)?;
                index.upsert_person(tx, person)?;
            }
            Ok(())
        })
        .unwrap();
    }

    /// The calendar snapshot of the session still has both addresses.
    #[test]
    fn record_final_pass_never_brings_back_the_address_of_a_forgotten_guest() {
        for voice_only in [true, false] {
            let mut fixture = Fixture::new();
            let mut sam = Person::new(fixture.lib.new_person_id(), "Sam Example");
            sam.emails = vec!["sam@one.invalid".into()];
            // Known only by a typed name.
            let kim = Person::new(fixture.lib.new_person_id(), "Kim Example");
            let lib = fixture.lib.clone();
            save_people(&lib, &[&sam, &kim]);
            let meeting =
                record_with_snapshot(&mut fixture, meta(None, false), &[], &[], &NoQuery, |at| {
                    ops::with_index(&lib, |tx, index| {
                        for person in [&sam, &kim] {
                            if voice_only {
                                ops::forget_voice(tx, index, person.id.as_str())?;
                            } else {
                                ops::forget_person(tx, index, person.id.as_str())?;
                            }
                        }
                        Ok(())
                    })
                    .unwrap();
                    let guests = vec![
                        attendee("Sam Example", Some("sam@one.invalid")),
                        attendee("Kim Example", Some("kim@two.invalid")),
                        attendee("Riley Example", Some("riley@three.invalid")),
                    ];
                    let google = Some(GOOGLE_AUTHORITY);
                    vec![google_event("Synthetic planning", at, google, guests)]
                });
            let all = ["sam@one.invalid", "kim@two.invalid", "riley@three.invalid"];
            let expected = if voice_only { &all[..] } else { &all[2..] };
            assert_eq!(kept_addresses(&lib, &meeting), expected);
        }
    }

    #[test]
    fn record_final_pass_gives_no_namesake_the_invitation_of_a_forgotten_person() {
        // The namesake can also be there under another name. The app can also
        // list the forgotten person, invited with an address or not.
        let address = Some("kim@two.invalid");
        for (roster, address) in [
            (None, address),
            (Some("Kim B"), address),
            (Some("Kim Example"), address),
            (Some("Kim Example"), None),
        ] {
            let mut fixture = Fixture::new();
            let lib = fixture.lib.clone();
            // Neither profile has an address: the invitation is linked by name.
            let mut kims = ["p-000001", "p-000002"]
                .map(|id| Person::new(broscribe_core::PersonId::parse(id).unwrap(), "Kim Example"));
            kims[1].aliases.push("Kim B".into());
            save_people(&lib, &[&kims[0], &kims[1]]);
            let prepare = |dir: &std::path::Path, at| {
                let guests = vec![attendee("Kim Example", address)];
                let google = Some(GOOGLE_AUTHORITY);
                let events = vec![google_event("Synthetic planning", at, google, guests)];
                let calendar = broscribe_integrations::CalendarCache { events };
                let path = dir.join("calendar.json");
                broscribe_core::fsutil::write_json_atomic(&path, &calendar).unwrap();
                prove(&path);
                let member = |name: &str| broscribe_readers::RosterMember {
                    name: name.into(),
                    email: None,
                    is_self: false,
                };
                let roster = broscribe_readers::RosterEvent {
                    observed_s: 1.0,
                    members: roster.map(member).into_iter().collect(),
                };
                let path = dir.join("roster.json");
                broscribe_core::fsutil::write_json_atomic(&path, &roster).unwrap();
                prove(&path);
            };
            let read = |id: &MeetingId| {
                let meeting = lib.load_meeting(id).unwrap();
                let kept = kept_addresses(&lib, &meeting);
                let rows = meeting.participants.into_iter();
                let rows: Vec<_> = rows.map(|p| (p.name.unwrap(), p.person_id)).collect();
                (rows, kept)
            };
            let there = roster.filter(|name| *name == "Kim B");
            let there = there.map(|name| (name.to_owned(), Some(kims[1].id.clone())));
            let guest = |id: Option<&Person>| ("Kim Example".to_owned(), id.map(|p| p.id.clone()));
            let invited = Vec::from_iter(address.map(String::from));
            let id = record_passes(&mut fixture, prepare, |_, id| {
                let mut rows = Vec::from_iter(there.clone());
                rows.push(guest(Some(&kims[0])));
                assert_eq!(read(id), (rows, invited));
                ops::with_index(&lib, |tx, index| {
                    ops::forget_person(tx, index, kims[0].id.as_str())
                })
                .unwrap();
            });
            let rows = vec![there.unwrap_or_else(|| guest(None))];
            assert_eq!(read(&id), (rows, vec![]), "{roster:?} {address:?}");
        }
    }

    #[test]
    fn record_saves_the_recording_when_a_forget_mark_cannot_be_read() {
        let mut fixture = Fixture::new();
        let lib = fixture.lib.clone();
        let kim = Person::new(lib.new_person_id(), "Kim Example");
        save_people(&lib, &[&kim]);
        let prepare = |dir: &std::path::Path, at| {
            let guests = vec![attendee("Lee Example", Some("lee@two.invalid"))];
            let google = Some(GOOGLE_AUTHORITY);
            let events = vec![google_event("Synthetic planning", at, google, guests)];
            let calendar = broscribe_integrations::CalendarCache { events };
            let path = dir.join("calendar.json");
            broscribe_core::fsutil::write_json_atomic(&path, &calendar).unwrap();
            prove(&path);
            let member = |name: &str| broscribe_readers::RosterMember {
                name: name.into(),
                email: None,
                is_self: false,
            };
            let roster = broscribe_readers::RosterEvent {
                observed_s: 1.0,
                members: vec![member("Kim Example"), member("Riley Example")],
            };
            let path = dir.join("roster.json");
            broscribe_core::fsutil::write_json_atomic(&path, &roster).unwrap();
            prove(&path);
        };
        let rows = |id: &MeetingId| {
            let rows = lib.load_meeting(id).unwrap().participants.into_iter();
            rows.map(|p| (p.name.unwrap(), p.person_id, p.email))
                .collect::<Vec<_>>()
        };
        let row = |name: &str, person: Option<&Person>, email: Option<&str>| {
            let person = person.map(|p| p.id.clone());
            (name.to_owned(), person, email.map(String::from))
        };
        let id = record_passes(&mut fixture, prepare, |_, id| {
            let before = [
                row("Kim Example", Some(&kim), None),
                row("Riley Example", None, None),
                row("Lee Example", None, Some("lee@two.invalid")),
            ];
            assert_eq!(rows(id), before);
            for name in ["kim example", "riley example", "lee example"] {
                let mark = &schema::sha256_hex(name.as_bytes())[..16];
                let mark = lib.root().join(ops::FORGOTTEN_DIR).join(mark);
                std::fs::create_dir_all(mark).unwrap();
            }
        });
        let after = ["Kim Example", "Riley Example", "Lee Example"];
        assert_eq!(rows(&id), after.map(|name| row(name, None, None)));
    }

    /// [`NoQuery`] until the check before the final commit, when this runs.
    struct BeforeCommit<F>(std::sync::atomic::AtomicU32, F);
    impl<F: Fn() + Send + Sync> CalendarAuthority for BeforeCommit<F> {
        fn active_generation(&self, provider: CalendarProvider) -> Result<Option<u64>> {
            NoQuery.active_generation(provider)
        }
        fn remote_authority(
            &self,
            account: &broscribe_core::calendar::AccountRef,
        ) -> Result<Option<broscribe_core::calendar::AccountAuthority>> {
            NoQuery.remote_authority(account)
        }
        fn google_authority(
            &self,
        ) -> Result<Option<broscribe_core::calendar::GoogleCalendarStamp>> {
            if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                self.1();
            }
            NoQuery.google_authority()
        }
    }

    /// Their marks do not name an address that left the profile before.
    #[test]
    fn record_drops_the_invitation_of_a_person_who_goes_while_it_runs() {
        let mut fixture = Fixture::new();
        let lib = fixture.lib.clone();
        let mut sam = Person::new(fixture.lib.new_person_id(), "Sam Example");
        sam.emails = vec!["sam@one.invalid".into()];
        save_people(&lib, &[&sam]);
        let gone = BeforeCommit(Default::default(), || {
            let mut sam = sam.clone();
            sam.emails.clear();
            save_people(&lib, &[&sam]);
            ops::with_index(&lib, |tx, index| {
                ops::forget_person(tx, index, sam.id.as_str())
            })
            .unwrap();
        });
        let meeting =
            record_with_snapshot(&mut fixture, meta(None, false), &[], &[], &gone, |at| {
                let guests = vec![attendee("S. at work", Some("sam@one.invalid"))];
                let google = Some(GOOGLE_AUTHORITY);
                vec![google_event("Synthetic planning", at, google, guests)]
            });
        assert_eq!(
            gone.0.into_inner(),
            2,
            "once before the analysis, once after"
        );
        assert!(lib.list_people().unwrap().is_empty());
        assert_eq!(kept_addresses(&lib, &meeting), [""; 0]);
    }

    /// The profile it was merged into had no address when the pass began.
    #[test]
    fn record_keeps_the_invitation_of_a_person_merged_while_it_runs() {
        let mut fixture = Fixture::new();
        let lib = fixture.lib.clone();
        let mut kims = ["p-000001", "p-000002", "p-000003"]
            .map(|id| Person::new(broscribe_core::PersonId::parse(id).unwrap(), "Kim Example"));
        kims[0].emails = vec!["kim@two.invalid".into()];
        let [source, keep, namesake] = &kims;
        save_people(&lib, &[source, keep, namesake]);
        let merged = BeforeCommit(Default::default(), || {
            let pair = ops::PersonPair::new(source.id.clone(), keep.id.clone());
            let request = ops::MergePeople {
                source: source.id.clone(),
                keep: keep.id.clone(),
                revision: ops::preview_person_merge(&lib, &pair, "synthetic")
                    .unwrap()
                    .revision,
            };
            ops::with_index(&lib, |tx, index| {
                ops::merge_people(tx, index, &request, "synthetic", None)?;
                ops::forget_person(tx, index, namesake.id.as_str())
            })
            .unwrap();
        });
        let meeting =
            record_with_snapshot(&mut fixture, meta(None, false), &[], &[], &merged, |at| {
                let guests = vec![attendee("Kim Example", Some("kim@two.invalid"))];
                let google = Some(GOOGLE_AUTHORITY);
                vec![google_event("Synthetic planning", at, google, guests)]
            });
        assert_eq!(meeting.participants[0].person_id.as_ref(), Some(&keep.id));
        assert_eq!(kept_addresses(&lib, &meeting), ["kim@two.invalid"]);
    }

    #[test]
    fn record_detected_window_title_yields_to_calendar_but_typed_title_stays() {
        let mut detected = Fixture::new();
        let meeting = record_with_calendar(
            &mut detected,
            meta(Some("Meet - synthetic window"), true),
            Vec::new(),
            &[],
        );
        assert_eq!(meeting.title.as_deref(), Some("Synthetic planning"));
        assert_eq!(meeting.title_source, Some(schema::TitleSource::Calendar));
        let mut typed = Fixture::new();
        let meeting = record_with_calendar(
            &mut typed,
            meta(Some("Typed title"), false),
            Vec::new(),
            &[],
        );
        assert_eq!(meeting.title.as_deref(), Some("Typed title"));
        assert_eq!(meeting.title_source, Some(schema::TitleSource::User));
    }

    #[test]
    fn record_uses_the_sessions_echo_handling_over_the_setup_default() {
        let mut fixture = Fixture::new();
        let mut session = meta(None, false);
        session.echo_handling = Some("residue_gating".into());
        let meeting = record_with_calendar(&mut fixture, session, Vec::new(), &[]);
        let report = meeting.processing.echo_report.unwrap();
        assert_eq!(report["requested"], "residue_gating");
        let mut unknown = meta(None, false);
        unknown.echo_handling = Some("future_mode".into());
        assert_eq!(session_echo_handling(&unknown), None);
        assert_eq!(session_echo_handling(&meta(None, false)), None);
    }
    use super::*;
    use crate::testutil::Fixture;
    use broscribe_capture::journal::{JournalWriter, SessionMeta};
    use broscribe_core::{
        config::Thresholds,
        queue::{Queue, RECORD_FINAL_KIND, RECORD_PROVISIONAL_KIND},
        schema::{Person, Strength, Voiceprint, VoiceprintKind, VoiceprintSource, Voiceprints},
    };
    use broscribe_dsp::synth::{Voice, speech_like};
    use broscribe_models::fakes::{FakeAsr, FakeModelProvider};
    use broscribe_models::{ModelProvider, SpeakerEmbedder, SpeechSegment, Vad};
    use broscribe_platform::{
        CalendarProvider, DecoderChain, FakeCalendarAuthority, UnsupportedCalendarAuthority,
        encoder::{FakeEncodedDecoder, FakeEncoder},
    };
    use std::collections::{BTreeMap, BTreeSet};

    // Text without token times: the segment is the speech region.
    struct UntimedAsr;
    impl broscribe_models::Asr for UntimedAsr {
        fn transcribe(&self, _: &[f32]) -> Result<broscribe_models::AsrOutput> {
            Ok(broscribe_models::AsrOutput {
                text: "synthetic speech".into(),
                tokens: Vec::new(),
            })
        }
        fn accepts_hotwords(&self) -> bool {
            false
        }
    }

    struct WholeVad;
    impl Vad for WholeVad {
        fn segments(&mut self, samples: &[f32]) -> Result<Vec<SpeechSegment>> {
            Ok(if samples.iter().any(|s| s.abs() > 1e-6) {
                vec![SpeechSegment {
                    start_s: 0.0,
                    end_s: samples.len() as f64 / 16000.0,
                }]
            } else {
                Vec::new()
            })
        }
    }
    // Deliberately simple fake voice identity, independent of ASR and speaker
    // routing: high- and low-level synthetic fixtures represent different voices.
    struct LevelEmbedder;
    impl SpeakerEmbedder for LevelEmbedder {
        fn model_id(&self) -> &str {
            "synthetic-level"
        }
        fn dim(&self) -> usize {
            2
        }
        fn embed(&self, samples: &[f32]) -> Result<Option<Vec<f32>>> {
            let rms =
                (samples.iter().map(|s| s * s).sum::<f32>() / samples.len().max(1) as f32).sqrt();
            Ok((rms > 1e-6).then(|| {
                if rms > 0.04 {
                    vec![1.0, 0.0]
                } else {
                    vec![0.0, 1.0]
                }
            }))
        }
    }
    fn models() -> ModelSet {
        let mut models = FakeModelProvider::default()
            .load(&broscribe_core::config::Profile::default())
            .unwrap();
        models.vad = Box::new(WholeVad);
        models.embedder = Box::new(LevelEmbedder);
        models.asr = Box::new(FakeAsr::new(&[
            "alpha", "beta", "gamma", "delta", "epsilon",
        ]));
        models
    }
    fn speech(seconds: f64, level: f32, seed: u64) -> Vec<f32> {
        use std::collections::HashMap;
        use std::sync::{Mutex, OnceLock};
        type SpeechKey = (u64, u32, u64);
        type SpeechCache = Mutex<HashMap<SpeechKey, Vec<f32>>>;
        static CACHE: OnceLock<SpeechCache> = OnceLock::new();
        let key: SpeechKey = (seconds.to_bits(), level.to_bits(), seed);
        let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Some(cached) = cache.lock().unwrap().get(&key) {
            return cached.clone();
        }
        let generated = speech_like(
            16000,
            seconds,
            Voice {
                seed,
                f0_hz: 130.0 + seed as f64 * 10.0,
                level_dbfs: level,
            },
        );
        cache.lock().unwrap().insert(key, generated.clone());
        generated
    }
    fn enroll_me(fixture: &mut Fixture) {
        fixture.config.identity.insert(
            "synthetic-level".into(),
            Thresholds {
                auto_name: Some(0.8),
                ..Default::default()
            },
        );
        let mut person = Person::new(fixture.lib.new_person_id(), "Synthetic Me");
        person.is_self = true;
        let mut prints = Voiceprints::empty(person.id.clone());
        prints.embeddings.push(Voiceprint {
            id: "synthetic-enrollment".into(),
            model: "synthetic-level".into(),
            dim: 2,
            vector_b64: schema::encode_vector(&[1.0, 0.0]),
            source: VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 3.0),
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        });
        fixture
            .lib
            .write(|tx| {
                tx.save_person(&person)?;
                tx.save_voiceprints(&prints)
            })
            .unwrap();
    }
    fn claim(fixture: &Fixture, input: &RecordInput, provisional: bool) -> LeaseHandle {
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let kind = if provisional {
            RECORD_PROVISIONAL_KIND
        } else {
            RECORD_FINAL_KIND
        };
        let key = if let Some(cutoff) = &input.cutoff {
            RecordInput::provisional_key(&input.session_id, cutoff)
        } else {
            input.session_id.clone()
        };
        let id = fixture
            .lib
            .write(|tx| queue.enqueue(tx, kind, &key, serde_json::to_value(input).unwrap()))
            .unwrap();
        queue
            .claim(&fixture.lib, &id, &fixture.probe)
            .unwrap()
            .unwrap()
    }

    fn run_final(fixture: &Fixture, lease: &LeaseHandle, input: &RecordInput) -> Result<MeetingId> {
        run(
            &fixture.env(),
            &mut models(),
            lease,
            input,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
    }

    fn writer(fixture: &Fixture) -> JournalWriter {
        let mut writer = JournalWriter::create(
            &fixture._tmp.path().join("journal"),
            "synthetic-session",
            SessionMeta {
                library_root: Some(fixture.lib.root().canonicalize().unwrap()),
                setup: Some("headphones".into()),
                language: Some("en".into()),
                ..Default::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        for track in CaptureTrack::ALL {
            writer.begin_segment(track, 0, None, 16000, 0).unwrap();
        }
        broscribe_core::ledger::Store::journal(&journal_root(fixture), fixture.lib.root())
            .record(
                &broscribe_core::ledger::Owner::Session("synthetic-session".into()),
                writer.dir(),
                broscribe_core::ledger::Kind::Journal,
            )
            .unwrap();
        writer
    }

    #[test]
    fn final_recording_retains_a_confirmed_participant_after_a_merge() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let source = Person::new(fixture.lib.new_person_id(), "Synthetic Source");
        let keep = Person::new(fixture.lib.new_person_id(), "Synthetic Target");
        let missing = Person::new(fixture.lib.new_person_id(), "Synthetic Unlinked");
        let model = "synthetic-level";
        ops::with_index(&fixture.lib, |tx, index| {
            for person in [&source, &keep] {
                tx.save_person(person)?;
                index.upsert_person(tx, person)?;
                let mut prints = Voiceprints::empty(person.id.clone());
                prints.embeddings.push(Voiceprint {
                    id: format!("synthetic-{}", person.id),
                    model: model.into(),
                    dim: 2,
                    vector_b64: schema::encode_vector(&[0.0, 1.0]),
                    source: VoiceprintSource::new(VoiceprintKind::Enrollment, 0.0, 2.0),
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: schema::now(),
                });
                tx.save_voiceprints(&prints)?;
            }
            Ok(())
        })
        .unwrap();
        let mut writer = writer(&fixture);
        for person in [&source, &missing] {
            writer
                .set_participant(person.id.as_str(), &person.name, true)
                .unwrap();
        }
        writer
            .append(CaptureTrack::System, 0, &speech(2.0, -18.0, 3))
            .unwrap();
        let input = final_input(writer.dir());
        writer.finish(2_000_000_000, "user").unwrap();

        let duplicate = ops::person_duplicates(&fixture.lib, model, None)
            .unwrap()
            .remove(0);
        let request = ops::MergePeople {
            keep: keep.id.clone(),
            source: source.id.clone(),
            revision: duplicate.revision,
        };
        ops::with_index(&fixture.lib, |tx, index| {
            ops::merge_people(tx, index, &request, model, None)
        })
        .unwrap();
        assert!(!fixture.lib.person_dir(&source.id).exists());

        let lease = claim(&fixture, &input, false);
        let id = run_final(&fixture, &lease, &input).unwrap();
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        let participant = |name: &str| {
            meeting
                .participants
                .iter()
                .find(|p| p.name.as_deref() == Some(name))
                .unwrap()
        };
        assert_eq!(participant(&source.name).person_id.as_ref(), Some(&keep.id));
        assert_eq!(participant(&missing.name).person_id, None);
    }

    #[test]
    fn final_worker_refuses_a_foreign_or_unbound_journal() {
        let fixture = Fixture::new();
        let origin = Fixture::new();
        let mut writer = writer(&origin);
        writer
            .append(CaptureTrack::System, 0, &speech(2.0, -18.0, 3))
            .unwrap();
        let input = final_input(writer.dir());
        let mut manifest = writer.finish(2_000_000_000, "user").unwrap();
        let lease = claim(&fixture, &input, false);
        for code in [journal::LIBRARY_MISMATCH, journal::LIBRARY_UNKNOWN] {
            let before = std::fs::read(input.journal_dir.join(journal::MANIFEST_FILE)).unwrap();
            let error = run_final(&fixture, &lease, &input).unwrap_err();
            assert_eq!(error.code(), code);
            assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
            assert_eq!(
                std::fs::read(input.journal_dir.join(journal::MANIFEST_FILE)).unwrap(),
                before
            );
            manifest.meta.library_root = None;
            journal::write_manifest(&input.journal_dir, &manifest).unwrap();
        }
    }

    #[test]
    fn a_final_pass_refuses_a_journal_that_is_still_recording() {
        let fixture = Fixture::new();
        let mut writer = writer(&fixture);
        writer
            .append(CaptureTrack::System, 0, &speech(2.0, -18.0, 3))
            .unwrap();
        let input = final_input(writer.dir());
        let lease = claim(&fixture, &input, false);
        let error = run_final(&fixture, &lease, &input).unwrap_err();
        assert!(error.to_string().contains("still active"), "{error}");
        assert!(capture_chunks_present(&input.journal_dir).unwrap());
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
    }

    #[test]
    fn record_echo_duplicate_dropped_but_matching_user_speech_kept() {
        let mut fixture = Fixture::new();
        enroll_me(&mut fixture);
        let remote = speech(4.0, -35.0, 1);
        let near = speech(4.0, -8.0, 2);
        let (echo, _) = analyze_tracks(
            &fixture.env(),
            &remote,
            &remote,
            16000,
            Setup::SpeakersMic,
            Some(EchoHandling::None),
            &mut models(),
            &[],
            &[],
        )
        .unwrap();
        assert!(echo.segments.iter().all(|s| s.track == "system"));
        let (user, _) = analyze_tracks(
            &fixture.env(),
            &near,
            &remote,
            16000,
            Setup::SpeakersMic,
            Some(EchoHandling::None),
            &mut models(),
            &[],
            &[],
        )
        .unwrap();
        assert!(user.segments.iter().any(|s| s.track == "mic"));
        assert!(
            user.speakers
                .iter()
                .any(|s| s.track == "mic" && s.person_id.is_some())
        );
        fixture.config.identity.clear();
        let (unenrolled, _) = analyze_tracks(
            &fixture.env(),
            &remote,
            &remote,
            16000,
            Setup::SpeakersMic,
            Some(EchoHandling::None),
            &mut models(),
            &[],
            &[],
        )
        .unwrap();
        assert!(unenrolled.segments.iter().any(|s| s.track == "mic"));
    }
    /// PL28: a non-room mic segment whose bounds fall between samples is
    /// embedded once. Scoring embeds the very clip the centroid needs, so the
    /// centroid reuses it and equals `centroid_of` over the kept speech.
    #[test]
    fn record_mic_segment_between_samples_is_embedded_once() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        struct FractionalVad;
        impl Vad for FractionalVad {
            fn segments(&mut self, samples: &[f32]) -> Result<Vec<SpeechSegment>> {
                Ok(if samples.iter().any(|s| s.abs() > 1e-6) {
                    vec![SpeechSegment {
                        start_s: 1.00004,
                        end_s: 4.00004,
                    }]
                } else {
                    Vec::new()
                })
            }
        }
        struct NoTurns;
        impl broscribe_models::Diarizer for NoTurns {
            fn diarize(&self, _: &[f32]) -> Result<Vec<broscribe_models::DiarSegment>> {
                Ok(Vec::new())
            }
        }
        struct Counting(Arc<AtomicUsize>);
        impl SpeakerEmbedder for Counting {
            fn model_id(&self) -> &str {
                "synthetic-level"
            }
            fn dim(&self) -> usize {
                2
            }
            fn embed(&self, samples: &[f32]) -> Result<Option<Vec<f32>>> {
                self.0.fetch_add(1, SeqCst);
                LevelEmbedder.embed(samples)
            }
        }
        let mut fixture = Fixture::new();
        enroll_me(&mut fixture);
        let mic = speech(5.0, -8.0, 2);
        let calls = Arc::new(AtomicUsize::new(0));
        let mut models = models();
        models.vad = Box::new(FractionalVad);
        models.asr = Box::new(UntimedAsr);
        models.diarizer = Box::new(NoTurns);
        models.embedder = Box::new(Counting(calls.clone()));
        let (analysis, _) = analyze_tracks(
            &fixture.env(),
            &mic,
            &vec![0.0; mic.len()],
            16000,
            Setup::SpeakersMic,
            Some(EchoHandling::None),
            &mut models,
            &[],
            &[],
        )
        .unwrap();
        let kept: Vec<_> = analysis
            .segments
            .iter()
            .filter(|s| s.track == "mic")
            .map(|s| (s.start, s.end, s.text.as_str()))
            .collect();
        assert_eq!(kept, [(1.00004, 4.00004, "synthetic speech")]);
        assert_eq!(calls.load(SeqCst), 1, "one embedding of the kept segment");
        let me = analysis.speakers.iter().find(|s| s.track == "mic").unwrap();
        assert!(me.person_id.is_some(), "{me:?}");
        let expected = analyze::centroid_of(&mic, &[(1.00004, 4.00004)], &LevelEmbedder)
            .unwrap()
            .unwrap();
        assert_eq!(me.centroid.as_ref(), Some(&expected));
    }

    #[test]
    fn record_mic_embeddings_skip_unused_scoring_and_respect_limits() {
        use std::sync::{Arc, Mutex};
        struct FixedSpans(Vec<(f64, f64)>);
        impl Vad for FixedSpans {
            fn segments(&mut self, samples: &[f32]) -> Result<Vec<SpeechSegment>> {
                Ok(if samples.iter().all(|s| s.abs() <= 1e-6) {
                    Vec::new()
                } else {
                    self.0
                        .iter()
                        .map(|&(start_s, end_s)| SpeechSegment { start_s, end_s })
                        .collect()
                })
            }
        }
        impl broscribe_models::Diarizer for FixedSpans {
            fn diarize(&self, samples: &[f32]) -> Result<Vec<broscribe_models::DiarSegment>> {
                Ok(if samples.iter().all(|s| s.abs() <= 1e-6) {
                    Vec::new()
                } else {
                    self.0
                        .iter()
                        .map(|&(start_s, end_s)| broscribe_models::DiarSegment {
                            start_s,
                            end_s,
                            speaker: 0,
                        })
                        .collect()
                })
            }
        }
        struct BoundedEmbedder(Option<usize>, Arc<Mutex<Vec<usize>>>);
        impl SpeakerEmbedder for BoundedEmbedder {
            fn model_id(&self) -> &str {
                "synthetic-level"
            }
            fn dim(&self) -> usize {
                2
            }
            fn max_input_samples(&self) -> Option<usize> {
                self.0
            }
            fn embed(&self, samples: &[f32]) -> Result<Option<Vec<f32>>> {
                self.1.lock().unwrap().push(samples.len());
                LevelEmbedder.embed(samples)
            }
        }
        let run_case = |fixture: &Fixture,
                        mic: &[f32],
                        spans: &[(f64, f64)],
                        setup: Setup,
                        limit: Option<usize>| {
            let lengths = Arc::new(Mutex::new(Vec::new()));
            let mut set = models();
            set.vad = Box::new(FixedSpans(spans.to_vec()));
            set.asr = Box::new(UntimedAsr);
            set.diarizer = Box::new(FixedSpans(if setup.is_room() {
                spans.to_vec()
            } else {
                Vec::new()
            }));
            set.embedder = Box::new(BoundedEmbedder(limit, lengths.clone()));
            let silence = vec![0.0; mic.len()];
            let (analysis, _) = analyze_tracks(
                &fixture.env(),
                mic,
                &silence,
                16000,
                setup,
                Some(EchoHandling::None),
                &mut set,
                &[],
                &[],
            )
            .unwrap();
            let calls = lengths.lock().unwrap().clone();
            (analysis, calls)
        };

        let spans: Vec<_> = (0..25)
            .map(|i| (i as f64 * 3.0, i as f64 * 3.0 + 2.0))
            .collect();
        // Constant RMS=0.4 (~-8 dBFS) exercises FixedSpans + RMS-only LevelEmbedder
        // without synthesising 1.2M formant-filtered speech samples.
        let mic = vec![0.4f32; 75 * 16_000];
        let mut enrolled = Fixture::new();
        enroll_me(&mut enrolled);

        // 1. Room setup skips throwaway mic scoring embeddings.
        let (room, calls) = run_case(&enrolled, &mic, &spans, Setup::InPerson, None);
        assert_eq!(calls.len(), analyze::MAX_CLEAN_TURNS);
        assert_eq!(room.speakers.len(), 1);

        // 2. Unenrolled non-room skips scoring and caps centroid turns.
        let unenrolled = Fixture::new();
        let (un, calls) = run_case(&unenrolled, &mic, &spans, Setup::SpeakersMic, None);
        assert_eq!(calls.len(), analyze::MAX_CLEAN_TURNS);
        assert_eq!(
            un.speakers[0].centroid.as_ref().unwrap().ranges.len(),
            analyze::MAX_CLEAN_TURNS
        );

        // 3. Enrolled non-room respects max_input_samples() and reuses split embeddings.
        let short_mic = vec![0.4f32; 5 * 16_000];
        let (bounded, calls) = run_case(
            &enrolled,
            &short_mic,
            &[(0.0, 4.0)],
            Setup::SpeakersMic,
            Some(32_000),
        );
        assert_eq!(calls, [32_000, 32_000]);
        assert!(bounded.speakers[0].person_id.is_some());
        assert_eq!(
            bounded.speakers[0].centroid.as_ref().unwrap().ranges.len(),
            2
        );

        // 4. Enrolled non-room caps centroid turns to MAX_CLEAN_TURNS.
        let (many, calls) = run_case(&enrolled, &mic, &spans, Setup::SpeakersMic, None);
        assert_eq!(calls.len(), 25);
        assert_eq!(
            many.speakers[0].centroid.as_ref().unwrap().ranges.len(),
            analyze::MAX_CLEAN_TURNS
        );
    }

    fn finish_provisional(
        fixture: &Fixture,
        mut input: RecordInput,
        encoder: &FakeEncoder,
    ) -> MeetingId {
        input.cutoff = None;
        let lease = claim(fixture, &input, false);
        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        id
    }

    #[test]
    fn record_provisional_preserves_journal_then_final_includes_post_cutoff_audio_once() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        let audio = speech(2.0, -18.0, 3);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &audio).unwrap();
        }
        let dir = writer.dir().to_owned();
        let input = provisional_input(&dir, writer.cutoff());
        let encoder = FakeEncoder::default();
        let lease = claim(&fixture, &input, true);
        let provisional = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            true,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        let meeting = fixture.lib.load_meeting(&provisional).unwrap();
        assert_eq!(meeting.processing.status, ProcessingStatus::Provisional);
        assert_eq!(meeting.duration_s, 2.0);
        assert!(dir.exists());
        assert!(encoder.calls.lock().unwrap().is_empty());
        assert!(meeting.recording.is_none());
        let mut retention = fixture.config.clone();
        retention.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        assert!(matches!(
            broscribe_core::retention::eligible(&meeting, &retention, schema::now(), false),
            broscribe_core::retention::Verdict::Keep(_)
        ));
        writer.pause(2_000_000_000).unwrap();
        writer.resume(3_000_000_000).unwrap();
        for track in CaptureTrack::ALL {
            writer.append(track, 3_000_000_000, &audio).unwrap();
        }
        writer
            .bookmark(3_500_000_000, Some("synthetic marker".into()))
            .unwrap();
        writer.note(3_500_000_000, "Synthetic note").unwrap();
        let mut manifest = writer.finish(5_000_000_000, "user").unwrap();
        manifest.track_pauses.push(journal::TrackPauseSpan {
            track: CaptureTrack::System,
            from_ns: 1_800_000_000,
            to_ns: Some(3_100_000_000),
        });
        journal::write_manifest(&dir, &manifest).unwrap();
        let final_id = finish_provisional(&fixture, input, &encoder);
        assert_eq!(final_id, provisional);
        assert!(!dir.exists());
        let meeting = fixture.lib.load_meeting(&final_id).unwrap();
        assert_eq!(meeting.processing.status, ProcessingStatus::Done);
        assert_eq!(meeting.duration_s, 4.0);
        assert_eq!(meeting.bookmarks[0].at_s, 2.5);
        assert_eq!(meeting.notes[0].at_s, 2.5);
        assert_eq!(
            meeting.track_pauses,
            [schema::TrackPause {
                track: TrackRole::System,
                from_s: 1.8,
                to_s: Some(2.1),
            }]
        );
        assert!(meeting.processing.echo_report.is_some());
        let md = std::fs::read_to_string(
            fixture
                .lib
                .meeting_dir(&final_id)
                .unwrap()
                .join("meeting.md"),
        )
        .unwrap();
        assert!(md.contains("## Notes"));
        assert!(md.contains("Synthetic note"));
        assert_eq!(fixture.lib.list_meeting_dirs().unwrap().len(), 1);
    }
    #[test]
    fn record_finalization_preserves_unmarked_staged_audio() {
        for unreadable in [true, false] {
            let mut fixture = Fixture::new();
            fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let mut writer = writer(&fixture);
            let audio = speech(2.0, -18.0, 4);
            for track in CaptureTrack::ALL {
                writer.append(track, 0, &audio).unwrap();
            }
            let input = final_input(writer.dir());
            writer.finish(2_000_000_000, "user").unwrap();
            let lease = claim(&fixture, &input, false);
            let main = lease.job_dir().join("audio.old.wav");
            let track = lease.job_dir().join("audio.track.wav");
            let spare = lease.job_dir().join("audio.spare.wav");
            let nested = lease.job_dir().join(".tmpKILLED/audio.m4a");
            std::fs::create_dir(nested.parent().unwrap()).unwrap();
            for path in [&main, &track, &spare, &nested] {
                std::fs::write(path, b"synthetic stage").unwrap();
            }
            let mut other = Meeting::new(
                fixture.lib.new_meeting_id().unwrap(),
                Source::Import,
                schema::now() - chrono::Duration::days(1),
            );
            let mut recording =
                crate::import::recording(&main, "test", 15, Handling::Reference, "wav");
            recording.sources.push(schema::RecordingSource {
                path: track.clone(),
                track_index: 0,
                offset_s: 0.0,
                sha256: "test".into(),
            });
            other.recording = Some(recording);
            fixture
                .lib
                .write(|tx| {
                    tx.create_meeting_dir(&other)?;
                    tx.save_meeting(&other)
                })
                .unwrap();
            if unreadable {
                let dir = fixture.lib.meeting_dir(&other.id).unwrap();
                std::fs::write(dir.join("meeting.json"), b"{").unwrap();
            }
            run_final(&fixture, &lease, &input).unwrap();
            for path in [&main, &track] {
                assert_eq!(
                    std::fs::read(path).unwrap(),
                    b"synthetic stage",
                    "{unreadable}"
                );
            }
            assert!(spare.is_file());
            assert!(nested.is_file());
            let activity =
                broscribe_core::activity::snapshot(&fixture.lib, &fixture.probe, schema::now())
                    .unwrap();
            assert!(
                activity.cleanup_details["recording-recovery"]
                    .text
                    .contains(".tmpKILLED")
            );
        }
    }

    #[test]
    fn record_failed_encoder_verification_never_deletes_journal() {
        let mut fixture = Fixture::new();
        let mut writer = writer(&fixture);
        let audio = speech(2.0, -18.0, 4);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &audio).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        assert!(run_final(&fixture, &lease, &input).is_err());
        // The audio that failed verification is this attempt's: it is gone.
        assert_no_staged_audio(&lease);
        lease.release(&fixture.lib).unwrap();
        assert!(capture_chunks_present(&dir).unwrap());
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
        // The kept capture is enough for a retry to save the whole recording.
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let lease = claim(&fixture, &input, false);
        run_final(&fixture, &lease, &input).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn record_retry_after_failure_between_audio_move_and_save_reuses_the_meeting_id() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        let audio = speech(2.0, -18.0, 4);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &audio).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let encoder = FakeEncoder::default();
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordAfterRename));
        let err = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        assert!(err.to_string().contains("failpoint"), "{err}");
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
        assert!(dir.exists());
        crate::testutil::assert_job_artifacts_listed(&lease.job_dir());
        let chosen = std::fs::read_to_string(lease.job_dir().join(MEETING_ID_FILE)).unwrap();
        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        assert_eq!(id.as_str(), chosen.trim());
        // One meeting folder, holding the audio: none left orphaned.
        let mut folders = Vec::new();
        for year in std::fs::read_dir(fixture.lib.root()).unwrap() {
            let year = year.unwrap().path();
            let is_year = year
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.len() == 4 && n.bytes().all(|b| b.is_ascii_digit()));
            if !is_year {
                continue;
            }
            for month in std::fs::read_dir(&year).unwrap() {
                for folder in std::fs::read_dir(month.unwrap().path()).unwrap() {
                    folders.push(folder.unwrap().path());
                }
            }
        }
        assert_eq!(folders, vec![fixture.lib.meeting_dir(&id).unwrap()]);
        assert!(
            folders[0]
                .join(format!("audio.{}", encoder.extension()))
                .is_file()
        );
        assert!(!dir.exists());
    }
    #[test]
    fn record_analysis_reads_a_16_khz_timeline_and_echo_handling_works_on_it() {
        let fixture = Fixture::new();
        let mut spec = broscribe_dsp::synth::EchoSceneSpec::laptop(8.0);
        spec.rate = 48_000;
        let scene = broscribe_dsp::synth::echo_scene(&spec);
        let mut writer = JournalWriter::create(
            &fixture._tmp.path().join("journal"),
            "synthetic-session",
            SessionMeta::default(),
            2.0,
            std::process::id(),
        )
        .unwrap();
        for track in CaptureTrack::ALL {
            writer.begin_segment(track, 0, None, 48_000, 0).unwrap();
        }
        writer.append(CaptureTrack::Mic, 0, &scene.mic).unwrap();
        writer
            .append(CaptureTrack::System, 0, &scene.system)
            .unwrap();
        let dir = writer.dir().to_owned();
        let manifest = writer.finish(8_000_000_000, "user").unwrap();
        let device = Timeline::plan(&dir, &manifest, &TimelineOptions::default()).unwrap();
        assert_eq!(device.sample_rate, 48_000);
        let timeline = plan_analysis_timeline(&dir, &manifest, None).unwrap();
        assert_eq!(timeline.sample_rate, TARGET_RATE);
        let mic = timeline.read_track(CaptureTrack::Mic).unwrap();
        let system = timeline.read_track(CaptureTrack::System).unwrap();
        assert_eq!(mic.len(), system.len());
        assert!((mic.len() as f64 - 8.0 * f64::from(TARGET_RATE)).abs() <= 16.0);
        let echo = broscribe_dsp::process_echo(
            &mic,
            &system,
            timeline.sample_rate,
            EchoHandling::FullAec,
            &EchoConfig::default(),
        )
        .unwrap();
        let err_ms = (echo.report.alignment.lag_s_at(4.0) - spec.echo_delay_s).abs() * 1000.0;
        assert!(err_ms <= 1.0, "echo delay off by {err_ms:.3} ms");
        assert_ne!(echo.report.applied, EchoHandling::None, "{:?}", echo.report);
    }
    #[test]
    fn record_roster_updated_after_the_cutoff_still_yields_the_union() {
        let fixture = Fixture::new();
        let dir = tempfile::tempdir().unwrap();
        let member = |name: &str| broscribe_readers::RosterMember {
            name: name.into(),
            email: None,
            is_self: false,
        };
        // The union's last snapshot came after the provisional cutoff.
        let roster = broscribe_readers::RosterEvent {
            observed_s: 30.0,
            members: vec![member("Alex Example"), member("Casey Example")],
        };
        broscribe_core::fsutil::write_json_atomic(&dir.path().join("roster.json"), &roster)
            .unwrap();
        let mut meeting = Meeting::new(
            fixture.lib.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        meeting.duration_s = 10.0;
        let (members, _) = reader_evidence(dir.path(), &meeting, Setup::Headphones).unwrap();
        assert_eq!(members, roster.members);
    }
    #[test]
    fn record_unreadable_calendar_journal_is_skipped() {
        let now = chrono::Utc::now();
        assert!(
            cached_calendar(Some(b"{incomplete"), now, now, None, &NoQuery)
                .unwrap()
                .is_none()
        );
    }
    fn caption_event() -> broscribe_readers::ReaderEvent {
        broscribe_readers::ReaderEvent::Caption(broscribe_readers::CaptionEvent {
            caption_id: "synthetic-caption".into(),
            revision: 1,
            speaker_name: "Alex Example".into(),
            is_self: false,
            text: "alpha beta gamma delta epsilon".into(),
            observed_s: 1.9,
            start_s: 0.0,
            end_s: 2.0,
        })
    }

    #[test]
    fn record_caption_journal_names_only_system_and_enrolls_weak_caption_voiceprint() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        let audio = speech(2.0, -18.0, 5);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &audio).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let roster = broscribe_readers::RosterEvent {
            observed_s: 1.0,
            members: vec![broscribe_readers::RosterMember {
                name: "Alex Example".into(),
                email: Some("alex@example.invalid".into()),
                is_self: false,
            }],
        };
        broscribe_core::fsutil::write_json_atomic(&dir.join("roster.json"), &roster).unwrap();
        prove(&dir.join("roster.json"));
        let event = caption_event();
        std::fs::write(
            dir.join("captions.jsonl"),
            format!("{}\n", serde_json::to_string(&event).unwrap()),
        )
        .unwrap();
        prove(&dir.join("captions.jsonl"));
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let id = run_final(&fixture, &lease, &input).unwrap();
        lease.release(&fixture.lib).unwrap();
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert!(
            meeting
                .speakers
                .iter()
                .filter(|s| s.track == "mic")
                .all(|s| s.person_id.is_none())
        );
        let person = fixture
            .lib
            .list_people()
            .unwrap()
            .into_iter()
            .find(|p| p.name == "Alex Example")
            .unwrap();
        assert!(person.needs_review);
        assert!(
            meeting
                .speakers
                .iter()
                .any(|s| s.track == "system" && s.person_id.as_ref() == Some(&person.id))
        );
        let prints = fixture.lib.load_voiceprints(&person.id).unwrap();
        assert!(
            prints
                .embeddings
                .iter()
                .any(|v| v.source.kind == VoiceprintKind::Captions && v.strength == Strength::Weak)
        );
        assert!(
            meeting
                .participants
                .iter()
                .any(|p| p.evidence.iter().any(|e| e == "roster"))
        );
    }

    /// [`record_passes`] of a session whose journal captions (no roster) name
    /// the system voice "Alex Example".
    fn record_caption_passes(
        fixture: &mut Fixture,
        between: impl FnOnce(&Fixture, &MeetingId),
    ) -> MeetingId {
        let captions = |dir: &std::path::Path, _| {
            let event = caption_event();
            std::fs::write(
                dir.join("captions.jsonl"),
                format!("{}\n", serde_json::to_string(&event).unwrap()),
            )
            .unwrap();
            prove(&dir.join("captions.jsonl"));
        };
        record_passes(fixture, captions, between)
    }

    /// A provisional pass, then `between`, then the final pass of a session
    /// with the files `prepare` writes, given its folder and start; returns
    /// the meeting both passes published.
    fn record_passes(
        fixture: &mut Fixture,
        prepare: impl FnOnce(&std::path::Path, chrono::DateTime<chrono::Utc>),
        between: impl FnOnce(&Fixture, &MeetingId),
    ) -> MeetingId {
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(fixture);
        let audio = speech(2.0, -18.0, 6);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &audio).unwrap();
        }
        let dir = writer.dir().to_owned();
        prepare(&dir, writer.manifest().started_at);
        let input = provisional_input(&dir, writer.cutoff());
        let encoder = FakeEncoder::default();
        let lease = claim(fixture, &input, true);
        let provisional = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            true,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        between(fixture, &provisional);
        writer.finish(2_000_000_000, "user").unwrap();
        let id = finish_provisional(fixture, input, &encoder);
        assert_eq!(id, provisional);
        id
    }

    fn caption_person(fixture: &Fixture) -> Person {
        let people = fixture.lib.list_people().unwrap();
        assert_eq!(people.len(), 1, "{people:?}");
        people.into_iter().next().unwrap()
    }

    #[test]
    fn record_final_pass_keeps_a_dispute_when_the_voice_profile_is_unreadable() {
        check_held_voice_in_recording(true);
        check_held_voice_in_recording(false);
    }

    fn check_held_voice_in_recording(captions: bool) {
        let mut fixture = Fixture::new();
        let voice = Person::new(fixture.lib.new_person_id(), "Other Example");
        let hold = |fx: &Fixture, id: &MeetingId| {
            ops::with_index(&fx.lib, |tx, idx| {
                tx.save_person(&voice)?;
                idx.upsert_person(tx, &voice)?;
                let mut m = tx.load_meeting(id)?;
                let system = m.speakers.iter_mut().find(|s| s.track == "system").unwrap();
                ops::apply_resolution(
                    system,
                    &broscribe_core::identity::Resolution {
                        assignment: Assignment::Suggested,
                        person_id: Some(voice.id.clone()),
                        score: Some(0.99),
                        runner_up_score: None,
                    },
                );
                system.caption_review = Some(broscribe_core::schema::CaptionReview::Disputed);
                assert!(system.has_caption_dispute());
                tx.save_meeting(&m)?;
                idx.upsert_meeting(tx, &m)
            })
            .unwrap();
            std::fs::write(fx.lib.person_dir(&voice.id).join("person.md"), b"broken").unwrap();
        };
        let id = if captions {
            record_caption_passes(&mut fixture, hold)
        } else {
            record_passes(&mut fixture, |_, _| {}, hold)
        };
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        let system = meeting
            .speakers
            .iter()
            .find(|s| s.track == "system")
            .unwrap();
        assert!(system.has_caption_dispute());
        assert_eq!(system.caption_voice(), Some(&voice.id));
    }

    #[test]
    fn record_final_pass_keeps_a_caption_person_renamed_after_the_provisional_pass() {
        let mut fixture = Fixture::new();
        let id = record_caption_passes(&mut fixture, |fixture, _| {
            let mut person = caption_person(fixture);
            assert_eq!(person.name, "Alex Example");
            person.name = "Alexandra Renamed".into();
            ops::with_index(&fixture.lib, |tx, index| {
                tx.save_person(&person)?;
                index.upsert_person(tx, &person)
            })
            .unwrap();
        });
        let person = caption_person(&fixture);
        assert_eq!(person.name, "Alexandra Renamed");
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert!(
            meeting
                .speakers
                .iter()
                .any(|s| s.track == "system" && s.person_id.as_ref() == Some(&person.id))
        );
    }

    #[test]
    fn record_final_pass_never_recreates_a_person_forgotten_after_the_provisional_pass() {
        let mut fixture = Fixture::new();
        let id = record_caption_passes(&mut fixture, |fixture, _| {
            let person = caption_person(fixture);
            ops::with_index(&fixture.lib, |tx, index| {
                ops::forget_person(tx, index, person.id.as_str())
            })
            .unwrap();
        });
        let people = fixture.lib.list_people().unwrap();
        assert!(people.is_empty(), "{people:?}");
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert!(meeting.speakers.iter().all(|s| s.person_id.is_none()));
    }

    #[test]
    fn record_final_pass_moves_samples_of_speakers_it_renumbers() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        let audio = speech(2.0, -18.0, 7);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &audio).unwrap();
        }
        let input = provisional_input(writer.dir(), writer.cutoff());
        let encoder = FakeEncoder::default();
        let lease = claim(&fixture, &input, true);
        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            true,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();

        // The provisional pass numbered its speakers 10 higher than the
        // final pass will. The user confirmed its system voice as Ana, and
        // her confirmation sample names that speaker.
        let shift = |s: SpeakerId| SpeakerId::new(s.number() + 10).unwrap();
        // An older copy that sorts first never stands in for the meeting.
        let dir = fixture.lib.meeting_dir(&id).unwrap();
        let name = dir.file_name().unwrap().to_str().unwrap();
        let copy = dir.with_file_name(format!("{}-0-backup", &name[..15]));
        assert!(copy < dir);
        std::fs::create_dir(&copy).unwrap();
        std::fs::copy(dir.join("meeting.json"), copy.join("meeting.json")).unwrap();
        let mut earlier = fixture.lib.load_meeting(&id).unwrap();
        for speaker in &mut earlier.speakers {
            speaker.id = shift(speaker.id);
        }
        for segment in &mut earlier.segments {
            segment.speaker = segment.speaker.map(shift);
        }
        let turn = earlier
            .segments
            .iter()
            .find(|s| s.track == "system" && s.speaker.is_some())
            .unwrap()
            .clone();
        let named = turn.speaker.unwrap();
        let ana = Person::new(fixture.lib.new_person_id(), "Ana Invented");
        let speaker = earlier.speaker_mut(named).unwrap();
        speaker.assignment = Assignment::Confirmed;
        speaker.person_id = Some(ana.id.clone());
        let vector = speaker.centroid.as_ref().unwrap().vector().unwrap();
        let print = Voiceprint {
            id: "synthetic-confirmation".into(),
            model: earlier.models.speaker_embedding.clone().unwrap(),
            dim: vector.len(),
            vector_b64: schema::encode_vector(&vector),
            source: VoiceprintSource {
                meeting_id: Some(id.clone()),
                speaker_id: Some(named),
                speaker_namespace: earlier.speaker_namespace.clone(),
                ..VoiceprintSource::new(VoiceprintKind::Confirmation, turn.start, turn.end)
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: schema::now(),
        };
        fixture
            .lib
            .write(|tx| {
                tx.save_person(&ana)?;
                tx.save_meeting(&earlier)?;
                tx.upsert_voiceprints(&ana.id, vec![print])
            })
            .unwrap();

        writer.finish(2_000_000_000, "user").unwrap();
        let final_id = finish_provisional(&fixture, input, &encoder);
        assert_eq!(final_id, id);
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert_eq!(meeting.processing.status, ProcessingStatus::Done);
        assert!(!meeting.speaker_namespace.is_empty());
        let confirmed: Vec<_> = meeting
            .speakers
            .iter()
            .filter(|s| s.assignment == Assignment::Confirmed)
            .collect();
        assert_eq!(confirmed.len(), 1, "{:?}", meeting.speakers);
        assert_eq!(confirmed[0].person_id.as_ref(), Some(&ana.id));
        assert_eq!(confirmed[0].track, "system");
        assert_ne!(confirmed[0].id, named);
        // The sample follows its speaker into the final pass's numbering.
        let sample = fixture.lib.load_voiceprints(&ana.id).unwrap().embeddings;
        let sample = sample
            .iter()
            .find(|v| v.id == "synthetic-confirmation")
            .unwrap();
        assert_eq!(sample.source.speaker_id, Some(confirmed[0].id));
        assert_eq!(sample.source.speaker_namespace, meeting.speaker_namespace);
    }

    /// An 8 s system voice the diarizer splits in two halves (one voice, two
    /// clusters), with `captions` `(name, start, end, text)`: the meetings a
    /// provisional pass and then the final pass published.
    fn record_split_voice(
        fixture: &mut Fixture,
        captions: &[(&str, f64, f64, &str)],
    ) -> (Meeting, Meeting) {
        fixture.config.identity.insert(
            "synthetic-level".into(),
            Thresholds {
                merge: Some(0.5),
                auto_merge: Some(0.9),
                ..Default::default()
            },
        );
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let split = || {
            let mut set = models();
            set.asr = Box::new(FakeAsr::new(&[
                "w0", "w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9",
            ]));
            set.diarizer = Box::new(broscribe_models::fakes::ScheduleDiarizer {
                schedule: vec![
                    broscribe_models::DiarSegment {
                        start_s: 0.0,
                        end_s: 4.0,
                        speaker: 0,
                    },
                    broscribe_models::DiarSegment {
                        start_s: 4.0,
                        end_s: 8.0,
                        speaker: 1,
                    },
                ],
            });
            set
        };
        let mut writer = writer(fixture);
        let voice = speech(8.0, -18.0, 6);
        writer.append(CaptureTrack::System, 0, &voice).unwrap();
        writer
            .append(CaptureTrack::Mic, 0, &vec![0.0; voice.len()])
            .unwrap();
        let dir = writer.dir().to_owned();
        let lines: String = captions
            .iter()
            .enumerate()
            .map(|(i, (name, start, end, text))| {
                let event =
                    broscribe_readers::ReaderEvent::Caption(broscribe_readers::CaptionEvent {
                        caption_id: format!("synthetic-caption-{i}"),
                        revision: 1,
                        speaker_name: (*name).into(),
                        is_self: false,
                        text: (*text).into(),
                        observed_s: *end,
                        start_s: *start,
                        end_s: *end,
                    });
                format!("{}\n", serde_json::to_string(&event).unwrap())
            })
            .collect();
        std::fs::write(dir.join("captions.jsonl"), lines).unwrap();
        prove(&dir.join("captions.jsonl"));
        let cutoff = writer.cutoff();
        let input = RecordInput {
            session_id: "synthetic-session".into(),
            journal_dir: dir,
            cutoff: Some(broscribe_ipc::ChunkCutoff {
                chunks: BTreeMap::from([
                    (broscribe_ipc::Track::Mic, cutoff.mic.unwrap()),
                    (broscribe_ipc::Track::System, cutoff.system.unwrap()),
                ]),
                recording_s: 8.0,
            }),
            partial_rescue: None,
        };
        let encoder = FakeEncoder::default();
        let lease = claim(fixture, &input, true);
        let id = run(
            &fixture.env(),
            &mut split(),
            &lease,
            &input,
            true,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        let provisional = fixture.lib.load_meeting(&id).unwrap();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = RecordInput {
            cutoff: None,
            ..input
        };
        let lease = claim(fixture, &input, false);
        let id = run(
            &fixture.env(),
            &mut split(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        (provisional, fixture.lib.load_meeting(&id).unwrap())
    }

    fn system_speakers(m: &Meeting) -> Vec<SpeakerId> {
        m.speakers
            .iter()
            .filter(|s| s.track == "system")
            .map(|s| s.id)
            .collect()
    }

    #[test]
    fn record_final_pass_groups_an_over_split_voice_but_never_a_provisional_pass() {
        let mut fixture = Fixture::new();
        let (provisional, meeting) = record_split_voice(&mut fixture, &[]);
        assert_eq!(provisional.processing.status, ProcessingStatus::Provisional);
        assert_eq!(system_speakers(&provisional).len(), 2);
        assert!(provisional.speaker_groups.is_empty());
        assert_eq!(meeting.processing.status, ProcessingStatus::Done);
        let system = system_speakers(&meeting);
        assert_eq!(system.len(), 2, "clusters are never folded");
        assert_eq!(
            meeting.speaker_groups.len(),
            1,
            "{:?}",
            meeting.speaker_groups
        );
        let group = &meeting.speaker_groups[0];
        assert!(matches!(
            group.origin,
            schema::GroupOrigin::Auto { score } if score >= 0.9
        ));
        assert!(system.iter().all(|s| group.contains(*s)));
    }

    #[test]
    fn record_final_pass_never_groups_clusters_the_captions_prove_to_be_different_people() {
        let mut fixture = Fixture::new();
        let (_, meeting) = record_split_voice(
            &mut fixture,
            &[
                ("Ana Example", 0.0, 4.0, "w0 w1 w2 w3 w4"),
                ("Bob Example", 4.0, 8.0, "w5 w6 w7 w8 w9"),
            ],
        );
        let people = fixture.lib.list_people().unwrap();
        let named: BTreeSet<_> = meeting
            .speakers
            .iter()
            .filter(|s| s.track == "system")
            .filter_map(|s| s.person_id.clone())
            .collect();
        let names: BTreeSet<_> = people
            .iter()
            .filter(|p| named.contains(&p.id))
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, BTreeSet::from(["Ana Example", "Bob Example"]));
        assert!(
            meeting.speaker_groups.is_empty(),
            "{:?}",
            meeting.speaker_groups
        );
    }

    #[test]
    fn record_revoked_calendar_during_asr_or_encoding_publishes_nothing_and_retries_cleanly() {
        use std::sync::Arc;
        fn revoke(authority: &FakeCalendarAuthority, change: &str) {
            if change == "native" {
                *authority.generation.lock().unwrap() = None;
                return;
            }
            if change == "google" {
                // Signing in again or a denial moves the account generation.
                let mut live = authority.google_authority.lock().unwrap();
                live.as_mut().unwrap().generation += 1;
                return;
            }
            if change == "google-reselected" {
                // Reselecting calendars moves only the selection generation.
                let mut live = authority.google_authority.lock().unwrap();
                live.as_mut().unwrap().selection_generation += 1;
                return;
            }
            let mut accounts = authority.remote.lock().unwrap();
            if change == "removed" {
                accounts.remove(&remote_account('b'));
                return;
            }
            let live = accounts.get_mut(&remote_account('b')).unwrap();
            match change {
                "reconnected" => live.generation += 1,
                "reselected" => live.selection_generation += 1,
                "target-denied" => live.selected_calendars.clear(),
                "wrong-account" => live.account = remote_account('a'),
                _ => unreachable!(),
            }
        }
        struct RevokeAsr {
            inner: Box<dyn broscribe_models::Asr + Send>,
            authority: Arc<FakeCalendarAuthority>,
            change: &'static str,
        }
        impl broscribe_models::Asr for RevokeAsr {
            fn transcribe(&self, audio: &[f32]) -> Result<broscribe_models::AsrOutput> {
                revoke(&self.authority, self.change);
                self.inner.transcribe(audio)
            }
            fn accepts_hotwords(&self) -> bool {
                self.inner.accepts_hotwords()
            }
            fn set_hotwords(&mut self, words: &[String]) -> Result<()> {
                self.inner.set_hotwords(words)
            }
        }
        struct RevokeEncoder(Arc<FakeCalendarAuthority>, &'static str);
        impl AudioEncoder for RevokeEncoder {
            fn name(&self) -> &str {
                "fake"
            }
            fn extension(&self) -> &str {
                "json"
            }
            fn encode(
                &self,
                out: &std::path::Path,
                settings: &broscribe_platform::EncodeSettings,
                tracks: &mut [broscribe_platform::EncoderTrack<'_>],
            ) -> Result<Vec<broscribe_platform::EncodedTrack>> {
                let result = FakeEncoder::default().encode(out, settings, tracks)?;
                revoke(&self.0, self.1);
                Ok(result)
            }
        }
        let google = |change: &str| change.starts_with("google");
        let provider_wide = |change: &str| change == "native" || google(change);
        for (change, during_asr) in [
            "native",
            "google",
            "google-reselected",
            "removed",
            "reconnected",
            "reselected",
            "target-denied",
            "wrong-account",
        ]
        .into_iter()
        .flat_map(|change| [true, false].map(move |during_asr| (change, during_asr)))
        {
            let mut fixture = Fixture::new();
            fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let person = Person::new(fixture.lib.new_person_id(), "Confirmed Example");
            fixture.lib.write(|tx| tx.save_person(&person)).unwrap();
            // As saved, with the hue the library assigned.
            let person = fixture.lib.load_person(&person.id).unwrap();
            let mut writer = writer(&fixture);
            writer.set_meta(meta(Some("User title"), false)).unwrap();
            writer
                .set_participant(person.id.as_str(), &person.name, true)
                .unwrap();
            for track in CaptureTrack::ALL {
                writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
            }
            let dir = writer.dir().to_owned();
            let at = writer.manifest().started_at;
            writer.finish(2_000_000_000, "user").unwrap();
            broscribe_core::fsutil::write_json_atomic(
                &dir.join("calendar.json"),
                &broscribe_integrations::CalendarCache {
                    events: if change == "native" {
                        vec![calendar_event(
                            broscribe_integrations::IntegrationId::SystemCalendar,
                            "Revoked calendar title",
                            at,
                            Some(7),
                            vec![attendee("Revoked Example", Some("revoked@example.invalid"))],
                        )]
                    } else if google(change) {
                        vec![google_event(
                            "Revoked calendar title",
                            at,
                            Some(GOOGLE_AUTHORITY),
                            vec![attendee("Revoked Example", Some("revoked@example.invalid"))],
                        )]
                    } else {
                        // Identical meeting copies retain both authorities. B changes
                        // even though A is the first hint chosen by matching.
                        ['a', 'b']
                            .map(|handle| {
                                let mut event = remote_event(remote_account(handle), at);
                                event.title = Some("Revoked calendar title".into());
                                event.attendees = vec![attendee(
                                    "Revoked Example",
                                    Some("revoked@example.invalid"),
                                )];
                                event
                            })
                            .to_vec()
                    },
                },
            )
            .unwrap();
            prove(&dir.join("calendar.json"));
            let input = final_input(&dir);
            let lease = claim(&fixture, &input, false);
            let authority = Arc::new(FakeCalendarAuthority::default());
            *authority.generation.lock().unwrap() = Some(7);
            *authority.google_authority.lock().unwrap() = Some(GOOGLE_AUTHORITY);
            if !provider_wide(change) {
                for handle in ['a', 'b'] {
                    authority
                        .remote
                        .lock()
                        .unwrap()
                        .insert(remote_account(handle), remote_live(remote_account(handle)));
                }
            }
            let mut analysis_models = models();
            if during_asr {
                analysis_models.asr = Box::new(RevokeAsr {
                    inner: analysis_models.asr,
                    authority: authority.clone(),
                    change,
                });
            }
            let encoder: Box<dyn AudioEncoder> = if during_asr {
                Box::new(FakeEncoder::default())
            } else {
                Box::new(RevokeEncoder(authority.clone(), change))
            };
            let error = run(
                &fixture.env(),
                &mut analysis_models,
                &lease,
                &input,
                false,
                encoder.as_ref(),
                authority.as_ref(),
            )
            .unwrap_err();
            assert_eq!(error.code(), "calendar_authority_changed");
            assert!(dir.join("session.json").exists());
            // No attempt's encoded audio stays in the job folder.
            assert_no_staged_audio(&lease);
            assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
            assert_eq!(fixture.lib.list_people().unwrap(), vec![person.clone()]);
            assert!(
                fixture
                    .lib
                    .load_voiceprints(&person.id)
                    .unwrap()
                    .embeddings
                    .is_empty()
            );
            let id = run(
                &fixture.env(),
                &mut models(),
                &lease,
                &input,
                false,
                &FakeEncoder::default(),
                authority.as_ref(),
            )
            .unwrap();
            let meeting = fixture.lib.load_meeting(&id).unwrap();
            assert_eq!(meeting.title.as_deref(), Some("User title"));
            assert!(meeting.participants.iter().any(|p| {
                p.person_id.as_ref() == Some(&person.id) && p.evidence.iter().any(|e| e == "user")
            }));
            assert_eq!(
                meeting
                    .participants
                    .iter()
                    .any(|p| p.evidence.iter().any(|e| e == "calendar")),
                !provider_wide(change),
            );
            assert_eq!(
                meeting
                    .hotwords
                    .iter()
                    .any(|word| word == "Revoked Example"),
                !provider_wide(change),
            );
        }
    }

    /// The user removes a tag while "Process now" inference runs (here from
    /// inside the ASR call, on the real journal writer). The provisional
    /// commit reads the journal again, records the removal, and the final
    /// meeting keeps it removed; untouched tags stay.
    #[test]
    fn record_tag_removed_during_process_now_stays_removed_in_the_final_meeting() {
        use std::sync::{Arc, Mutex};
        struct RemoveTagAsr {
            inner: Box<dyn broscribe_models::Asr + Send>,
            writer: Arc<Mutex<Option<JournalWriter>>>,
        }
        impl broscribe_models::Asr for RemoveTagAsr {
            fn transcribe(&self, audio: &[f32]) -> Result<broscribe_models::AsrOutput> {
                if let Some(writer) = self.writer.lock().unwrap().as_mut() {
                    writer.remove_tag("alpha").unwrap();
                }
                self.inner.transcribe(audio)
            }
            fn accepts_hotwords(&self) -> bool {
                self.inner.accepts_hotwords()
            }
            fn set_hotwords(&mut self, words: &[String]) -> Result<()> {
                self.inner.set_hotwords(words)
            }
        }
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        writer.add_tag("alpha").unwrap();
        writer.add_tag("beta").unwrap();
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        let input = provisional_input(&dir, writer.cutoff());
        let shared = Arc::new(Mutex::new(Some(writer)));
        let mut provisional_models = models();
        provisional_models.asr = Box::new(RemoveTagAsr {
            inner: provisional_models.asr,
            writer: shared.clone(),
        });
        let lease = claim(&fixture, &input, true);
        let provisional = run(
            &fixture.env(),
            &mut provisional_models,
            &lease,
            &input,
            true,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        let published = fixture.lib.load_meeting(&provisional).unwrap();
        assert_eq!(published.effective_tags(), ["beta"]);
        assert!(published.tags_removed.iter().any(|t| t == "alpha"));
        let writer = shared.lock().unwrap().take().unwrap();
        assert_eq!(writer.manifest().meta.tags, ["beta"]);
        writer.finish(2_000_000_000, "user").unwrap();
        let input = RecordInput {
            cutoff: None,
            ..input
        };
        let lease = claim(&fixture, &input, false);
        let id = run_final(&fixture, &lease, &input).unwrap();
        assert_eq!(id, provisional);
        let saved = fixture.lib.load_meeting(&id).unwrap();
        assert_eq!(
            saved.effective_tags(),
            ["beta"],
            "the removed tag never comes back"
        );
    }

    /// Encodes like [`FakeEncoder`], then the user forgets Me (`person`: the
    /// whole person, else only the voice) while the final job still works.
    struct ForgetMeDuringEncode {
        inner: FakeEncoder,
        lib: broscribe_core::Library,
        me: broscribe_core::PersonId,
        person: bool,
    }

    impl AudioEncoder for ForgetMeDuringEncode {
        fn name(&self) -> &str {
            self.inner.name()
        }
        fn extension(&self) -> &str {
            self.inner.extension()
        }
        fn encode(
            &self,
            out: &std::path::Path,
            settings: &broscribe_platform::encoder::EncodeSettings,
            tracks: &mut [broscribe_platform::encoder::EncoderTrack<'_>],
        ) -> broscribe_platform::Result<Vec<broscribe_platform::encoder::EncodedTrack>> {
            let encoded = self.inner.encode(out, settings, tracks)?;
            ops::with_index(&self.lib, |tx, index| {
                if self.person {
                    ops::forget_person(tx, index, self.me.as_str())
                } else {
                    ops::forget_voice(tx, index, self.me.as_str())
                }
            })
            .unwrap();
            Ok(encoded)
        }
    }

    fn self_person(fixture: &Fixture) -> broscribe_core::PersonId {
        fixture
            .lib
            .list_people()
            .unwrap()
            .into_iter()
            .find(|p| p.is_self)
            .unwrap()
            .id
    }

    /// Records `path`'s bytes as its live writer's proof would.
    fn prove(path: &std::path::Path) {
        let bytes = std::fs::read(path).unwrap();
        cleanup::record_journal_metadata_mark_checked(
            path,
            None,
            &broscribe_core::ledger::full_bytes_mark(&bytes),
        )
        .unwrap();
    }

    /// A42-3 / B42-4: journal evidence whose proof is missing or no longer
    /// matches names nobody, creates no voice sample, is not copied into the
    /// meeting, and stays in the journal, reported.
    #[test]
    fn r67_final_save_leaves_unproven_journal_evidence_unused() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 5)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let roster = |name: &str| broscribe_readers::RosterEvent {
            observed_s: 1.0,
            members: vec![broscribe_readers::RosterMember {
                name: name.into(),
                email: Some("alex@example.invalid".into()),
                is_self: false,
            }],
        };
        let roster_path = dir.join("roster.json");
        cleanup::write_journal_metadata(&roster_path, &roster("Fixture Original")).unwrap();
        broscribe_core::fsutil::write_json_atomic(&roster_path, &roster("Alex Example")).unwrap();
        let event = caption_event();
        let captions = format!("{}\n", serde_json::to_string(&event).unwrap());
        std::fs::write(dir.join("captions.jsonl"), &captions).unwrap();
        std::fs::write(dir.join("calendar.json"), b"{\"events\":[]}").unwrap();
        let journal_roster = std::fs::read(&roster_path).unwrap();
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let id = run_final(&fixture, &lease, &input).unwrap();
        lease.release(&fixture.lib).unwrap();
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert!(
            meeting.participants.is_empty(),
            "{:?}",
            meeting.participants
        );
        assert!(meeting.speakers.iter().all(|s| s.person_id.is_none()));
        assert!(fixture.lib.list_people().unwrap().is_empty());
        let meeting_dir = fixture.lib.meeting_dir(&id).unwrap();
        for name in ["roster.json", "captions.jsonl"] {
            assert!(!meeting_dir.join(name).exists(), "{name}");
        }
        assert_eq!(std::fs::read(&roster_path).unwrap(), journal_roster);
        assert_eq!(
            std::fs::read(dir.join("captions.jsonl")).unwrap(),
            captions.as_bytes()
        );
        let activity =
            broscribe_core::activity::snapshot(&fixture.lib, &fixture.probe, schema::now())
                .unwrap();
        let details = &activity.cleanup_details["recording-recovery"].text;
        for name in ["roster.json", "captions.jsonl", "calendar.json"] {
            assert!(details.contains(name), "{name}: {details}");
        }
    }

    #[test]
    fn final_save_keeps_excluded_chunk_details_when_activity_is_unwritable() {
        let mut fx = Fixture::new();
        let profile = fx._tmp.path();
        fx.lib = fx.lib.clone().with_cleanup_profile(profile);
        let lock = profile.join("activity/receipts.lock");
        std::fs::create_dir_all(&lock).unwrap();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut w = writer(&fx);
        w.append(CaptureTrack::Mic, 0, &[0.25; 16_000]).unwrap();
        w.rotate().unwrap();
        w.append(CaptureTrack::Mic, 1_000_000_000, &[0.25; 16_000])
            .unwrap();
        w.rotate().unwrap();
        w.append(CaptureTrack::Mic, 2_000_000_000, &[0.125; 16_000])
            .unwrap();
        let input = final_input(w.dir());
        let manifest = w.finish(3_000_000_000, "user").unwrap();
        let [_, second, third] = manifest.mic.chunks.as_slice() else {
            panic!("expected three sealed mic chunks");
        };
        let replace = |seq, bytes: &[u8]| {
            let path = journal::chunk_path(&input.journal_dir, CaptureTrack::Mic, seq);
            let restored = fx._tmp.path().join("restored.f32");
            std::fs::write(&restored, bytes).unwrap();
            std::fs::rename(restored, &path).unwrap();
            path
        };
        let foreign = 0.75f32.to_le_bytes().repeat(16_000);
        let changed = replace(second.seq, &foreign);
        replace(third.seq, &0.125f32.to_le_bytes().repeat(16_000));

        let lease = claim(&fx, &input, false);
        let save = |lease: &LeaseHandle| run_final(&fx, lease, &input).unwrap();
        let id = save(&lease);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(meeting.processing.status, ProcessingStatus::Done);
        let audio = fx
            .lib
            .meeting_dir(&id)
            .unwrap()
            .join(meeting.recording.unwrap().path);
        let encoded: serde_json::Value = broscribe_core::fsutil::read_json(&audio).unwrap();
        let samples = encoded["tracks"][0]["samples"].as_array().unwrap();
        assert_eq!(samples.len(), 48_000);
        assert!(samples[..16_000].iter().all(|s| s.as_f64() == Some(0.25)));
        assert!(
            samples[16_000..32_000]
                .iter()
                .all(|s| s.as_f64() == Some(0.0))
        );
        assert!(samples[32_000..].iter().all(|s| s.as_f64() == Some(0.125)));
        assert_eq!(std::fs::read(&changed).unwrap(), foreign);
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job = lease.id().clone();
        assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
        lease.release(&fx.lib).unwrap();
        std::fs::remove_dir(&lock).unwrap();
        fx.lib
            .write(|tx| {
                queue.restart_finished(
                    tx,
                    RECORD_FINAL_KIND,
                    &input.session_id,
                    serde_json::to_value(&input).unwrap(),
                )
            })
            .unwrap();
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        assert_eq!(save(&retry), id);
        let activity =
            broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        let details = &activity.cleanup_details["recording-recovery"].text;
        assert!(
            details.contains(&changed.display().to_string()),
            "{details}"
        );
    }

    #[test]
    fn final_retry_keeps_capture_when_published_audio_is_missing() {
        interrupted_final_save(|audio, _| std::fs::remove_file(audio).unwrap(), false);
    }

    #[test]
    fn final_retry_keeps_capture_when_published_audio_is_replaced() {
        interrupted_final_save(
            |audio, _| {
                let mut bytes = std::fs::read(audio).unwrap();
                let middle = bytes.len() / 2;
                bytes[middle] ^= 1;
                let replacement = audio.with_extension("replacement");
                std::fs::write(&replacement, bytes).unwrap();
                std::fs::rename(replacement, audio).unwrap();
            },
            false,
        );
    }

    #[test]
    fn final_retry_restores_missing_markdown_and_repairs_index_before_retiring_capture() {
        interrupted_final_save(|_, md| std::fs::remove_file(md).unwrap(), true);
    }

    fn start_interrupted_final(
        fx: &mut Fixture,
    ) -> (
        RecordInput,
        broscribe_core::queue::JobId,
        MeetingId,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let mut w = writer(fx);
        w.append(CaptureTrack::Mic, 0, &[0.25; 16_000]).unwrap();
        let input = final_input(w.dir());
        let manifest = w.finish(1_000_000_000, "user").unwrap();
        let chunk = journal::chunk_path(
            &input.journal_dir,
            CaptureTrack::Mic,
            manifest.mic.chunks[0].seq,
        );
        let lease = claim(fx, &input, false);
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordBeforeIndex));
        let err = run_final(fx, &lease, &input).unwrap_err();
        assert!(err.to_string().contains("RecordBeforeIndex"), "{err}");
        let [id] = fx.lib.list_meeting_ids().unwrap().try_into().unwrap();
        let dir = fx.lib.meeting_dir(&id).unwrap();
        let audio = dir.join(fx.lib.load_meeting(&id).unwrap().recording.unwrap().path);
        let job = lease.id().clone();
        lease.fail(&fx.lib, err.to_string()).unwrap();
        lease.release(&fx.lib).unwrap();
        (input, job, id, audio, chunk)
    }

    #[test]
    fn r75_final_save_succeeds_when_unrelated_folder_blocks_library_rebuild() {
        for case in ["duplicate_folder_copy", "damaged_other_meeting"] {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let mut other = Meeting::new(
                fx.lib.new_meeting_id().unwrap(),
                Source::Import,
                schema::now() - chrono::Duration::days(30),
            );
            other.title = Some("Older meeting".into());
            let other_dir = fx
                .lib
                .write(|tx| {
                    let dir = tx.create_meeting_dir(&other)?;
                    tx.save_meeting(&other)?;
                    Index::open(tx.root())?.upsert_meeting(tx, &other)?;
                    Ok(dir)
                })
                .unwrap();
            if case == "duplicate_folder_copy" {
                let mut name = other_dir.file_name().unwrap().to_owned();
                name.push(" copy");
                let copy = other_dir.with_file_name(name);
                std::fs::create_dir(&copy).unwrap();
                for entry in std::fs::read_dir(&other_dir).unwrap() {
                    let entry = entry.unwrap();
                    if entry.file_type().unwrap().is_file() {
                        std::fs::copy(entry.path(), copy.join(entry.file_name())).unwrap();
                    }
                }
            } else {
                std::fs::write(other_dir.join("meeting.json"), b"{").unwrap();
            }
            fx.lib.write(|tx| Index::rebuild(tx)).unwrap();
            assert!(
                !Index::health(fx.lib.root()).unwrap().is_current(),
                "{case}"
            );

            let mut w = writer(&fx);
            w.append(CaptureTrack::Mic, 0, &[0.25; 16_000]).unwrap();
            let input = final_input(w.dir());
            w.finish(1_000_000_000, "user").unwrap();
            let lease = claim(&fx, &input, false);
            let id = run_final(&fx, &lease, &input)
                .unwrap_or_else(|e| panic!("{case}: expected final save to succeed, got {e}"));
            assert!(!input.journal_dir.exists(), "{case}");
            let rows = Index::open_readonly(fx.lib.root())
                .unwrap()
                .search_meetings(&Default::default())
                .unwrap();
            assert!(rows.iter().any(|row| row.meeting_id == id), "{case}");
        }
    }

    #[test]
    fn r75_final_retry_upserts_meeting_into_restored_older_index() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        fx.lib.write(|tx| Index::rebuild(tx).map(|_| ())).unwrap();
        let snap = fx.lib.root().join("before-recording");
        let idx = Index::path(fx.lib.root());
        let idx_dir = idx.parent().unwrap();
        std::fs::create_dir(&snap).unwrap();
        for entry in std::fs::read_dir(idx_dir).unwrap().flatten() {
            if entry.path().is_file() {
                std::fs::copy(entry.path(), snap.join(entry.file_name())).unwrap();
            }
        }
        let (input, job, id, _, _) = start_interrupted_final(&mut fx);

        std::fs::rename(idx_dir, fx.lib.root().join("interrupted-index")).unwrap();
        std::fs::rename(&snap, idx_dir).unwrap();
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
        let search = || {
            Index::open_readonly(fx.lib.root())
                .unwrap()
                .search_meetings(&Default::default())
                .unwrap()
        };
        assert!(search().is_empty());

        let queue = Queue::open(fx.lib.root()).unwrap();
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let saved = run_final(&fx, &retry, &input).unwrap();
        assert_eq!(saved, id);
        assert!(!input.journal_dir.exists());
        assert_eq!(search().len(), 1);
    }

    #[test]
    fn r75_final_retry_recovers_pending_markdown_and_preserves_unrelated_markdown() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut w = writer(&fx);
        let audio = speech(2.0, -18.0, 3);
        for track in CaptureTrack::ALL {
            w.append(track, 0, &audio).unwrap();
        }
        let dir = w.dir().to_owned();
        let provisional_in = provisional_input(&dir, w.cutoff());
        let encoder = FakeEncoder::default();
        let lease = claim(&fx, &provisional_in, true);
        let id = run(
            &fx.env(),
            &mut models(),
            &lease,
            &provisional_in,
            true,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fx.lib).unwrap();

        w.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fx, &input, false);
        let save = |lease: &LeaseHandle| {
            run(
                &fx.env(),
                &mut models(),
                lease,
                &input,
                false,
                &encoder,
                &NoQuery,
            )
        };
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordBeforeIndex));
        let err = save(&lease).unwrap_err();
        let job = lease.id().clone();
        lease.fail(&fx.lib, err.to_string()).unwrap();
        lease.release(&fx.lib).unwrap();

        let meeting = fx.lib.load_meeting(&id).unwrap();
        let md = fx
            .lib
            .meeting_dir(&id)
            .unwrap()
            .join(broscribe_core::paths::MEETING_MD);
        let unrelated = "# User notes\nnot BroScribe frontmatter\n";
        std::fs::write(&md, unrelated).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        assert_eq!(
            save(&retry).unwrap_err().code(),
            "recording_save_unverified"
        );
        assert_eq!(std::fs::read_to_string(&md).unwrap(), unrelated);
        assert!(dir.is_dir());

        let pending_md = format!(
            "---\nid: {id}\nsource: recording\nstarted: \"{}\"\nduration_min: 0\nprovenance:\n  version: 1\n  pending: true\n---\n\n# Pending\n",
            meeting.started_at.to_rfc3339()
        );
        std::fs::write(&md, &pending_md).unwrap();
        assert_eq!(save(&retry).unwrap(), id);
        assert!(!dir.exists());
        assert_eq!(
            broscribe_core::render::read_meeting_md_identity(&md).unwrap(),
            Some(broscribe_core::render::MeetingMdIdentity::of(&meeting))
        );
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
    }

    #[test]
    fn r75_storage_keeps_capture_while_final_job_is_unsettled() {
        for resolve_by_delete in [false, true] {
            let mut fx = Fixture::new();
            let data = fx._tmp.path().to_owned();
            fx.lib = fx.lib.clone().with_cleanup_profile(&data);
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (input, job, id, audio, chunk) = start_interrupted_final(&mut fx);
            let samples = 0.25f32.to_le_bytes().repeat(16_000);
            let encoded = std::fs::read(&audio).unwrap();
            std::fs::remove_file(&audio).unwrap();

            let queue = Queue::open(fx.lib.root()).unwrap();
            let save = |lease: &LeaseHandle| run_final(&fx, lease, &input);
            for _ in 0..2 {
                let attempt = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
                let err = save(&attempt).unwrap_err();
                assert_eq!(err.code(), "recording_save_unverified");
                attempt.fail(&fx.lib, err.to_string()).unwrap();
                attempt.release(&fx.lib).unwrap();
            }
            assert_eq!(queue.get(&job).unwrap().attempts, 3);
            assert!(queue.claim(&fx.lib, &job, &fx.probe).unwrap().is_none());

            let mut policy = fx.config.clone();
            policy.retention = broscribe_core::config::Retention::DeleteImmediately {
                wait_until_named: false,
            };
            policy.save(&data).unwrap();
            for dry_run in [true, false] {
                let opts = crate::retention::RetentionOptions {
                    dry_run,
                    ..Default::default()
                };
                let report =
                    crate::retention::apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
                assert_eq!(report.kept_for_live_jobs, 1, "{report:?}");
                assert!(report.deleted.is_empty(), "{report:?}");
            }
            assert_eq!(std::fs::read(&chunk).unwrap(), samples);
            assert_eq!(
                fx.lib.load_meeting(&id).unwrap().recording.unwrap().state,
                schema::RecordingState::Available
            );

            if resolve_by_delete {
                let opts = crate::retention::RetentionOptions {
                    delete_now: true,
                    meetings: Some(vec![id.clone()]),
                    ..Default::default()
                };
                let report =
                    crate::retention::apply_current(&fx.lib, &data, &fx.probe, &opts).unwrap();
                assert_eq!(report.deleted.len(), 1, "{report:?}");
                assert!(!input.journal_dir.exists());
                assert_eq!(
                    fx.lib.load_meeting(&id).unwrap().recording.unwrap().state,
                    schema::RecordingState::Deleted
                );
                // The deletion restarted the failed save itself.
                assert_eq!(queue.get(&job).unwrap().state, JobState::Queued);
            } else {
                std::fs::write(&audio, &encoded).unwrap();
                fx.lib
                    .write(|tx| {
                        queue.restart_finished(
                            tx,
                            RECORD_FINAL_KIND,
                            &input.session_id,
                            serde_json::to_value(&input).unwrap(),
                        )
                    })
                    .unwrap();
            }
            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            assert_eq!(save(&retry).unwrap(), id);
            retry.release(&fx.lib).unwrap();
            assert!(!input.journal_dir.exists());
            if !resolve_by_delete {
                let after = crate::retention::apply_current(
                    &fx.lib,
                    &data,
                    &fx.probe,
                    &crate::retention::RetentionOptions::default(),
                )
                .unwrap();
                assert_eq!(after.deleted.len(), 1, "{after:?}");
            }
        }
    }

    #[test]
    fn r75_final_retry_accepts_intact_audio_in_renamed_meeting_folder() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let (input, job, id, _, _) = start_interrupted_final(&mut fx);
        let dir = fx.lib.meeting_dir(&id).unwrap();
        let renamed = dir.with_file_name(format!("renamed-{}", id.short_hex()));
        std::fs::rename(&dir, &renamed).unwrap();

        let queue = Queue::open(fx.lib.root()).unwrap();
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let saved = run_final(&fx, &retry, &input).unwrap();
        assert_eq!(saved, id);
        assert!(!input.journal_dir.exists());
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
    }

    #[test]
    fn r75_final_retry_verifies_outputs_when_journal_is_absent() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let (input, job, id, audio, _) = start_interrupted_final(&mut fx);
        let saved_audio = std::fs::read(&audio).unwrap();
        let held = fx._tmp.path().join("journal-offline");
        std::fs::rename(&input.journal_dir, &held).unwrap();
        std::fs::remove_file(&audio).unwrap();

        let queue = Queue::open(fx.lib.root()).unwrap();
        let save = |lease: &LeaseHandle| run_final(&fx, lease, &input);
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let err = save(&retry).unwrap_err();
        assert_eq!(err.code(), "recording_save_unverified", "{err}");
        assert!(
            !err.to_string()
                .contains(broscribe_core::activity::FINAL_SAVE_KEPT_CAPTURE),
            "must not claim capture is kept when journal is absent: {err}"
        );
        assert!(
            err.to_string()
                .contains(broscribe_core::activity::FINAL_SAVE_MISSING_CAPTURE),
            "{err}"
        );
        retry.fail(&fx.lib, err.to_string()).unwrap();
        retry.release(&fx.lib).unwrap();
        while queue.get(&job).unwrap().attempts < broscribe_core::queue::MAX_ATTEMPTS {
            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let err = save(&retry).unwrap_err();
            assert_eq!(err.code(), "recording_save_unverified", "{err}");
            retry.fail(&fx.lib, err.to_string()).unwrap();
            retry.release(&fx.lib).unwrap();
        }
        assert_eq!(queue.get(&job).unwrap().state, JobState::Failed);

        std::fs::write(&audio, &saved_audio).unwrap();
        let failed = queue.get(&job).unwrap();
        let queued = fx
            .lib
            .write(|tx| queue.enqueue(tx, &failed.kind, &failed.key, failed.input.clone()))
            .unwrap();
        assert_eq!(queued, job);
        assert_eq!(queue.get(&job).unwrap().attempts, 0);
        let retry2 = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        assert_eq!(save(&retry2).unwrap(), id);
        assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
    }

    #[test]
    fn r76_storage_holds_unproven_capture_journal_when_final_job_metadata_is_missing_or_quarantined()
     {
        for mode in ["missing_folder", "missing_job_json", "quarantined"] {
            let mut fx = Fixture::new();
            let data = fx._tmp.path().to_owned();
            fx.lib = fx.lib.clone().with_cleanup_profile(&data);
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (input, job, id, audio, chunk) = start_interrupted_final(&mut fx);
            let samples = 0.25f32.to_le_bytes().repeat(16_000);
            std::fs::remove_file(&audio).unwrap();

            let queue = Queue::open(fx.lib.root()).unwrap();
            for _ in 0..2 {
                let attempt = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
                let err = run_final(&fx, &attempt, &input).unwrap_err();
                assert_eq!(err.code(), "recording_save_unverified");
                attempt.fail(&fx.lib, err.to_string()).unwrap();
                attempt.release(&fx.lib).unwrap();
            }
            assert_eq!(queue.get(&job).unwrap().attempts, 3);

            match mode {
                "missing_folder" => {
                    std::fs::rename(queue.job_dir(&job), data.join("offline-job-dir")).unwrap();
                }
                "missing_job_json" => {
                    std::fs::rename(
                        queue.job_dir(&job).join("job.json"),
                        data.join("offline-job.json"),
                    )
                    .unwrap();
                }
                "quarantined" => {
                    std::fs::write(queue.job_dir(&job).join("job.json"), b"{").unwrap();
                    let moved = fx
                        .lib
                        .write(|tx| queue.quarantine_invalid(tx, &job))
                        .unwrap();
                    assert!(moved.is_some());
                }
                _ => unreachable!(),
            }

            let mut policy = fx.config.clone();
            policy.retention = broscribe_core::config::Retention::DeleteImmediately {
                wait_until_named: false,
            };
            policy.save(&data).unwrap();

            for dry_run in [true, false] {
                let report = crate::retention::apply_current(
                    &fx.lib,
                    &data,
                    &fx.probe,
                    &crate::retention::RetentionOptions {
                        dry_run,
                        ..Default::default()
                    },
                )
                .unwrap();
                assert!(
                    report.deleted.is_empty(),
                    "mode={mode} dry_run={dry_run}: {report:?}"
                );
                assert_eq!(
                    report.pending.len(),
                    1,
                    "mode={mode} dry_run={dry_run}: {report:?}"
                );
                assert!(
                    report.pending[0].wait_message().is_none(),
                    "mode={mode} dry_run={dry_run}: {:?}",
                    report.pending[0]
                );
                assert!(
                    report.pending[0].items.iter().any(|item| {
                        item.path == input.journal_dir
                            && item.reason == cleanup::Doubt::RecordingInUse
                    }),
                    "mode={mode} dry_run={dry_run}: {:?}",
                    report.pending[0]
                );
            }
            assert_eq!(
                std::fs::read(&chunk).unwrap(),
                samples,
                "mode={mode}: capture audio must survive Storage"
            );
            assert_eq!(
                fx.lib.load_meeting(&id).unwrap().recording.unwrap().state,
                schema::RecordingState::Available,
                "mode={mode}"
            );

            // Explicit Delete recording still resolves it.
            let deleted = crate::retention::apply_current(
                &fx.lib,
                &data,
                &fx.probe,
                &crate::retention::RetentionOptions {
                    delete_now: true,
                    meetings: Some(vec![id.clone()]),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!(deleted.deleted.len(), 1, "mode={mode}: {deleted:?}");
            assert!(!input.journal_dir.exists(), "mode={mode}");
            assert_eq!(
                fx.lib.load_meeting(&id).unwrap().recording.unwrap().state,
                schema::RecordingState::Deleted,
                "mode={mode}"
            );
        }
    }

    fn clear_children(dir: &std::path::Path) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                std::fs::remove_dir_all(&path).unwrap();
            } else {
                std::fs::remove_file(&path).unwrap();
            }
        }
    }

    #[test]
    fn r76_final_retry_finishes_when_manifest_removed_before_empty_journal_dir() {
        // 1. Intact saved meeting + empty residual journal dir (manifest already unlinked).
        {
            let mut fx = Fixture::new();
            let data = fx._tmp.path().to_owned();
            fx.lib = fx.lib.clone().with_cleanup_profile(&data);
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (input, job, id, audio, _chunk) = start_interrupted_final(&mut fx);
            assert!(audio.is_file());
            clear_children(&input.journal_dir);
            assert!(input.journal_dir.is_dir());
            assert_eq!(std::fs::read_dir(&input.journal_dir).unwrap().count(), 0);

            let queue = Queue::open(fx.lib.root()).unwrap();
            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let saved = run_final(&fx, &retry, &input).unwrap();
            retry.release(&fx.lib).unwrap();
            assert_eq!(saved, id);
            assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
            assert!(
                !input.journal_dir.exists(),
                "empty owned folder goes quietly"
            );
            assert!(
                !broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now())
                    .unwrap()
                    .cleanup_details
                    .contains_key("recording-recovery"),
                "clean finish must not post a recovery receipt"
            );
        }

        // 2. Empty residual journal dir, but published audio is also missing -> unverified, not discarded.
        {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (input, job, _id, audio, chunk) = start_interrupted_final(&mut fx);
            std::fs::remove_file(&chunk).unwrap();
            std::fs::remove_file(
                input
                    .journal_dir
                    .join(broscribe_core::lifecycle::SESSION_MANIFEST),
            )
            .unwrap();
            std::fs::remove_file(&audio).unwrap();

            let queue = Queue::open(fx.lib.root()).unwrap();
            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let err = run_final(&fx, &retry, &input).unwrap_err();
            retry.fail(&fx.lib, err.to_string()).unwrap();
            retry.release(&fx.lib).unwrap();
            assert_eq!(err.code(), "recording_save_unverified", "{err}");
            assert!(
                err.to_string()
                    .contains(broscribe_core::activity::FINAL_SAVE_MISSING_CAPTURE),
                "{err}"
            );
            assert!(input.journal_dir.is_dir());
        }

        // 3. Intact saved meeting + unproven residual file inside manifest-less journal dir -> kept & reported.
        {
            let mut fx = Fixture::new();
            let data = fx._tmp.path().to_owned();
            fx.lib = fx.lib.clone().with_cleanup_profile(&data);
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (input, job, id, _audio, chunk) = start_interrupted_final(&mut fx);
            std::fs::remove_file(&chunk).unwrap();
            std::fs::remove_file(
                input
                    .journal_dir
                    .join(broscribe_core::lifecycle::SESSION_MANIFEST),
            )
            .unwrap();
            let stray = input.journal_dir.join("personal-notes.txt");
            std::fs::write(&stray, b"keep this").unwrap();

            let queue = Queue::open(fx.lib.root()).unwrap();
            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let saved = run_final(&fx, &retry, &input).unwrap();
            retry.release(&fx.lib).unwrap();
            assert_eq!(saved, id);
            assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
            assert_eq!(std::fs::read(&stray).unwrap(), b"keep this");
            let activity =
                broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
            assert!(
                activity.cleanup_details["recording-recovery"]
                    .text
                    .contains(&input.journal_dir.display().to_string())
            );
        }

        // 4. Real discard fence present -> refuses with recording_discarded.
        {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (input, job, _id, _audio, chunk) = start_interrupted_final(&mut fx);
            broscribe_core::lifecycle::write_discard_intent(
                input.journal_dir.parent().unwrap(),
                &input.session_id,
            )
            .unwrap();
            std::fs::remove_file(&chunk).unwrap();
            std::fs::remove_file(
                input
                    .journal_dir
                    .join(broscribe_core::lifecycle::SESSION_MANIFEST),
            )
            .unwrap();

            let queue = Queue::open(fx.lib.root()).unwrap();
            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let err = run_final(&fx, &retry, &input).unwrap_err();
            retry.release(&fx.lib).unwrap();
            assert_eq!(err.code(), "recording_discarded", "{err}");
            assert!(input.journal_dir.is_dir());
        }
    }

    #[test]
    fn r76_final_retry_finishes_when_deleted_recording_left_manifestless_journal_dir() {
        for keep_residual_file in [false, true] {
            let mut fx = Fixture::new();
            let data = fx._tmp.path().to_owned();
            fx.lib = fx.lib.clone().with_cleanup_profile(&data);
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (input, job, id, audio, chunk) = start_interrupted_final(&mut fx);
            std::fs::remove_file(&audio).unwrap();
            fx.lib
                .write(|tx| {
                    let mut m = tx.library().load_meeting(&id)?;
                    m.recording.as_mut().unwrap().state = schema::RecordingState::Deleted;
                    tx.save_meeting(&m)
                })
                .unwrap();
            std::fs::remove_file(
                input
                    .journal_dir
                    .join(broscribe_core::lifecycle::SESSION_MANIFEST),
            )
            .unwrap();
            if keep_residual_file {
                std::fs::write(&chunk, b"unverified leftover").unwrap();
            } else {
                clear_children(&input.journal_dir);
            }

            let queue = Queue::open(fx.lib.root()).unwrap();
            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let saved = run_final(&fx, &retry, &input).unwrap();
            retry.release(&fx.lib).unwrap();
            assert_eq!(saved, id);
            assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
            if keep_residual_file {
                assert_eq!(std::fs::read(&chunk).unwrap(), b"unverified leftover");
            } else {
                assert!(!input.journal_dir.exists());
            }
        }
    }

    #[test]
    fn r78_missing_published_audio_can_be_deleted_without_the_transcript() {
        use crate::retention::{self, Locations, RetentionOptions};

        let mut fx = Fixture::new();
        let data = fx._tmp.path().to_owned();
        fx.lib = fx.lib.clone().with_cleanup_profile(&data);
        fx.config.save(&data).unwrap();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let (_, job, id, audio, chunk) = start_interrupted_final(&mut fx);
        std::fs::remove_file(audio).unwrap();
        let before = broscribe_core::ops::reconcile_recording(&fx.lib, &id).unwrap();
        assert_eq!(
            before.recording.as_ref().unwrap().state,
            schema::RecordingState::Missing
        );
        let queue = Queue::open(fx.lib.root()).unwrap();
        let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        lease
            .fail_terminal(&fx.lib, "missing published audio")
            .unwrap();
        lease.release(&fx.lib).unwrap();
        let journal = broscribe_core::lifecycle::journal_root(&data);
        let (_, preview) = retention::explain_delete_now(
            &fx.lib,
            &fx.config,
            &fx.probe,
            before.clone(),
            Locations {
                journal_root: Some(&journal),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            preview
                .unwrap()
                .paths_to_remove
                .iter()
                .any(|path| chunk.starts_with(path))
        );
        let report = retention::apply_current(
            &fx.lib,
            &data,
            &fx.probe,
            &RetentionOptions {
                delete_now: true,
                meetings: Some(vec![id.clone()]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.deleted.len(), 1);
        let after = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(
            after.recording.unwrap().state,
            schema::RecordingState::Deleted
        );
        assert_eq!(after.segments, before.segments);
        assert!(!chunk.exists());
        assert_eq!(queue.get(&job).unwrap().state, JobState::Queued);
    }

    #[test]
    fn r78_retry_accepts_only_the_original_when_opening_the_meeting_recorded_missing() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let (input, job, id, audio, chunk) = start_interrupted_final(&mut fx);
        let original = std::fs::read(&audio).unwrap();
        std::fs::remove_file(&audio).unwrap();
        let state = |meeting: Meeting| meeting.recording.unwrap().state;
        assert_eq!(
            state(broscribe_core::ops::reconcile_recording(&fx.lib, &id).unwrap()),
            schema::RecordingState::Missing
        );
        let queue = Queue::open(fx.lib.root()).unwrap();
        let mut edited = original.clone();
        edited[44] ^= 1;
        std::fs::write(&audio, &edited).unwrap();
        let save = |lease: &LeaseHandle| run_final(&fx, lease, &input);
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let err = save(&retry).unwrap_err();
        retry.fail(&fx.lib, err.to_string()).unwrap();
        retry.release(&fx.lib).unwrap();
        assert_eq!(err.code(), "recording_save_unverified");
        assert_eq!(
            state(fx.lib.load_meeting(&id).unwrap()),
            schema::RecordingState::Missing
        );
        assert_eq!(std::fs::read(&audio).unwrap(), edited);
        assert!(chunk.is_file());

        std::fs::write(&audio, original).unwrap();
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        assert_eq!(save(&retry).unwrap(), id);
        retry.release(&fx.lib).unwrap();
        assert_eq!(
            state(fx.lib.load_meeting(&id).unwrap()),
            schema::RecordingState::Available
        );
        assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
    }

    #[test]
    fn r78_retry_ignores_foreign_track_entries_and_chunk_names() {
        use broscribe_core::{activity::FINAL_SAVE_MISSING_CAPTURE, lifecycle::SESSION_MANIFEST};
        for audio_intact in [true, false] {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (input, job, id, audio, chunk) = start_interrupted_final(&mut fx);
            let mic = chunk.parent().unwrap();
            std::fs::remove_dir_all(mic).unwrap();
            std::fs::remove_file(input.journal_dir.join(SESSION_MANIFEST)).unwrap();
            let foreign = if audio_intact {
                mic.to_owned()
            } else {
                std::fs::remove_file(&audio).unwrap();
                std::fs::create_dir_all(&chunk).unwrap();
                mic.join("notes.f32")
            };
            std::fs::write(&foreign, b"unrelated").unwrap();
            let queue = Queue::open(fx.lib.root()).unwrap();
            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let result = run_final(&fx, &retry, &input);
            retry.release(&fx.lib).unwrap();
            if audio_intact {
                assert_eq!(result.unwrap(), id);
                assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
            } else {
                let err = result.unwrap_err();
                assert_eq!(err.code(), "recording_save_unverified");
                assert!(
                    err.to_string().starts_with(FINAL_SAVE_MISSING_CAPTURE),
                    "{err}"
                );
            }
            assert_eq!(std::fs::read(&foreign).unwrap(), b"unrelated");
        }
    }

    /// Fable low 3: the restart of a failed final save runs after the
    /// deletion's record commit; a reservation it cannot read never stops
    /// Delete recording half-way (record Deleted, audio still there).
    #[test]
    fn r78_unreadable_reservation_does_not_stop_a_delete() {
        for damaged in [false, true] {
            let mut fx = Fixture::new();
            let data = fx._tmp.path().to_owned();
            fx.lib = fx.lib.clone().with_cleanup_profile(&data);
            fx.config.save(&data).unwrap();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let (_input, job, id, audio, _chunk) = start_interrupted_final(&mut fx);
            let queue = Queue::open(fx.lib.root()).unwrap();
            for _ in 0..2 {
                let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
                lease.fail(&fx.lib, "synthetic failure").unwrap();
                lease.release(&fx.lib).unwrap();
            }
            if damaged {
                // A zero-length reservation, as a partial restore can leave it.
                std::fs::write(queue.job_dir(&job).join(MEETING_ID_FILE), b"").unwrap();
            }
            let report = crate::retention::apply_current(
                &fx.lib,
                &data,
                &fx.probe,
                &crate::retention::RetentionOptions {
                    delete_now: true,
                    meetings: Some(vec![id.clone()]),
                    ..Default::default()
                },
            )
            .unwrap();
            assert_eq!((report.deleted.len(), report.pending.len()), (1, 0));
            assert!(!audio.exists(), "damaged={damaged}");
            assert!(
                cleanup::pending_entry(fx.lib.root(), &cleanup::Target::Recording(id.clone()))
                    .unwrap()
                    .is_none()
            );
            let state = fx.lib.load_meeting(&id).unwrap().recording.unwrap().state;
            assert_eq!(state, schema::RecordingState::Deleted);
            let job = queue.get(&job).unwrap();
            let expected = if damaged {
                (JobState::Failed, 3)
            } else {
                (JobState::Queued, 0)
            };
            assert_eq!((job.state, job.attempts), expected, "damaged={damaged}");
        }
    }

    /// A50-4: a restored saved marker without its proof does not release the
    /// last capture audio to Storage; Fable low 3: with chunks still in a
    /// folder that lost its manifest, the failure does not call them absent.
    #[test]
    fn r77_unproven_marker_and_manifestless_chunks_keep_the_capture() {
        let mut fx = Fixture::new();
        let data = fx._tmp.path().to_owned();
        fx.lib = fx.lib.clone().with_cleanup_profile(&data);
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let (input, job, _id, audio, chunk) = start_interrupted_final(&mut fx);
        let marker = input
            .journal_dir
            .join(broscribe_core::lifecycle::SAVED_JOURNAL);
        let mark = broscribe_core::ledger::capture_mark(&input.journal_dir).unwrap();
        std::fs::write(
            &marker,
            broscribe_core::fsutil::json_bytes(&marker, &mark).unwrap(),
        )
        .unwrap();
        std::fs::remove_file(&audio).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        std::fs::rename(queue.job_dir(&job).join("job.json"), data.join("job.json")).unwrap();
        let mut policy = fx.config.clone();
        policy.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        policy.save(&data).unwrap();
        crate::retention::apply_current(
            &fx.lib,
            &data,
            &fx.probe,
            &crate::retention::RetentionOptions::default(),
        )
        .unwrap();
        assert!(chunk.is_file(), "the only capture audio must stay");

        std::fs::rename(data.join("job.json"), queue.job_dir(&job).join("job.json")).unwrap();
        std::fs::remove_file(&marker).unwrap();
        std::fs::remove_file(
            input
                .journal_dir
                .join(broscribe_core::lifecycle::SESSION_MANIFEST),
        )
        .unwrap();
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let err = run_final(&fx, &retry, &input).unwrap_err();
        retry.release(&fx.lib).unwrap();
        assert!(
            err.to_string()
                .starts_with(broscribe_core::activity::FINAL_SAVE_KEPT_CAPTURE),
            "{err}"
        );
        assert!(chunk.is_file());
    }

    #[test]
    fn r76_final_retry_keeps_and_reports_unknown_version_decision_file() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let (input, job, id, _, _) = start_interrupted_final(&mut fx);
        let path =
            broscribe_core::live_identity::sidecar_path(fx.lib.root(), &input.session_id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        // An empty decision list in a format this release does not know.
        let restored = serde_json::json!({
            "version": broscribe_core::live_identity::SIDECAR_VERSION + 1,
            "session_id": input.session_id,
            "next_decision": 1,
            "decisions": [],
            "reviewed_turns": [{"turn_id": "turn-a"}],
        })
        .to_string();
        std::fs::write(&path, &restored).unwrap();

        let queue = Queue::open(fx.lib.root()).unwrap();
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let saved = run_final(&fx, &retry, &input).unwrap();
        retry.release(&fx.lib).unwrap();
        assert_eq!(saved, id);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), restored);
        let activity =
            broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        assert!(
            activity.cleanup_details["recording-recovery"]
                .text
                .contains(&path.display().to_string())
        );
        // Edits refuse to rewrite it.
        assert!(
            broscribe_core::live_identity::read_sidecar(fx.lib.root(), &input.session_id).is_err()
        );
    }

    fn interrupted_final_save(
        change_outputs: impl FnOnce(&std::path::Path, &std::path::Path),
        repairs: bool,
    ) {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let (input, job, id, audio, chunk) = start_interrupted_final(&mut fx);
        let samples = 0.25f32.to_le_bytes().repeat(16_000);
        assert_eq!(std::fs::read(&chunk).unwrap(), samples);
        let meeting = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(meeting.processing.status, ProcessingStatus::Done);
        assert!(!Index::health(fx.lib.root()).unwrap().is_current());
        let dir = fx.lib.meeting_dir(&id).unwrap();
        let md = dir.join(broscribe_core::paths::MEETING_MD);
        change_outputs(&audio, &md);

        let queue = Queue::open(fx.lib.root()).unwrap();
        let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
        let after_change = std::fs::read(&audio).ok();
        let result = run_final(&fx, &retry, &input);
        if repairs {
            assert_eq!(result.unwrap(), id);
            assert!(md.is_file(), "the retry must restore meeting.md");
            assert!(Index::health(fx.lib.root()).unwrap().is_current());
            assert!(!chunk.exists());
            assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
        } else {
            assert!(
                std::fs::read(&chunk).is_ok_and(|bytes| bytes == samples),
                "original audio must survive the retry"
            );
            let error = result.unwrap_err();
            assert_eq!(error.code(), "recording_save_unverified", "{error}");
            retry.fail(&fx.lib, error.to_string()).unwrap();
            retry.release(&fx.lib).unwrap();
            assert_eq!(queue.get(&job).unwrap().state, JobState::Failed);
            let activity =
                broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
            assert!(activity.items.iter().any(|item| {
                item.id == job.as_str()
                    && item
                        .progress
                        .words
                        .contains("The published audio is missing or could not be verified.")
            }));
        }
        assert_eq!(std::fs::read(&audio).ok(), after_change);
    }

    #[test]
    fn r70_final_save_with_only_changed_chunks_stays_pending() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut w = writer(&fx);
        w.append(CaptureTrack::Mic, 0, &[0.25; 16_000]).unwrap();
        let input = final_input(w.dir());
        let manifest = w.finish(1_000_000_000, "user").unwrap();
        let path = journal::chunk_path(
            &input.journal_dir,
            CaptureTrack::Mic,
            manifest.mic.chunks[0].seq,
        );
        let foreign = 0.75f32.to_le_bytes().repeat(16_000);
        std::fs::write(&path, &foreign).unwrap();
        let lease = claim(&fx, &input, false);
        let encoder = FakeEncoder::default();
        let error = run(
            &fx.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        assert_eq!(error.code(), "recording_chunks_unverified", "{error}");
        assert!(meeting_folders(fx.lib.root()).is_empty());
        assert!(encoder.calls.lock().unwrap().is_empty());
        assert_eq!(std::fs::read(&path).unwrap(), foreign);
        assert!(journal::load_manifest(&input.journal_dir).is_ok());
        let activity =
            broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        let details = &activity.cleanup_details["recording-recovery"].text;
        assert!(details.contains(&path.display().to_string()), "{details}");
    }

    #[test]
    #[cfg(unix)]
    fn r71_final_save_retries_when_a_sealed_chunk_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt as _;
        for missing in [true, false] {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let mut w = writer(&fx);
            w.append(CaptureTrack::Mic, 0, &[0.25; 16_000]).unwrap();
            w.rotate().unwrap();
            w.append(CaptureTrack::Mic, 1_000_000_000, &[0.5; 16_000])
                .unwrap();
            let input = final_input(w.dir());
            let manifest = w.finish(2_000_000_000, "user").unwrap();
            let path = journal::chunk_path(
                &input.journal_dir,
                CaptureTrack::Mic,
                manifest.mic.chunks[1].seq,
            );
            let backup = fx._tmp.path().join("backup.f32");
            let permissions = std::fs::metadata(&path).unwrap().permissions();
            if missing {
                std::fs::rename(&path, &backup).unwrap();
            } else {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
            }
            let lease = claim(&fx, &input, false);
            let save = || run_final(&fx, &lease, &input);
            assert!(save().is_err(), "published with an unavailable chunk");
            if missing {
                std::fs::rename(&backup, &path).unwrap();
            } else {
                std::fs::set_permissions(&path, permissions).unwrap();
            }
            assert!(meeting_folders(fx.lib.root()).is_empty());
            let id = save().unwrap();
            let recording = fx.lib.load_meeting(&id).unwrap().recording.unwrap();
            let encoded: serde_json::Value = broscribe_core::fsutil::read_json(
                &fx.lib.meeting_dir(&id).unwrap().join(recording.path),
            )
            .unwrap();
            let samples = encoded["tracks"][0]["samples"].as_array().unwrap();
            assert_eq!(samples.len(), 32_000);
            assert_eq!(samples[16_000].as_f64(), Some(0.5));
        }
    }

    fn final_input(dir: &std::path::Path) -> RecordInput {
        RecordInput {
            session_id: "synthetic-session".into(),
            journal_dir: dir.to_owned(),
            cutoff: None,
            partial_rescue: None,
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_finished_recording_reads_each_other_meeting_once() {
        let reads = |others| {
            let mut fixture = Fixture::new();
            fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            crate::testutil::add_other_meetings(&fixture.lib, others);
            let mut writer = writer(&fixture);
            for track in CaptureTrack::ALL {
                writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
            }
            let dir = writer.dir().to_owned();
            writer.finish(2_000_000_000, "user").unwrap();
            let input = final_input(&dir);
            let lease = claim(&fixture, &input, false);
            let before = broscribe_core::library::meeting_reads();
            run_final(&fixture, &lease, &input).unwrap();
            broscribe_core::library::meeting_reads() - before
        };
        assert_eq!(reads(5) - reads(0), 5);
    }

    #[test]
    fn record_forgetting_me_while_encoding_never_resurrects_me() {
        for person in [false, true] {
            let mut fixture = Fixture::new();
            fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            enroll_me(&mut fixture);
            let me = self_person(&fixture);
            // Me's voice on the mic, someone else on the system track.
            let mut writer = writer(&fixture);
            writer
                .append(CaptureTrack::Mic, 0, &speech(2.0, -8.0, 2))
                .unwrap();
            writer
                .append(CaptureTrack::System, 0, &speech(2.0, -35.0, 1))
                .unwrap();
            let dir = writer.dir().to_owned();
            writer.finish(2_000_000_000, "user").unwrap();
            let input = final_input(&dir);
            let lease = claim(&fixture, &input, false);
            let encoder = ForgetMeDuringEncode {
                inner: FakeEncoder::default(),
                lib: fixture.lib.clone(),
                me: me.clone(),
                person,
            };
            let id = run(
                &fixture.env(),
                &mut models(),
                &lease,
                &input,
                false,
                &encoder,
                &NoQuery,
            )
            .unwrap();
            lease.release(&fixture.lib).unwrap();
            assert_eq!(
                encoder.inner.calls.lock().unwrap().len(),
                1,
                "the second analysis reuses the verified encoding"
            );
            let meeting = fixture.lib.load_meeting(&id).unwrap();
            assert!(meeting.segments.iter().any(|s| s.track == "mic"));
            assert!(
                meeting
                    .speakers
                    .iter()
                    .all(|s| s.person_id.as_ref() != Some(&me)),
                "person={person}: {:?}",
                meeting.speakers
            );
            assert!(
                meeting
                    .participants
                    .iter()
                    .all(|p| p.person_id.as_ref() != Some(&me))
            );
            // No weak sample (nor centroid evidence) taught back to Me.
            assert!(
                fixture
                    .lib
                    .load_voiceprints(&me)
                    .unwrap()
                    .embeddings
                    .is_empty()
            );
            if person {
                assert!(!fixture.lib.person_dir(&me).exists());
            }
        }
    }

    #[test]
    fn record_mic_speech_dropped_as_echo_against_a_forgotten_voice_is_analysed_again() {
        let journal = |fixture: &Fixture| {
            let mut writer = writer(fixture);
            writer
                .set_meta(SessionMeta {
                    setup: Some("speakers_mic".into()),
                    language: Some("en".into()),
                    echo_handling: Some("none".into()),
                    ..Default::default()
                })
                .unwrap();
            // The mic hears only the loudspeaker: an echo of the remote side.
            let remote = speech(2.0, -35.0, 1);
            for track in CaptureTrack::ALL {
                writer.append(track, 0, &remote).unwrap();
            }
            let dir = writer.dir().to_owned();
            writer.finish(2_000_000_000, "user").unwrap();
            final_input(&dir)
        };
        // With Me enrolled, the echo is dropped from the mic.
        let mut control = Fixture::new();
        control.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        enroll_me(&mut control);
        let input = journal(&control);
        let lease = claim(&control, &input, false);
        let id = run_final(&control, &lease, &input).unwrap();
        let kept = control.lib.load_meeting(&id).unwrap();
        assert!(kept.segments.iter().all(|s| s.track == "system"));
        // Forgetting Me's voice while encoding: that drop decision is stale,
        // so the publication analyses again and keeps the mic speech.
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        enroll_me(&mut fixture);
        let me = self_person(&fixture);
        let input = journal(&fixture);
        let lease = claim(&fixture, &input, false);
        let encoder = ForgetMeDuringEncode {
            inner: FakeEncoder::default(),
            lib: fixture.lib.clone(),
            me,
            person: false,
        };
        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert!(meeting.segments.iter().any(|s| s.track == "mic"));
    }

    #[test]
    fn record_a_holder_that_lost_the_job_never_touches_the_current_attempts_audio() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let job = fixture
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    &input.session_id,
                    serde_json::to_value(&input).unwrap(),
                )
            })
            .unwrap();
        // A holder whose process was taken for dead, and the takeover.
        let gone = broscribe_platform::fakes::FakeProcessProbe::new(4242);
        let stale = queue.claim(&fixture.lib, &job, &gone).unwrap().unwrap();
        let current = queue
            .claim(&fixture.lib, &job, &fixture.probe)
            .unwrap()
            .unwrap();
        let encoder = FakeEncoder::default();
        // The current attempt's encoding, in progress.
        let theirs = crate::import::staged_audio_path(&current, encoder.extension());
        std::fs::write(&theirs, b"current attempt").unwrap();
        let error = run(
            &fixture.env(),
            &mut models(),
            &stale,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        assert_eq!(error.code(), "lease_lost", "{error}");
        assert_eq!(std::fs::read(&theirs).unwrap(), b"current attempt");
        assert!(!crate::import::staged_audio_path(&stale, encoder.extension()).exists());
        assert!(fixture.lib.list_meeting_dirs().unwrap().is_empty());
        let id = run(
            &fixture.env(),
            &mut models(),
            &current,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        assert!(fixture.lib.meeting_exists(&id).unwrap());
        assert_eq!(std::fs::read(&theirs).unwrap(), b"current attempt");
        drop(stale);
        current.release(&fixture.lib).unwrap();
    }

    /// Meeting folders `YYYY/MM/<name>` under `root`, with or without
    /// `meeting.json`.
    fn meeting_folders(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let digits = |p: &std::path::Path, n: usize| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|s| s.len() == n && s.bytes().all(|b| b.is_ascii_digit()))
        };
        let dirs = |p: &std::path::Path| -> Vec<std::path::PathBuf> {
            std::fs::read_dir(p)
                .unwrap()
                .map(|entry| entry.unwrap())
                .filter(|entry| entry.file_type().unwrap().is_dir())
                .map(|entry| entry.path())
                .collect()
        };
        let mut out = Vec::new();
        for year in dirs(root).into_iter().filter(|p| digits(p, 4)) {
            for month in dirs(&year).into_iter().filter(|p| digits(p, 2)) {
                out.extend(dirs(&month));
            }
        }
        out
    }

    #[test]
    fn record_unreadable_meetings_are_isolated_unless_they_may_be_the_sessions_own() {
        // An unrelated unreadable meeting never blocks publication.
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let other = Meeting::new(
            fixture.lib.new_meeting_id().unwrap(),
            Source::Import,
            chrono::DateTime::parse_from_rfc3339("2020-01-02T03:04:00Z").unwrap(),
        );
        let other_dir = fixture
            .lib
            .write(|tx| tx.create_meeting_dir(&other))
            .unwrap();
        std::fs::write(
            other_dir.join(broscribe_core::paths::MEETING_JSON),
            b"{ unreadable",
        )
        .unwrap();
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let id = run_final(&fixture, &lease, &input).unwrap();
        assert!(fixture.lib.meeting_exists(&id).unwrap());

        // An unreadable folder named for this session's start minute may be
        // its own provisional meeting: nothing is published a second time.
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = self::writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 3)).unwrap();
        }
        let dir = writer.dir().to_owned();
        let own = Meeting::new(
            fixture.lib.new_meeting_id().unwrap(),
            Source::Recording,
            writer.manifest().started_at.fixed_offset(),
        );
        writer.finish(2_000_000_000, "user").unwrap();
        let own_dir = fixture.lib.write(|tx| tx.create_meeting_dir(&own)).unwrap();
        std::fs::write(
            own_dir.join(broscribe_core::paths::MEETING_JSON),
            b"{ unreadable",
        )
        .unwrap();
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let error = run_final(&fixture, &lease, &input).unwrap_err();
        assert_eq!(error.code(), "invalid_input", "{error}");
        assert_eq!(meeting_folders(fixture.lib.root()), vec![own_dir]);
        assert!(dir.exists());
    }

    #[test]
    fn r58_recovered_recording_keeps_its_legacy_journal_on_save_and_retry() {
        use broscribe_core::ledger;
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
        }
        let input = final_input(writer.dir());
        writer.finish(2_000_000_000, "user").unwrap();
        // A pre-upgrade journal's evidence never had a proof; it is still used.
        let legacy_roster = broscribe_readers::RosterEvent {
            observed_s: 1.0,
            members: vec![broscribe_readers::RosterMember {
                name: "Legacy Example".into(),
                email: None,
                is_self: false,
            }],
        };
        broscribe_core::fsutil::write_json_atomic(
            &input.journal_dir.join("roster.json"),
            &legacy_roster,
        )
        .unwrap();
        let root = input.journal_dir.parent().unwrap();
        let stores = ledger::Stores::of(fixture.lib.root(), None, Some(root));
        std::fs::remove_file(
            stores
                .journal
                .as_ref()
                .unwrap()
                .file(&ledger::Owner::Session(input.session_id.clone())),
        )
        .unwrap();
        ledger::migrate_profile(&fixture.lib, &stores).unwrap();
        assert!(
            broscribe_core::lifecycle::journal_is_frozen_legacy(
                &fixture.lib,
                root,
                &input.session_id
            )
            .unwrap()
        );
        let save = |lease: &LeaseHandle| run_final(&fixture, lease, &input).unwrap();
        let lease = claim(&fixture, &input, false);
        let id = save(&lease);
        assert!(fixture.lib.meeting_exists(&id).unwrap());
        assert!(
            fixture
                .lib
                .load_meeting(&id)
                .unwrap()
                .participants
                .iter()
                .any(|p| p.name.as_deref() == Some("Legacy Example"))
        );
        assert!(input.journal_dir.is_dir());
        assert!(
            broscribe_core::lifecycle::retained_journal_is_finished(&input.journal_dir).unwrap()
        );
        let activity =
            broscribe_core::activity::snapshot(&fixture.lib, &fixture.probe, schema::now())
                .unwrap();
        assert!(
            activity.cleanup_details["recording-recovery"]
                .text
                .contains(input.journal_dir.to_str().unwrap())
        );
        lease.release(&fixture.lib).unwrap();
        let queue = Queue::open(fixture.lib.root()).unwrap();
        let job = fixture
            .lib
            .write(|tx| {
                queue.restart_finished(
                    tx,
                    RECORD_FINAL_KIND,
                    &input.session_id,
                    serde_json::to_value(&input).unwrap(),
                )
            })
            .unwrap();
        let retry = queue
            .claim(&fixture.lib, &job, &fixture.probe)
            .unwrap()
            .unwrap();
        assert_eq!(save(&retry), id);
        assert!(input.journal_dir.is_dir());
    }

    #[test]
    fn r58_retry_keeps_preupgrade_audio_at_its_original_path() {
        use broscribe_core::ledger::{Owner, Store};
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
        }
        let input = final_input(writer.dir());
        writer.finish(2_000_000_000, "user").unwrap();
        let lease = claim(&fixture, &input, false);
        let encoder = FakeEncoder::default();
        let save = || {
            run(
                &fixture.env(),
                &mut models(),
                &lease,
                &input,
                false,
                &encoder,
                &NoQuery,
            )
        };
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordAfterRename));
        assert!(save().unwrap_err().to_string().contains("failpoint"));
        let reserved = std::fs::read_to_string(lease.job_dir().join(MEETING_ID_FILE)).unwrap();
        let id = MeetingId::parse(reserved.trim()).unwrap();
        let old =
            meeting_folders(fixture.lib.root())[0].join(format!("audio.{}", encoder.extension()));
        std::fs::remove_file(Store::library(fixture.lib.root()).file(&Owner::Meeting(id.clone())))
            .unwrap();
        let mut prior = std::fs::read(&old).unwrap();
        prior.extend_from_slice(b"synthetic older encoding");
        std::fs::write(&old, &prior).unwrap();
        assert_eq!(save().unwrap(), id);
        let meeting = fixture.lib.load_meeting(&id).unwrap();
        assert!(std::fs::read(&old).unwrap() == prior);
        assert_ne!(
            fixture.lib.meeting_audio_path(&meeting).unwrap().unwrap(),
            old
        );
    }

    #[test]
    fn record_retry_after_a_title_change_reuses_the_unpublished_folder() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let encoder = FakeEncoder::default();
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordAfterRename));
        run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        let left = meeting_folders(fixture.lib.root());
        assert_eq!(left.len(), 1);
        // Renamed before the retry: the folder name the retry derives differs
        // from the one the failed attempt left.
        broscribe_core::lifecycle::set_session_title(
            &fixture.lib,
            &journal_root(&fixture),
            "synthetic-session",
            "Renamed meanwhile",
            || Ok(()),
        )
        .unwrap();
        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        let folders = meeting_folders(fixture.lib.root());
        assert_eq!(folders, vec![fixture.lib.meeting_dir(&id).unwrap()]);
        assert_eq!(folders, left);
        assert_eq!(
            fixture.lib.load_meeting(&id).unwrap().title.as_deref(),
            Some("Renamed meanwhile")
        );
        assert!(
            folders[0]
                .join(format!("audio.{}", encoder.extension()))
                .is_file()
        );
        use broscribe_core::ledger::{Kind, Owner, Store};
        let store = Store::library(fixture.lib.root());
        let ledger = store.read(&Owner::Meeting(id)).unwrap().unwrap();
        assert!(ledger.entries.iter().any(|entry| {
            entry.kind == Kind::Record && store.resolve(entry) == folders[0].join("meeting.json")
        }));
        assert!(ledger.entries.iter().any(
            |entry| entry.kind == Kind::Recording && store.resolve(entry).starts_with(&left[0])
        ));
    }

    /// r42 A42-6: a reservation this job never wrote is refused before its ID
    /// gets a folder, audio or a ledger.
    #[test]
    fn r67_unlisted_reservation_is_refused_before_publishing() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut w = writer(&fx);
        for track in CaptureTrack::ALL {
            w.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
        }
        let dir = w.dir().to_owned();
        w.finish(2_000_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fx, &input, false);
        let reserved = fx.lib.new_meeting_id().unwrap();
        std::fs::write(lease.job_dir().join(MEETING_ID_FILE), reserved.as_str()).unwrap();
        let failed = run_final(&fx, &lease, &input).unwrap_err();
        assert_eq!(failed.code(), "already_exists", "{failed}");
        assert!(meeting_folders(fx.lib.root()).is_empty());
        assert!(
            broscribe_core::ledger::Store::library(fx.lib.root())
                .read(&broscribe_core::ledger::Owner::Meeting(reserved))
                .unwrap()
                .is_none()
        );
        assert!(dir.is_dir(), "the journal stays");
    }

    #[test]
    fn r68_final_save_ignores_and_reports_unusable_titles() {
        for (bytes, proof) in [
            (
                br#"{"title":"Restored title","set_at":"2026-01-01T00:00:00Z"}"#.as_slice(),
                false,
            ),
            (b"unreadable title".as_slice(), true),
        ] {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let mut w = writer(&fx);
            for track in CaptureTrack::ALL {
                w.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
            }
            let input = final_input(w.dir());
            w.finish(2_000_000_000, "user").unwrap();
            let path = input.journal_dir.join("title.json");
            std::fs::write(&path, bytes).unwrap();
            if proof {
                prove(&path);
            }
            let lease = claim(&fx, &input, false);
            let id = run_final(&fx, &lease, &input).unwrap();
            assert_ne!(
                fx.lib.load_meeting(&id).unwrap().title.as_deref(),
                Some("Restored title")
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            let activity =
                broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
            assert!(
                activity.cleanup_details["recording-recovery"]
                    .text
                    .contains("title.json")
            );
        }
    }

    #[test]
    fn final_save_refuses_a_partially_restored_folder_with_the_reserved_id() {
        for same_minute in [false, true] {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let mut w = writer(&fx);
            let started = w.manifest().started_at.fixed_offset();
            w.append(CaptureTrack::Mic, 0, &[0.25; 16_000]).unwrap();
            let input = final_input(w.dir());
            w.finish(1_000_000_000, "user").unwrap();
            let lease = claim(&fx, &input, false);
            let id = fx.lib.new_meeting_id().unwrap();
            lease
                .write_metadata(MEETING_ID_FILE, id.as_str().as_bytes())
                .unwrap();
            let when = if same_minute {
                started
            } else {
                started - chrono::Days::new(1)
            };
            let dir = fx.lib.root().join(broscribe_core::paths::meeting_rel_dir(
                &when,
                Some("restored"),
                &id,
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let markdown = dir.join("meeting.md");
            std::fs::write(&markdown, b"Synthetic restored meeting").unwrap();
            let result = run_final(&fx, &lease, &input);
            let error = result.unwrap_err();
            assert!(
                error.to_string().contains(&dir.display().to_string()),
                "{error}"
            );
            assert_eq!(meeting_folders(fx.lib.root()), vec![dir]);
            assert_eq!(
                std::fs::read(markdown).unwrap(),
                b"Synthetic restored meeting"
            );
            assert!(journal::chunk_path(&input.journal_dir, CaptureTrack::Mic, 0).is_file());
        }
    }

    #[test]
    fn r70_finalizes_legacy_recording_with_an_unused_reservation() {
        use broscribe_core::{fsutil, queue::JobId};

        for (collision, interrupted) in [
            (None, false),
            (Some(true), false),
            (Some(false), false),
            (None, true),
        ] {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let input = final_input(&journal_root(&fx).join("synthetic-session"));
            let samples = speech(2.0, -18.0, 4);
            let bytes: Vec<_> = samples
                .iter()
                .flat_map(|sample| sample.to_le_bytes())
                .collect();
            for track in CaptureTrack::ALL {
                let path = journal::chunk_path(&input.journal_dir, track, 0);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                fsutil::write_atomic(&path, &bytes).unwrap();
            }
            // Version 0.3.0 journals have neither chunk marks nor a journal ledger.
            let track = serde_json::json!({
                "segments": [{"index": 0, "generation": 0, "sample_rate": 16000, "started_ns": 0}],
                "chunks": [{"seq": 0, "segment": 0, "host_start_ns": 0, "frames": samples.len()}],
                "dropped_frames": 0,
            });
            let started = "2026-11-25T10:00:00Z";
            let stopped = "2026-11-25T10:00:02Z";
            let manifest = serde_json::json!({
                "version": 1, "session_id": input.session_id, "state": "stopped",
                "owner_pid": 42, "started_at": started, "stopped_at": stopped,
                "stopped_ns": 2_000_000_000_u64, "stop_reason": "user", "chunk_seconds": 2.0,
                "meta": {"library_root": fx.lib.root().canonicalize().unwrap(), "setup": "headphones", "language": "en"},
                "mic": track, "system": track, "pauses": [], "languages": [],
                "bookmarks": [], "notes": [], "participants": [],
            });
            fsutil::write_json_atomic(&input.journal_dir.join("session.json"), &manifest).unwrap();

            // The 0.3.0 job record after analysis failed, and the raw reservation
            // its first attempt wrote before any meeting was saved.
            let reserved = MeetingId::parse("m-00abcd").unwrap();
            let queue = Queue::open(fx.lib.root()).unwrap();
            let job = JobId::for_key(RECORD_FINAL_KIND, &input.session_id);
            let job_dir = queue.job_dir(&job);
            std::fs::create_dir(&job_dir).unwrap();
            let record = serde_json::json!({
                "id": job, "kind": RECORD_FINAL_KIND, "key": input.session_id, "input": input,
                "state": "failed", "lease": null, "attempts": 1, "error": "Synthetic analysis failure",
                "created_at": stopped, "updated_at": "2026-11-25T10:00:03Z",
            });
            fsutil::write_json_atomic(&job_dir.join("job.json"), &record).unwrap();
            let path = job_dir.join(MEETING_ID_FILE);
            fsutil::write_atomic(&path, reserved.as_str().as_bytes()).unwrap();

            if let Some(complete) = collision {
                let other = Meeting::new(
                    reserved.clone(),
                    Source::Import,
                    "2026-10-25T10:00:00Z".parse().unwrap(),
                );
                fx.lib
                    .write(|tx| {
                        let dir = tx.create_meeting_dir(&other)?;
                        if complete {
                            tx.save_meeting(&other)
                        } else {
                            std::fs::write(
                                dir.join("meeting.md"),
                                "Synthetic partially restored meeting",
                            )
                            .unwrap();
                            Ok(())
                        }
                    })
                    .unwrap();
                if !complete {
                    use broscribe_core::ledger::{Owner, Store};
                    std::fs::remove_file(
                        Store::library(fx.lib.root()).file(&Owner::Meeting(reserved.clone())),
                    )
                    .unwrap();
                }
            }
            let leftover = fx.lib.root().join(broscribe_core::paths::meeting_rel_dir(
                &started.parse().unwrap(),
                Some("older attempt"),
                &reserved,
            ));
            if interrupted {
                std::fs::create_dir_all(&leftover).unwrap();
                std::fs::write(leftover.join("audio.json"), b"Synthetic older encoding").unwrap();
            }
            let lease = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            let result = run_final(&fx, &lease, &input);
            assert_eq!(std::fs::read_to_string(path).unwrap(), reserved.as_str());
            assert_eq!(
                std::fs::read(journal::chunk_path(
                    &input.journal_dir,
                    CaptureTrack::Mic,
                    0
                ))
                .unwrap(),
                bytes
            );
            if let Some(complete) = collision {
                assert_eq!(
                    result.unwrap_err().code(),
                    "recording_reservation_unmatched"
                );
                if complete {
                    assert_eq!(
                        fx.lib.load_meeting(&reserved).unwrap().source,
                        Source::Import
                    );
                } else {
                    assert!(!fx.lib.meeting_exists(&reserved).unwrap());
                }
            } else {
                assert_eq!(result.unwrap(), reserved);
                assert_eq!(queue.get(&job).unwrap().state, JobState::Done);
                let meeting = fx.lib.load_meeting(&reserved).unwrap();
                assert_eq!(meeting.processing.status, ProcessingStatus::Done);
                assert_eq!(
                    meeting.source_id.as_deref(),
                    Some("recording:synthetic-session")
                );
            }
            if interrupted {
                assert_eq!(fx.lib.meeting_dir(&reserved).unwrap(), leftover);
                assert_eq!(
                    std::fs::read(leftover.join("audio.json")).unwrap(),
                    b"Synthetic older encoding"
                );
            }
            assert_eq!(meeting_folders(fx.lib.root()).len(), 1);
        }
    }

    #[test]
    fn r68_legacy_reservation_requires_a_meeting_for_its_session() {
        check_provisional_reservation("legacy match");
        check_provisional_reservation("legacy mismatch");
    }

    #[test]
    fn r68_reservation_with_provisional_meeting_is_checked_before_publication() {
        check_provisional_reservation("unlisted");
        check_provisional_reservation("changed");
    }

    fn check_provisional_reservation(case: &str) {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut w = writer(&fx);
        for track in CaptureTrack::ALL {
            w.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
        }
        let encoder = FakeEncoder::default();
        let preview = provisional_input(w.dir(), w.cutoff());
        let lease = claim(&fx, &preview, true);
        let id = run(
            &fx.env(),
            &mut models(),
            &lease,
            &preview,
            true,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fx.lib).unwrap();
        let input = final_input(w.dir());
        w.finish(2_000_000_000, "user").unwrap();
        let lease = claim(&fx, &input, false);
        if case.starts_with("legacy") {
            let path = lease.job_dir().join("job.json");
            let mut job: serde_json::Value = broscribe_core::fsutil::read_json(&path).unwrap();
            job.as_object_mut().unwrap().remove("owned_staging");
            broscribe_core::fsutil::write_json_atomic(&path, &job).unwrap();
        }
        if case == "changed" {
            lease
                .write_metadata(MEETING_ID_FILE, id.as_str().as_bytes())
                .unwrap();
        }
        let raw = if matches!(case, "changed" | "legacy mismatch") {
            "m-00abcd"
        } else {
            id.as_str()
        };
        let path = lease.job_dir().join(MEETING_ID_FILE);
        std::fs::write(&path, raw).unwrap();
        let result = run(
            &fx.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        );
        assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
        if case == "legacy match" {
            assert_eq!(result.unwrap(), id);
        } else {
            let error = result.unwrap_err();
            assert_eq!(
                error.code(),
                if case == "legacy mismatch" {
                    "recording_reservation_unmatched"
                } else {
                    "already_exists"
                }
            );
            assert_eq!(
                fx.lib.load_meeting(&id).unwrap().processing.status,
                ProcessingStatus::Provisional
            );
            assert!(
                !fx.lib
                    .meeting_dir(&id)
                    .unwrap()
                    .join(format!("audio.{}", encoder.extension()))
                    .exists()
            );
        }
    }

    #[test]
    fn r68_process_now_waits_for_the_caption_proof() {
        use std::io::Write as _;
        let fx = Fixture::new();
        let mut w = writer(&fx);
        for track in CaptureTrack::ALL {
            w.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
        }
        let input = provisional_input(w.dir(), w.cutoff());
        let path = input.journal_dir.join("captions.jsonl");
        std::fs::write(&path, b"old\n").unwrap();
        prove(&path);
        let file = std::fs::OpenOptions::new()
            .read(true)
            .append(true)
            .open(&path)
            .unwrap();
        file.lock().unwrap();
        (&file).write_all(b"new\n").unwrap();
        let (ready, started) = std::sync::mpsc::channel();
        let (send, received) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                ready.send(()).unwrap();
                send.send(
                    journal_evidence(&fx.lib, &input, &mut Vec::new())
                        .unwrap()
                        .captions,
                )
                .unwrap();
            });
            started.recv().unwrap();
            let early = received.recv_timeout(std::time::Duration::from_millis(100));
            cleanup::record_journal_metadata_mark_checked(
                &path,
                Some(&broscribe_core::ledger::full_bytes_mark(b"old\n")),
                &broscribe_core::ledger::full_bytes_mark(b"old\nnew\n"),
            )
            .unwrap();
            drop(file);
            assert!(matches!(
                early,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            ));
            assert_eq!(
                received.recv().unwrap().as_deref(),
                Some(b"old\nnew\n".as_slice())
            );
        });
    }

    #[test]
    fn r66_final_save_preserves_equal_length_middle_edit_in_listed_captions() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        std::fs::write(dir.join("roster.json"), b"{\"roster\":[]}\n").unwrap();
        prove(&dir.join("roster.json"));

        let event = broscribe_readers::ReaderEvent::Caption(broscribe_readers::CaptionEvent {
            caption_id: "fixture".into(),
            revision: 1,
            speaker_name: "Synthetic speaker".into(),
            is_self: false,
            text: "Synthetic statement".into(),
            observed_s: 1.9,
            start_s: 0.0,
            end_s: 2.0,
        });
        let line = format!("{}\n", serde_json::to_string(&event).unwrap());
        let published = line.repeat((3 << 20) / line.len());
        std::fs::write(dir.join("captions.jsonl"), &published).unwrap();
        prove(&dir.join("captions.jsonl"));
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let encoder = FakeEncoder::default();
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordAfterRename));
        run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        let meeting_dir = meeting_folders(fixture.lib.root()).remove(0);

        let dest = meeting_dir.join("captions.jsonl");
        assert_eq!(std::fs::read(&dest).unwrap(), published.as_bytes());
        let mid = published.len() / 2;
        let pos = mid + published[mid..].find("statement").unwrap();
        let mut edited = published.as_bytes().to_vec();
        edited[pos] = b'S';
        std::fs::write(&dest, &edited).unwrap();
        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        assert_eq!(fixture.lib.meeting_dir(&id).unwrap(), meeting_dir);
        let after = std::fs::read(&dest).unwrap();
        assert_eq!(after, edited);
    }

    #[test]
    fn r65_final_save_preserves_restored_roster_and_captions() {
        let mut fixture = Fixture::new();
        fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut writer = writer(&fixture);
        for track in CaptureTrack::ALL {
            writer.append(track, 0, &speech(2.0, -18.0, 4)).unwrap();
        }
        let dir = writer.dir().to_owned();
        writer.finish(2_000_000_000, "user").unwrap();
        std::fs::write(dir.join("roster.json"), b"{\"roster\":[]}\n").unwrap();
        prove(&dir.join("roster.json"));
        let input = final_input(&dir);
        let lease = claim(&fixture, &input, false);
        let encoder = FakeEncoder::default();
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordAfterRename));
        run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        let meeting_dir = meeting_folders(fixture.lib.root()).remove(0);

        std::fs::write(dir.join("captions.jsonl"), b"{\"text\":\"hi\"}\n").unwrap();
        prove(&dir.join("captions.jsonl"));
        let protected = fixture._tmp.path().join("protected-audio.wav");
        std::fs::write(&protected, b"restored sidecar").unwrap();
        std::fs::write(meeting_dir.join("roster.json"), b"restored sidecar").unwrap();
        let captions = meeting_dir.join("captions.jsonl");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&protected, &captions).unwrap();
        #[cfg(not(unix))]
        std::fs::write(&captions, b"restored sidecar").unwrap();

        let id = run(
            &fixture.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fixture.lib).unwrap();
        let final_dir = fixture.lib.meeting_dir(&id).unwrap();
        let activity =
            broscribe_core::activity::snapshot(&fixture.lib, &fixture.probe, schema::now())
                .unwrap();
        for name in ["roster.json", "captions.jsonl"] {
            assert_eq!(
                std::fs::read(final_dir.join(name)).unwrap(),
                b"restored sidecar"
            );
            assert!(
                activity.cleanup_details["recording-recovery"]
                    .text
                    .contains(name)
            );
        }
        #[cfg(unix)]
        assert_eq!(std::fs::read_link(captions).unwrap(), protected);
    }

    #[test]
    fn r75_first_save_keeps_and_reports_foreign_live_sidecars() {
        use broscribe_core::live_identity::{LiveSidecar, sidecar_path};

        for bytes in [
            serde_json::to_vec(&LiveSidecar::new("other-session")).unwrap(),
            Vec::new(),
        ] {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let mut w = writer(&fx);
            w.append(CaptureTrack::Mic, 0, &[0.25; 16_000]).unwrap();
            let input = final_input(w.dir());
            w.finish(1_000_000_000, "user").unwrap();
            let path = sidecar_path(fx.lib.root(), &input.session_id).unwrap();
            std::fs::create_dir(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &bytes).unwrap();
            let lease = claim(&fx, &input, false);

            let id = run_final(&fx, &lease, &input).unwrap();
            assert!(
                fx.lib
                    .load_meeting(&id)
                    .unwrap()
                    .live_attributions
                    .is_empty()
            );
            assert_eq!(std::fs::read(&path).unwrap(), bytes);
            let activity =
                broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
            assert!(
                activity.cleanup_details["recording-recovery"]
                    .text
                    .contains(&path.display().to_string())
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn r74_final_save_retry_preserves_and_reports_foreign_live_sidecar() {
        use broscribe_core::live_identity::{
            LiveAction, LiveRange, LiveSidecar, NewDecision, read_sidecar, record_decision,
            sidecar_path,
        };
        use std::os::unix::fs::PermissionsExt;

        for same_session_unconsumed in [false, true] {
            let mut fx = Fixture::new();
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let mut w = writer(&fx);
            w.append(CaptureTrack::Mic, 0, &[0.25; 16_000]).unwrap();
            let input = final_input(w.dir());
            w.finish(1_000_000_000, "user").unwrap();
            let live = sidecar_path(fx.lib.root(), &input.session_id).unwrap();
            let parent = live.parent().unwrap();
            std::fs::create_dir_all(parent).unwrap();
            broscribe_core::fsutil::write_json_atomic(&live, &LiveSidecar::new(&input.session_id))
                .unwrap();

            // Interrupt attempt 1 right at sidecar removal: meeting is Done, audio is published.
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o500)).unwrap();
            let lease = claim(&fx, &input, false);
            let save = |active: &LeaseHandle| run_final(&fx, active, &input);
            let err = save(&lease).unwrap_err();
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
            assert!(err.to_string().contains(".live"), "{err}");

            let id = fx.lib.list_meeting_ids().unwrap().pop().unwrap();
            assert_eq!(
                fx.lib.load_meeting(&id).unwrap().processing.status,
                ProcessingStatus::Done
            );
            let queue = Queue::open(fx.lib.root()).unwrap();
            let job = lease.id().clone();
            lease.fail(&fx.lib, err.to_string()).unwrap();
            lease.release(&fx.lib).unwrap();

            // Restore a sidecar with a manual speaker decision at the old pathname.
            let person = fx.lib.new_person_id();
            let target_session = if same_session_unconsumed {
                input.session_id.as_str()
            } else {
                "other-synthetic-session"
            };
            fx.lib
                .write(|tx| {
                    record_decision(
                        tx,
                        target_session,
                        NewDecision {
                            turn_id: "system-0".into(),
                            epoch: 0,
                            turn_revision: 1,
                            action: LiveAction::Name,
                            person_id: Some(person.clone()),
                            range: LiveRange {
                                track: "system".into(),
                                from_sample: 0,
                                to_sample: 16_000,
                                from: None,
                                to: None,
                            },
                        },
                    )
                })
                .unwrap();
            if !same_session_unconsumed {
                let other = sidecar_path(fx.lib.root(), target_session).unwrap();
                std::fs::rename(other, &live).unwrap();
                assert!(read_sidecar(fx.lib.root(), &input.session_id).is_err());
            }
            let expected_bytes = std::fs::read(&live).unwrap();

            let retry = queue.claim(&fx.lib, &job, &fx.probe).unwrap().unwrap();
            assert_eq!(save(&retry).unwrap(), id);
            retry.release(&fx.lib).unwrap();

            assert!(
                live.is_file(),
                "same_session_unconsumed={same_session_unconsumed}: restored live sidecar must be preserved"
            );
            assert_eq!(std::fs::read(&live).unwrap(), expected_bytes);
            let activity =
                broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
            let details = &activity.cleanup_details["recording-recovery"].text;
            assert!(
                details.contains(&live.display().to_string()),
                "same_session_unconsumed={same_session_unconsumed}: cleanup omitted the sidecar path"
            );
        }
    }

    #[test]
    fn recovered_recording_matches_actual_interval_not_later_event_after_hours_late_restart() {
        use std::sync::{Arc, Mutex};
        struct CapturingAsr(Arc<Mutex<Vec<String>>>);
        impl broscribe_models::Asr for CapturingAsr {
            fn transcribe(&self, _: &[f32]) -> Result<broscribe_models::AsrOutput> {
                Ok(broscribe_models::AsrOutput {
                    text: "synthetic recovered words".into(),
                    tokens: Vec::new(),
                })
            }
            fn accepts_hotwords(&self) -> bool {
                true
            }
            fn set_hotwords(&mut self, words: &[String]) -> Result<()> {
                *self.0.lock().unwrap() = words.to_vec();
                Ok(())
            }
        }

        let started: chrono::DateTime<chrono::Utc> = "2026-11-25T09:00:00Z".parse().unwrap();
        let noon: chrono::DateTime<chrono::Utc> = "2026-11-25T12:00:00Z".parse().unwrap();
        let event = |id: &str, title: &str, start: &str, end: &str, attendee: &str| {
            let start: chrono::DateTime<chrono::Utc> = start.parse().unwrap();
            let end: chrono::DateTime<chrono::Utc> = end.parse().unwrap();
            broscribe_integrations::CalendarEvent {
                id: id.into(),
                integration: broscribe_integrations::IntegrationId::Google,
                title: Some(title.into()),
                start,
                end,
                join_links: Vec::new(),
                app: Some("Zoom".into()),
                account_generation: None,
                google: Some(GOOGLE_AUTHORITY),
                remote: None,
                ical_uid: Some(id.into()),
                series_id: None,
                occurrence_id: Some(start.to_rfc3339()),
                attendees: vec![broscribe_integrations::Attendee {
                    name: Some(attendee.into()),
                    email: Some(format!("{id}@example.invalid")),
                    is_self: false,
                }],
            }
        };
        let earlier = event(
            "early-standup",
            "Synthetic Standup",
            "2026-11-25T09:00:00Z",
            "2026-11-25T09:15:00Z",
            "Alex Early",
        );
        let later = event(
            "later-review",
            "Synthetic Later Review",
            "2026-11-25T10:00:00Z",
            "2026-11-25T11:00:00Z",
            "Morgan Later",
        );
        let earlier_occurrence = earlier.recording_policy_id().unwrap();

        // Test both an already-recovered manifest whose `stopped_at` was saved
        // at restart time (noon) and a freshly recovered manifest.
        for legacy_recovered_stopped_at in [true, false] {
            let mut fixture = Fixture::new();
            fixture.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            let jroot = journal_root(&fixture);
            let mut w = journal::JournalWriter::create_with_started_at(
                &jroot,
                "synthetic-session",
                journal::SessionMeta {
                    library_root: Some(fixture.lib.root().canonicalize().unwrap()),
                    app: Some("Zoom".into()),
                    setup: Some("headphones".into()),
                    ..Default::default()
                },
                5.0,
                std::process::id(),
                started,
            )
            .unwrap();
            w.begin_segment(CaptureTrack::Mic, 0, None, 16_000, 0)
                .unwrap();
            w.begin_segment(CaptureTrack::System, 0, None, 16_000, 0)
                .unwrap();
            w.append(CaptureTrack::Mic, 0, &speech(1.0, -18.0, 2))
                .unwrap();
            // Include a pause (3s..5s) and a second chunk ending at 10s (09:00:10)
            // so the test exercises pause-adjusted recovery without synthesizing
            // ten minutes of DSP audio per iteration.
            w.pause(3_000_000_000).unwrap();
            w.resume(5_000_000_000).unwrap();
            w.append(CaptureTrack::System, 9_000_000_000, &speech(1.0, -18.0, 3))
                .unwrap();
            let dir = w.dir().to_owned();
            std::mem::forget(w);

            let mut recovered = journal::recover(&dir).unwrap();
            assert_eq!(
                recovered.stopped_at,
                Some("2026-11-25T09:00:10Z".parse().unwrap())
            );
            if legacy_recovered_stopped_at {
                // Simulate a manifest recovered by an older version at noon.
                recovered.stopped_at = Some(noon);
                broscribe_core::fsutil::write_json_atomic(
                    &dir.join(journal::MANIFEST_FILE),
                    &recovered,
                )
                .unwrap();
            }
            broscribe_core::fsutil::write_json_atomic(
                &dir.join("calendar.json"),
                &broscribe_integrations::CalendarCache {
                    events: vec![earlier.clone(), later.clone()],
                },
            )
            .unwrap();
            prove(&dir.join("calendar.json"));

            let input = final_input(&dir);
            let lease = claim(&fixture, &input, false);
            let seen_hotwords = Arc::new(Mutex::new(Vec::new()));
            let mut models = models();
            models.asr = Box::new(CapturingAsr(seen_hotwords.clone()));
            let id = run(
                &fixture.env(),
                &mut models,
                &lease,
                &input,
                false,
                &FakeEncoder::default(),
                &NoQuery,
            )
            .unwrap();
            let meeting = fixture.lib.load_meeting(&id).unwrap();
            assert_eq!(
                meeting.title.as_deref(),
                Some("Synthetic Standup"),
                "legacy={legacy_recovered_stopped_at}"
            );
            assert_eq!(
                meeting.calendar_occurrence.as_deref(),
                Some(earlier_occurrence.as_str()),
                "legacy={legacy_recovered_stopped_at}"
            );
            let hotwords = seen_hotwords.lock().unwrap();
            assert!(
                hotwords.iter().any(|w| w == "Alex Early"),
                "expected earlier attendee hotword, got {hotwords:?}"
            );
            assert!(
                !hotwords.iter().any(|w| w == "Morgan Later"),
                "later event attendee must not leak into hotwords: {hotwords:?}"
            );
        }

        // Normal stops keep their recorded `stopped_at` unchanged.
        let mut normal = journal::SessionManifest {
            version: 1,
            session_id: "normal".into(),
            state: journal::SessionState::Stopped,
            owner_pid: 1,
            started_at: started,
            stopped_at: Some(noon),
            stopped_ns: Some(600_000_000_000),
            stop_reason: Some("user".into()),
            chunk_seconds: 5.0,
            meta: journal::SessionMeta::default(),
            mic: journal::TrackJournal::default(),
            system: journal::TrackJournal::default(),
            pauses: Vec::new(),
            track_pauses: Vec::new(),
            languages: Vec::new(),
            bookmarks: Vec::new(),
            notes: Vec::new(),
            participants: Vec::new(),
        };
        assert_eq!(recording_end(&normal, 600.0), noon);
        normal.stop_reason = Some("recovered".into());
        assert_eq!(
            recording_end(&normal, 600.0),
            "2026-11-25T09:10:00Z"
                .parse::<chrono::DateTime<chrono::Utc>>()
                .unwrap()
        );
    }

    fn distinct_track_tone(track_idx: usize, rate: usize, frames: usize) -> Vec<f32> {
        const HZ: [[usize; 3]; 2] = [[300, 400, 500], [900, 1000, 1100]];
        let edge = (frames / 6).max(1);
        (0..frames)
            .map(|i| {
                let f = HZ[track_idx][if i < edge {
                    0
                } else if i < frames - edge {
                    1
                } else {
                    2
                }];
                0.25 * (std::f64::consts::TAU * f as f64 * i as f64 / rate as f64).sin() as f32
            })
            .collect()
    }

    fn dft_amplitude(samples: &[f32], rate: usize, hz: usize) -> f64 {
        let (x, y) = samples
            .iter()
            .enumerate()
            .fold((0.0, 0.0), |(x, y), (i, v)| {
                let angle = std::f64::consts::TAU * hz as f64 * i as f64 / rate as f64;
                (
                    x + f64::from(*v) * angle.cos(),
                    y + f64::from(*v) * angle.sin(),
                )
            });
        2.0 * x.hypot(y) / samples.len() as f64
    }

    fn verify_two_separate_tracks(chain: &DecoderChain, path: &std::path::Path, frames: usize) {
        const RATE: usize = 16_000;
        const HZ: [[usize; 3]; 2] = [[300, 400, 500], [900, 1000, 1100]];
        for t in 0..2 {
            let mut sink = broscribe_platform::fakes::CollectSink::default();
            let info = chain.decode_track(path, t, &mut sink).unwrap();
            assert_eq!(info.audio_tracks, 2);
            assert_eq!(sink.sample_rate, Some(RATE as u32));
            assert_eq!(sink.lost, 0);
            assert!(sink.samples.len().abs_diff(frames) <= 1600);
            for (window, start) in [1600, 23_040, 46_400].into_iter().enumerate() {
                let slice = &sink.samples[start..start + 3200];
                let own = dft_amplitude(slice, RATE, HZ[t][window]);
                let opposite = dft_amplitude(slice, RATE, HZ[1 - t][window]);
                assert!(
                    own > 0.15 && opposite < 0.015,
                    "track {t} window {window}: own={own:.4} opposite={opposite:.5}"
                );
            }
        }
    }

    #[test]
    fn record_two_tracks_start_stop_single_save_and_separate_audio() {
        const RATE: usize = 16_000;
        const FRAMES: usize = 51_200;
        let mut fx = Fixture::new();
        let ffmpeg = broscribe_platform::ffmpeg_encoder::FfmpegEncoder::locate();
        let use_ffmpeg = ffmpeg.is_available();
        if use_ffmpeg {
            fx.chain = DecoderChain::new(vec![
                Box::new(broscribe_platform::symphonia_decoder::SymphoniaDecoder::new()),
                Box::new(broscribe_platform::ffmpeg_decoder::FfmpegDecoder::locate()),
            ]);
        } else {
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        }

        let mut w = writer(&fx);
        for track in CaptureTrack::ALL {
            w.append(track, 0, &distinct_track_tone(track.index(), RATE, FRAMES))
                .unwrap();
        }
        let dir = w.dir().to_owned();
        w.finish(3_200_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fx, &input, false);
        let fake_enc = FakeEncoder::default();
        let encoder: &dyn AudioEncoder = if use_ffmpeg { &ffmpeg } else { &fake_enc };
        let id = run(
            &fx.env(),
            &mut models(),
            &lease,
            &input,
            false,
            encoder,
            &NoQuery,
        )
        .unwrap();
        lease.release(&fx.lib).unwrap();

        assert_eq!(
            fx.lib.list_meeting_ids().unwrap(),
            std::slice::from_ref(&id)
        );
        assert_eq!(meeting_folders(fx.lib.root()).len(), 1);
        assert!(
            !dir.exists(),
            "journal must retire after confirmed final save"
        );
        let meeting = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(meeting.processing.status, ProcessingStatus::Done);
        let audio = fx
            .lib
            .meeting_dir(&id)
            .unwrap()
            .join(meeting.recording.unwrap().path);
        verify_two_separate_tracks(&fx.chain, &audio, FRAMES);
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
    }

    #[test]
    fn record_killed_private_encoder_output_cleans_on_retry_and_preserves_replacement() {
        const RATE: usize = 16_000;
        const FRAMES: usize = 51_200;
        let mut fx = Fixture::new();
        let ffmpeg = broscribe_platform::ffmpeg_encoder::FfmpegEncoder::locate();
        let use_ffmpeg = ffmpeg.is_available();
        if use_ffmpeg {
            fx.chain = DecoderChain::new(vec![
                Box::new(broscribe_platform::symphonia_decoder::SymphoniaDecoder::new()),
                Box::new(broscribe_platform::ffmpeg_decoder::FfmpegDecoder::locate()),
            ]);
        } else {
            fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        }

        let mut w = writer(&fx);
        for track in CaptureTrack::ALL {
            w.append(track, 0, &distinct_track_tone(track.index(), RATE, FRAMES))
                .unwrap();
        }
        let dir = w.dir().to_owned();
        w.finish(3_200_000_000, "user").unwrap();
        let input = final_input(&dir);

        // Attempt 1 writes full two-track audio inside the private encoder folder and
        // fails before `adopt()` runs (simulating a worker crash right after encode).
        struct FailAfterEncode<'a>(&'a dyn AudioEncoder);
        impl AudioEncoder for FailAfterEncode<'_> {
            fn name(&self) -> &str {
                "fail-after-encode"
            }
            fn extension(&self) -> &str {
                self.0.extension()
            }
            fn encode(
                &self,
                out: &std::path::Path,
                settings: &broscribe_platform::EncodeSettings,
                tracks: &mut [broscribe_platform::EncoderTrack<'_>],
            ) -> broscribe_platform::Result<Vec<broscribe_platform::EncodedTrack>> {
                self.0.encode(out, settings, tracks)?;
                assert!(out.is_file());
                Err(Error::Internal("simulated crash before adopt".into()))
            }
        }
        let fake_enc = FakeEncoder::default();
        let real_enc: &dyn AudioEncoder = if use_ffmpeg { &ffmpeg } else { &fake_enc };
        let lease1 = claim(&fx, &input, false);
        let job_id = lease1.id().clone();
        let err = run(
            &fx.env(),
            &mut models(),
            &lease1,
            &input,
            false,
            &FailAfterEncode(real_enc),
            &NoQuery,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("simulated crash before adopt"),
            "{err}"
        );

        let job_dir = lease1.job_dir();
        let private_dirs: Vec<_> = std::fs::read_dir(&job_dir)
            .unwrap()
            .filter_map(|e| {
                let p = e.unwrap().path();
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with(cleanup::JobArtifact::PRIVATE_OUTPUT_PREFIX))
                    .then_some(p)
            })
            .collect();
        assert_eq!(private_dirs.len(), 1, "private output folder left by crash");

        // Also plant:
        // (a) a reserved private folder whose child file WAS recorded with prior identity,
        //     then atomically replaced by another regular file of the SAME NAME and nlink=1
        //     with IDENTICAL bytes inside the ORIGINAL private folder -> MUST NOT BE REMOVED!
        let swapped_child_dir = job_dir.join(".broscribe-out-audio.swapped.m4a");
        lease1.reserve_stage(&fx.lib, &swapped_child_dir).unwrap();
        std::fs::create_dir(&swapped_child_dir).unwrap();
        let swapped_dir_id = cleanup::FileIdentity::from_dir(&swapped_child_dir).unwrap();
        lease1
            .created_stage(&fx.lib, &swapped_child_dir, swapped_dir_id)
            .unwrap();
        let swapped_child = swapped_child_dir.join("audio.swapped.m4a");
        std::fs::write(&swapped_child, b"same-bytes-replacement").unwrap();
        {
            let mut f = std::fs::File::open(&swapped_child).unwrap();
            let fid = cleanup::FileIdentity::from_file(&f).unwrap();
            let mark = broscribe_core::ledger::full_handle_mark(&swapped_child, &mut f).unwrap();
            lease1
                .stage_recorder()
                .record_private_output(&fx.lib, &swapped_child_dir, &swapped_child, fid, mark)
                .unwrap();
        }
        let swap_file = job_dir.join(".swap-child-file");
        std::fs::write(&swap_file, b"same-bytes-replacement").unwrap();
        std::fs::rename(&swap_file, &swapped_child).unwrap();

        // (b) a reserved private folder containing an UNPROVEN file (no prior child
        //     identity persisted) -> MUST NOT BE REMOVED!
        let unproven_dir = job_dir.join(".broscribe-out-audio.unproven.m4a");
        lease1.reserve_stage(&fx.lib, &unproven_dir).unwrap();
        std::fs::create_dir(&unproven_dir).unwrap();
        let unproven_id = cleanup::FileIdentity::from_dir(&unproven_dir).unwrap();
        lease1
            .created_stage(&fx.lib, &unproven_dir, unproven_id)
            .unwrap();
        std::fs::write(unproven_dir.join("audio.unproven.m4a"), b"unproven-keep").unwrap();

        // (c) a reserved private folder replaced by a foreign directory -> MUST NOT BE REMOVED!
        let replaced_dir = job_dir.join(".broscribe-out-audio.foreign.m4a");
        lease1.reserve_stage(&fx.lib, &replaced_dir).unwrap();
        std::fs::create_dir(&replaced_dir).unwrap();
        let orig_id = cleanup::FileIdentity::from_dir(&replaced_dir).unwrap();
        lease1
            .created_stage(&fx.lib, &replaced_dir, orig_id)
            .unwrap();
        let swap = job_dir.join(".swap-foreign");
        std::fs::create_dir(&swap).unwrap();
        std::fs::write(swap.join("audio.foreign.m4a"), b"foreign-keep").unwrap();
        std::fs::remove_dir(&replaced_dir).unwrap();
        std::fs::rename(&swap, &replaced_dir).unwrap();
        lease1.fail(&fx.lib, err.to_string()).unwrap();
        lease1.release(&fx.lib).unwrap();

        // Attempt 2 cleans the proven killed private output automatically, publishes once,
        // and leaves ALL three replaced/unproven private folders untouched AND reported.
        let q = Queue::open(fx.lib.root()).unwrap();
        let lease2 = q.claim(&fx.lib, &job_id, &fx.probe).unwrap().unwrap();
        let saved = run(
            &fx.env(),
            &mut models(),
            &lease2,
            &input,
            false,
            real_enc,
            &NoQuery,
        )
        .unwrap();
        lease2.release(&fx.lib).unwrap();

        assert!(
            !private_dirs[0].exists(),
            "proven killed private encoder output must be cleaned on retry"
        );
        assert_eq!(
            std::fs::read(&swapped_child).unwrap(),
            b"same-bytes-replacement",
            "same-name regular replacement inside original private folder must stay intact"
        );
        assert_eq!(
            std::fs::read(unproven_dir.join("audio.unproven.m4a")).unwrap(),
            b"unproven-keep",
            "unproven file without prior identity must stay intact"
        );
        assert_eq!(
            std::fs::read(replaced_dir.join("audio.foreign.m4a")).unwrap(),
            b"foreign-keep",
            "replaced private folder must stay intact"
        );
        let activity =
            broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
        let recovery_text = &activity.cleanup_details["recording-recovery"].text;
        for kept in [&swapped_child_dir, &unproven_dir, &replaced_dir] {
            assert!(
                recovery_text.contains(&kept.display().to_string()),
                "Activity must report retained unverified staging {}: {recovery_text}",
                kept.display()
            );
        }

        let meeting = fx.lib.load_meeting(&saved).unwrap();
        let audio = fx
            .lib
            .meeting_dir(&saved)
            .unwrap()
            .join(meeting.recording.unwrap().path);
        verify_two_separate_tracks(&fx.chain, &audio, FRAMES);

        // Immediate retention removes the published recording without leaving our proven
        // killed private AAC behind, while keeping and explicitly reporting all three
        // unverified/replaced private folders in `left_in_place` (no false silent success).
        let mut cfg = fx.config.clone();
        cfg.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let report = crate::retention::apply(
            &fx.lib,
            &cfg,
            &fx.probe,
            &crate::retention::RetentionOptions {
                journal_root: Some(journal_root(&fx)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(report.deleted.len(), 1, "{report:?}");
        assert!(!audio.exists());
        assert!(!private_dirs[0].exists());
        assert_eq!(
            report.deleted[0].left_in_place.len(),
            3,
            "retention must report all three retained unverified private folders: {:?}",
            report.deleted[0].left_in_place
        );
        assert!(
            report.deleted[0]
                .left_in_place
                .iter()
                .all(|item| item.reason == cleanup::Left::UnverifiedStaging)
        );
        assert_eq!(
            std::fs::read(&swapped_child).unwrap(),
            b"same-bytes-replacement"
        );
        assert_eq!(
            std::fs::read(unproven_dir.join("audio.unproven.m4a")).unwrap(),
            b"unproven-keep"
        );
        assert_eq!(
            std::fs::read(replaced_dir.join("audio.foreign.m4a")).unwrap(),
            b"foreign-keep"
        );
    }

    #[test]
    fn record_restored_open_system_chunk_recovers_full_audio_without_silent_tail() {
        const RATE: usize = 16_000;
        const FRAMES: usize = 51_200;
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let jroot = journal_root(&fx);
        let canonical_lib = fx.lib.root().canonicalize().unwrap();
        let mut w = JournalWriter::create(
            &jroot,
            "synthetic-session",
            SessionMeta {
                library_root: Some(canonical_lib.clone()),
                setup: Some("headphones".into()),
                language: Some("en".into()),
                ..Default::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        broscribe_core::ledger::Store::journal(&jroot, fx.lib.root())
            .record(
                &broscribe_core::ledger::Owner::Session("synthetic-session".into()),
                w.dir(),
                broscribe_core::ledger::Kind::Journal,
            )
            .unwrap();
        w.defer_close_writes(std::time::Duration::from_secs(60));
        for track in CaptureTrack::ALL {
            let samples = distinct_track_tone(track.index(), RATE, FRAMES);
            w.begin_segment(track, 0, None, RATE as u32, 0).unwrap();
            w.append(track, 0, &samples[..1600]).unwrap();
            w.append(track, 100_000_000, &samples[1600..]).unwrap();
        }
        let dir = w.dir().to_owned();
        std::mem::forget(w);

        let sys_tail = journal::chunk_path(&dir, CaptureTrack::System, 1);
        let away = fx._tmp.path().join("temporarily-away");
        std::fs::rename(&sys_tail, &away).unwrap();

        // First recovery while system tail is unavailable must refuse cleanly and keep WAL.
        let first = journal::recover_orphans(&jroot, &canonical_lib).unwrap();
        assert!(first.recovered.is_empty());
        assert_eq!(first.failed.len(), 1);
        assert!(!first.failed[0].corrupt());
        assert!(dir.join(journal::WAL_FILE).is_file());

        // Restore original open chunk before save -> full tail is recovered & published.
        std::fs::rename(&away, &sys_tail).unwrap();
        let after = journal::recover(&dir).unwrap();
        assert_eq!(after.mic.chunks.len(), 2);
        assert_eq!(after.system.chunks.len(), 2);

        let input = final_input(&dir);
        let lease = claim(&fx, &input, false);
        let saved = run(
            &fx.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        lease.release(&fx.lib).unwrap();
        let audio = fx
            .lib
            .meeting_dir(&saved)
            .unwrap()
            .join(fx.lib.load_meeting(&saved).unwrap().recording.unwrap().path);
        verify_two_separate_tracks(&fx.chain, &audio, FRAMES);
    }

    #[test]
    fn record_equal_level_duplicated_track_is_refused_and_preserves_journal() {
        const RATE: usize = 16_000;
        const FRAMES: usize = 51_200;
        struct DuplicateMicEncoder;
        impl AudioEncoder for DuplicateMicEncoder {
            fn name(&self) -> &str {
                "duplicate-mic"
            }
            fn extension(&self) -> &str {
                "json"
            }
            fn encode(
                &self,
                out: &std::path::Path,
                settings: &broscribe_platform::EncodeSettings,
                tracks: &mut [broscribe_platform::EncoderTrack<'_>],
            ) -> broscribe_platform::Result<Vec<broscribe_platform::EncodedTrack>> {
                // Encode directly into duplicated tracks before publishing so
                // `adopt` accepts the encoder's own output and `finalize::verify`
                // is what rejects the equal-level track duplication.
                let mut encoded = Vec::with_capacity(tracks.len());
                let mut first_samples: Option<Vec<f32>> = None;
                let mut json_tracks = Vec::with_capacity(tracks.len());
                for track in tracks.iter_mut() {
                    let mut samples = Vec::new();
                    let mut buf = [0.0f32; 4096];
                    loop {
                        let n = track.source.read(&mut buf)?;
                        if n == 0 {
                            break;
                        }
                        samples.extend_from_slice(&buf[..n]);
                    }
                    encoded.push(broscribe_platform::EncodedTrack {
                        title: track.title.to_string(),
                        frames: samples.len() as u64,
                    });
                    let stored = match &first_samples {
                        Some(mic) => mic.clone(),
                        None => {
                            first_samples = Some(samples.clone());
                            samples
                        }
                    };
                    json_tracks.push(serde_json::json!({
                        "title": track.title,
                        "samples": stored,
                    }));
                }
                let doc = serde_json::json!({
                    "sample_rate": settings.sample_rate,
                    "tracks": json_tracks,
                });
                std::fs::write(out, doc.to_string()).map_err(|e| Error::io_at(out, e))?;
                let mut file = std::fs::File::open(out).map_err(|e| Error::io_at(out, e))?;
                broscribe_core::fsutil::note_published_output(out, &mut file)?;
                Ok(encoded)
            }
        }

        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut w = writer(&fx);
        for track in CaptureTrack::ALL {
            w.append(track, 0, &distinct_track_tone(track.index(), RATE, FRAMES))
                .unwrap();
        }
        let dir = w.dir().to_owned();
        w.finish(3_200_000_000, "user").unwrap();
        let input = final_input(&dir);
        let lease = claim(&fx, &input, false);
        let err = run(
            &fx.env(),
            &mut models(),
            &lease,
            &input,
            false,
            &DuplicateMicEncoder,
            &NoQuery,
        )
        .unwrap_err();
        assert_eq!(err.code(), "decode", "{err}");
        assert!(fx.lib.list_meeting_ids().unwrap().is_empty());
        assert!(
            dir.exists(),
            "original journal must stay when verification fails"
        );
    }

    #[test]
    fn record_keeps_last_intact_private_copy_on_missing_or_altered_chunk_and_refuses_replaced_adoption()
     {
        const RATE: usize = 16_000;
        const FRAMES: usize = 51_200;

        struct FailAfterEncode<'a>(&'a dyn AudioEncoder);
        impl AudioEncoder for FailAfterEncode<'_> {
            fn name(&self) -> &str {
                self.0.name()
            }
            fn extension(&self) -> &str {
                self.0.extension()
            }
            fn encode(
                &self,
                out: &std::path::Path,
                settings: &broscribe_platform::EncodeSettings,
                tracks: &mut [broscribe_platform::EncoderTrack<'_>],
            ) -> broscribe_platform::Result<Vec<broscribe_platform::EncodedTrack>> {
                self.0.encode(out, settings, tracks)?;
                Err(Error::Internal("simulated crash before adopt".into()))
            }
        }

        struct ReplaceAfterEncode<'a>(&'a dyn AudioEncoder);
        impl AudioEncoder for ReplaceAfterEncode<'_> {
            fn name(&self) -> &str {
                self.0.name()
            }
            fn extension(&self) -> &str {
                self.0.extension()
            }
            fn encode(
                &self,
                out: &std::path::Path,
                settings: &broscribe_platform::EncodeSettings,
                tracks: &mut [broscribe_platform::EncoderTrack<'_>],
            ) -> broscribe_platform::Result<Vec<broscribe_platform::EncodedTrack>> {
                let ok = self.0.encode(out, settings, tracks)?;
                let other = out.with_extension("synthetic-copy");
                std::fs::copy(out, &other).unwrap();
                std::fs::rename(other, out).unwrap();
                Ok(ok)
            }
        }

        let ff = broscribe_platform::ffmpeg_encoder::FfmpegEncoder::locate();
        let fake = FakeEncoder::default();
        let use_ffmpeg = ff.is_available();
        let real_enc: &dyn AudioEncoder = if use_ffmpeg { &ff } else { &fake };

        let make_fx = || {
            let mut fx = Fixture::new();
            if use_ffmpeg {
                fx.chain = DecoderChain::new(vec![
                    Box::new(broscribe_platform::symphonia_decoder::SymphoniaDecoder::new()),
                    Box::new(broscribe_platform::ffmpeg_decoder::FfmpegDecoder::locate()),
                ]);
            } else {
                fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
            }
            let mut w = writer(&fx);
            for track in CaptureTrack::ALL {
                w.append(track, 0, &distinct_track_tone(track.index(), RATE, FRAMES))
                    .unwrap();
            }
            let dir = w.dir().to_owned();
            w.finish(3_200_000_000, "user").unwrap();
            (fx, dir)
        };

        // 1. Missing source chunk after post-encode crash: retry MUST preserve the
        //    intact private copy, warn in Activity, keep it even on terminal failure,
        //    and explicit `discard_session` removes the proven intact private copy.
        {
            let (fx, dir) = make_fx();
            let input = final_input(&dir);
            let lease1 = claim(&fx, &input, false);
            let job_id = lease1.id().clone();
            let err = run(
                &fx.env(),
                &mut models(),
                &lease1,
                &input,
                false,
                &FailAfterEncode(real_enc),
                &NoQuery,
            )
            .unwrap_err();
            let priv_dir = std::fs::read_dir(lease1.job_dir())
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| {
                    p.is_dir()
                        && p.file_name().is_some_and(|n| {
                            n.to_string_lossy()
                                .starts_with(cleanup::JobArtifact::PRIVATE_OUTPUT_PREFIX)
                        })
                })
                .expect("private dir left by crash");
            let priv_file = std::fs::read_dir(&priv_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let expected_bytes = std::fs::read(&priv_file).unwrap();
            lease1.fail(&fx.lib, err.to_string()).unwrap();
            lease1.release(&fx.lib).unwrap();

            // Move system chunk away before retry -> retry fails AND keeps intact AAC.
            let sys_chunk = journal::chunk_path(&dir, CaptureTrack::System, 0);
            std::fs::rename(&sys_chunk, fx.lib.root().join("offline-piece")).unwrap();
            let q = Queue::open(fx.lib.root()).unwrap();
            let lease2 = q.claim(&fx.lib, &job_id, &fx.probe).unwrap().unwrap();
            let retry_err = run(
                &fx.env(),
                &mut models(),
                &lease2,
                &input,
                false,
                real_enc,
                &NoQuery,
            )
            .unwrap_err();
            assert_eq!(retry_err.code(), "io");
            assert_eq!(
                std::fs::read(&priv_file).unwrap(),
                expected_bytes,
                "intact private AAC must survive failed retry when source chunk is missing"
            );
            let activity =
                broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
            assert!(
                activity
                    .cleanup_details
                    .get("recording-recovery")
                    .is_some_and(|d| d.text.contains(&priv_dir.display().to_string())),
                "Activity must warn about preserved private copy"
            );
            lease2.fail(&fx.lib, retry_err.to_string()).unwrap();
            lease2.release(&fx.lib).unwrap();

            // Terminal failure cleanup (`clean_job_dir`) must NOT delete it merely
            // because we have ownership proof.
            let job = q.get(&job_id).unwrap();
            let clean =
                broscribe_core::queue::clean_job_dir(&job, &q.job_dir(&job_id), true).unwrap();
            assert!(!clean.removed_dir);
            assert_eq!(std::fs::read(&priv_file).unwrap(), expected_bytes);

            // Explicit user-authorized discard cleans the proven intact private AAC.
            broscribe_core::lifecycle::write_discard_intent(&journal_root(&fx), &input.session_id)
                .unwrap();
            let discard = broscribe_core::lifecycle::discard_session(
                &fx.lib,
                &fx.probe,
                &broscribe_core::lifecycle::DeleteOptions {
                    journal_root: journal_root(&fx),
                    cache_dir: None,
                },
                &input.session_id,
                broscribe_core::lifecycle::CaptureOwnership::NoneRunning,
            )
            .unwrap();
            assert!(discard.complete, "{discard:?}");
            assert!(!priv_file.exists() && !priv_dir.exists());
        }

        // 2. Altered source chunk (`UnverifiedChunk`) after post-encode crash:
        //    even if the remaining chunks publish a partial meeting, the intact
        //    private copy from before corruption MUST stay preserved and reported.
        {
            let (fx, dir) = make_fx();
            let input = final_input(&dir);
            let lease1 = claim(&fx, &input, false);
            let job_id = lease1.id().clone();
            let err = run(
                &fx.env(),
                &mut models(),
                &lease1,
                &input,
                false,
                &FailAfterEncode(real_enc),
                &NoQuery,
            )
            .unwrap_err();
            let priv_dir = std::fs::read_dir(lease1.job_dir())
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .find(|p| {
                    p.is_dir()
                        && p.file_name().is_some_and(|n| {
                            n.to_string_lossy()
                                .starts_with(cleanup::JobArtifact::PRIVATE_OUTPUT_PREFIX)
                        })
                })
                .expect("private dir left by crash");
            let priv_file = std::fs::read_dir(&priv_dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .path();
            let expected_bytes = std::fs::read(&priv_file).unwrap();
            lease1.fail(&fx.lib, err.to_string()).unwrap();
            lease1.release(&fx.lib).unwrap();

            // Corrupt one sealed system chunk in place so it is skipped as `UnverifiedChunk`.
            let sys_chunk = journal::chunk_path(&dir, CaptureTrack::System, 0);
            let mut bytes = std::fs::read(&sys_chunk).unwrap();
            bytes[0] ^= 0xff;
            std::fs::write(&sys_chunk, &bytes).unwrap();

            let q = Queue::open(fx.lib.root()).unwrap();
            let lease2 = q.claim(&fx.lib, &job_id, &fx.probe).unwrap().unwrap();
            let _saved = run(
                &fx.env(),
                &mut models(),
                &lease2,
                &input,
                false,
                real_enc,
                &NoQuery,
            )
            .unwrap();
            lease2.release(&fx.lib).unwrap();
            assert_eq!(
                std::fs::read(&priv_file).unwrap(),
                expected_bytes,
                "intact private AAC must stay preserved when source had an altered chunk"
            );
            let activity =
                broscribe_core::activity::snapshot(&fx.lib, &fx.probe, schema::now()).unwrap();
            assert!(
                activity
                    .cleanup_details
                    .get("recording-recovery")
                    .is_some_and(|d| d.text.contains(&priv_dir.display().to_string())),
                "Activity must warn about preserved private copy after altered chunk"
            );
        }

        // 3. Normal adoption must confront publication proof (FileIdentity +
        //    Mark::FullFile) and refuse + preserve a same-bytes replacement.
        {
            let (fx, dir) = make_fx();
            let input = final_input(&dir);
            let lease = claim(&fx, &input, false);
            let res = run(
                &fx.env(),
                &mut models(),
                &lease,
                &input,
                false,
                &ReplaceAfterEncode(real_enc),
                &NoQuery,
            );
            assert!(res.is_err(), "replaced output must not be adopted");
            let surviving = std::fs::read_dir(lease.job_dir())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.path().is_dir()
                        && e.file_name()
                            .to_string_lossy()
                            .starts_with(cleanup::JobArtifact::PRIVATE_OUTPUT_PREFIX)
                        && std::fs::read_dir(e.path()).unwrap().next().is_some()
                })
                .count();
            assert_eq!(surviving, 1, "replaced file must remain intact in place");
        }
    }

    #[test]
    fn record_double_interruption_orphan_temp_sweep_and_idempotent_save() {
        const RATE: usize = 16_000;
        const FRAMES: usize = 51_200;
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let mut w = writer(&fx);
        for track in CaptureTrack::ALL {
            w.append(track, 0, &distinct_track_tone(track.index(), RATE, FRAMES))
                .unwrap();
        }
        let dir = w.dir().to_owned();
        w.finish(3_200_000_000, "user").unwrap();
        let input = final_input(&dir);
        let encoder = FakeEncoder::default();

        // Interruption 1: crash BEFORE publishing meeting.json (audio moved to unpublished folder).
        let lease1 = claim(&fx, &input, false);
        let job_id = lease1.id().clone();
        let job_dir = lease1.job_dir();
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordAfterRename));
        let err1 = run(
            &fx.env(),
            &mut models(),
            &lease1,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        assert!(err1.to_string().contains("RecordAfterRename"), "{err1}");
        assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
        assert!(dir.exists());
        let chosen = std::fs::read_to_string(job_dir.join(MEETING_ID_FILE)).unwrap();
        let unpublished = fx.lib.list_meeting_folders().unwrap();
        assert_eq!(unpublished.len(), 1);
        lease1.fail(&fx.lib, err1.to_string()).unwrap();
        lease1.release(&fx.lib).unwrap();

        // Plant aged dead-PID atomic temps in the unpublished meeting folder, journal
        // session folder and job folder, plus fresh temps that must stay.
        let age_old = |path: &std::path::Path| {
            let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old)
                .unwrap();
        };
        let mut orphans = Vec::new();
        let mut fresh_temps = Vec::new();
        for target_dir in [&unpublished[0], &dir, &job_dir] {
            let orphan = target_dir.join(".session.json.tmp-999-0000abcd");
            let fresh = target_dir.join(".session.json.tmp-998-0000abcd");
            std::fs::write(&orphan, b"{").unwrap();
            std::fs::write(&fresh, b"{").unwrap();
            age_old(&orphan);
            orphans.push(orphan);
            fresh_temps.push(fresh);
        }
        let diag = broscribe_core::lifecycle::diagnose(&fx.lib, fx._tmp.path(), &fx.probe).unwrap();
        assert_eq!(diag.orphan_temp_files, orphans.len());
        assert_eq!(
            broscribe_core::lifecycle::sweep_orphan_temps(&fx.lib, fx._tmp.path(), &fx.probe)
                .unwrap(),
            orphans.len()
        );
        for p in &orphans {
            assert!(
                !p.exists(),
                "aged dead-writer temp should be swept: {}",
                p.display()
            );
        }
        for p in &fresh_temps {
            assert!(p.exists(), "recent temp must remain: {}", p.display());
        }
        // Remove the fresh temp from the journal folder before final save so journal
        // cleanup has zero unlisted entries.
        std::fs::remove_file(&fresh_temps[1]).unwrap();
        assert!(dir.join(journal::MANIFEST_FILE).is_file());

        // Interruption 2: retry publishes meeting.json/md, then crashes BEFORE indexing.
        let q = Queue::open(fx.lib.root()).unwrap();
        let lease2 = q.claim(&fx.lib, &job_id, &fx.probe).unwrap().unwrap();
        crate::batch::FAIL_AT.set(Some(crate::batch::FailPoint::RecordBeforeIndex));
        let err2 = run(
            &fx.env(),
            &mut models(),
            &lease2,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap_err();
        assert!(err2.to_string().contains("RecordBeforeIndex"), "{err2}");
        lease2.fail(&fx.lib, err2.to_string()).unwrap();
        lease2.release(&fx.lib).unwrap();
        assert_eq!(fx.lib.list_meeting_ids().unwrap().len(), 1);
        assert!(
            dir.exists(),
            "journal stays until index & verification complete"
        );

        // Attempt 3: idempotent finish -> one meeting, same ID, healthy index, retired journal.
        let lease3 = q.claim(&fx.lib, &job_id, &fx.probe).unwrap().unwrap();
        let saved = run(
            &fx.env(),
            &mut models(),
            &lease3,
            &input,
            false,
            &encoder,
            &NoQuery,
        )
        .unwrap();
        lease3.release(&fx.lib).unwrap();
        assert_eq!(saved.as_str(), chosen.trim());
        assert_eq!(
            fx.lib.list_meeting_ids().unwrap(),
            std::slice::from_ref(&saved)
        );
        assert_eq!(meeting_folders(fx.lib.root()).len(), 1);
        assert!(
            !dir.exists(),
            "journal cleanly removed after swept orphan temp"
        );
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
        let audio = fx
            .lib
            .meeting_dir(&saved)
            .unwrap()
            .join(fx.lib.load_meeting(&saved).unwrap().recording.unwrap().path);
        verify_two_separate_tracks(&fx.chain, &audio, FRAMES);
    }

    #[test]
    fn record_post_save_and_post_discard_retention_multi_library_and_index_rebuild() {
        const RATE: usize = 16_000;
        const FRAMES: usize = 32_000;
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let encoder = FakeEncoder::default();

        // Sibling Library B must remain completely isolated across every operation on Library A.
        let lib_b = Library::open(fx._tmp.path().join("lib-b")).unwrap();
        let mut b_meeting = Meeting::new(
            lib_b.new_meeting_id().unwrap(),
            Source::Recording,
            schema::now(),
        );
        b_meeting.title = Some("Library B Sentinel".into());
        b_meeting.processing.status = ProcessingStatus::Done;
        lib_b
            .write(|tx| {
                let dir = tx.create_meeting_dir(&b_meeting)?;
                std::fs::write(dir.join("audio.m4a"), b"library-b-audio")
                    .map_err(|e| Error::io_at(&dir, e))?;
                tx.save_meeting(&b_meeting)?;
                Index::open(tx.root())?.upsert_meeting(tx, &b_meeting)?;
                Ok(())
            })
            .unwrap();
        let b_audio = lib_b.meeting_dir(&b_meeting.id).unwrap().join("audio.m4a");

        // Helper to record and finalize a named session into Library A.
        let save_session = |fx: &Fixture, sid: &str, note_text: &str| -> MeetingId {
            let jroot = journal_root(fx);
            let mut w = JournalWriter::create(
                &jroot,
                sid,
                SessionMeta {
                    library_root: Some(fx.lib.root().canonicalize().unwrap()),
                    setup: Some("headphones".into()),
                    language: Some("en".into()),
                    ..Default::default()
                },
                2.0,
                std::process::id(),
            )
            .unwrap();
            broscribe_core::ledger::Store::journal(&jroot, fx.lib.root())
                .record(
                    &broscribe_core::ledger::Owner::Session(sid.into()),
                    w.dir(),
                    broscribe_core::ledger::Kind::Journal,
                )
                .unwrap();
            for track in CaptureTrack::ALL {
                w.begin_segment(track, 0, None, RATE as u32, 0).unwrap();
                w.append(track, 0, &distinct_track_tone(track.index(), RATE, FRAMES))
                    .unwrap();
            }
            w.bookmark(500_000_000, Some("Synthetic mark".to_owned()))
                .unwrap();
            w.note(1_000_000_000, note_text).unwrap();
            let dir = w.dir().to_owned();
            w.finish(2_000_000_000, "user").unwrap();
            let input = RecordInput {
                session_id: sid.into(),
                journal_dir: dir,
                cutoff: None,
                partial_rescue: None,
            };
            let lease = claim(fx, &input, false);
            let id = run(
                &fx.env(),
                &mut models(),
                &lease,
                &input,
                false,
                &encoder,
                &NoQuery,
            )
            .unwrap();
            lease.release(&fx.lib).unwrap();
            id
        };

        // 1. Save m1 (KeepForever -> Keep override -> DeleteImmediately) and m2 (DeleteAfterDays).
        let m1 = save_session(&fx, "sess-m1", "Alpha milestone decision");
        let m2 = save_session(&fx, "sess-m2", "Beta schedule review");
        fx.lib
            .write(|tx| {
                let mut m = tx.library().load_meeting(&m1)?;
                m.add_tag("reliability");
                tx.save_meeting(&m)?;
                Index::open(tx.root())?.upsert_meeting(tx, &m)?;
                Ok(())
            })
            .unwrap();
        let m1_audio = fx
            .lib
            .meeting_dir(&m1)
            .unwrap()
            .join(fx.lib.load_meeting(&m1).unwrap().recording.unwrap().path);
        let m2_audio = fx
            .lib
            .meeting_dir(&m2)
            .unwrap()
            .join(fx.lib.load_meeting(&m2).unwrap().recording.unwrap().path);

        // KeepForever preserves audio.
        let mut cfg = fx.config.clone();
        cfg.retention = broscribe_core::config::Retention::KeepForever;
        let r_keep = crate::retention::apply(
            &fx.lib,
            &cfg,
            &fx.probe,
            &crate::retention::RetentionOptions {
                journal_root: Some(journal_root(&fx)),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(r_keep.deleted.is_empty());
        assert!(m1_audio.is_file() && m2_audio.is_file());

        // Per-meeting Keep override protects m1 under DeleteImmediately.
        fx.lib
            .write(|tx| {
                let mut m = tx.library().load_meeting(&m1)?;
                m.recording.as_mut().unwrap().retention_override =
                    Some(broscribe_core::schema::RetentionOverride::Keep);
                tx.save_meeting(&m)?;
                Index::open(tx.root())?.upsert_meeting(tx, &m)?;
                Ok(())
            })
            .unwrap();
        cfg.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let r_override = crate::retention::apply(
            &fx.lib,
            &cfg,
            &fx.probe,
            &crate::retention::RetentionOptions {
                meetings: Some(vec![m1.clone()]),
                journal_root: Some(journal_root(&fx)),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(r_override.deleted.is_empty());
        assert!(
            m1_audio.is_file(),
            "per-meeting Keep override must protect audio"
        );

        // Clearing override lets DeleteImmediately delete m1's audio while preserving metadata/notes.
        fx.lib
            .write(|tx| {
                let mut m = tx.library().load_meeting(&m1)?;
                m.recording.as_mut().unwrap().retention_override = None;
                tx.save_meeting(&m)?;
                Index::open(tx.root())?.upsert_meeting(tx, &m)?;
                Ok(())
            })
            .unwrap();
        let r_imm = crate::retention::apply(
            &fx.lib,
            &cfg,
            &fx.probe,
            &crate::retention::RetentionOptions {
                meetings: Some(vec![m1.clone()]),
                journal_root: Some(journal_root(&fx)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r_imm.deleted.len(), 1);
        assert!(!m1_audio.exists());
        assert_eq!(
            fx.lib.load_meeting(&m1).unwrap().recording.unwrap().state,
            broscribe_core::schema::RecordingState::Deleted
        );

        // DeleteAfterDays(7): kept at +3 days, deleted at +8 days.
        cfg.retention = broscribe_core::config::Retention::DeleteAfterDays { days: 7 };
        let r_early = crate::retention::apply(
            &fx.lib,
            &cfg,
            &fx.probe,
            &crate::retention::RetentionOptions {
                meetings: Some(vec![m2.clone()]),
                journal_root: Some(journal_root(&fx)),
                now: Some(schema::now() + chrono::TimeDelta::days(3)),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(r_early.deleted.is_empty() && m2_audio.is_file());
        let r_due = crate::retention::apply(
            &fx.lib,
            &cfg,
            &fx.probe,
            &crate::retention::RetentionOptions {
                meetings: Some(vec![m2.clone()]),
                journal_root: Some(journal_root(&fx)),
                now: Some(schema::now() + chrono::TimeDelta::days(8)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(r_due.deleted.len(), 1);
        assert!(!m2_audio.exists());

        // 2. Session s3 discarded with two interruptions -> idempotent completion + post-discard retention.
        let jroot = journal_root(&fx);
        let mut w3 = JournalWriter::create(
            &jroot,
            "sess-discard",
            SessionMeta {
                library_root: Some(fx.lib.root().canonicalize().unwrap()),
                ..Default::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        broscribe_core::ledger::Store::journal(&jroot, fx.lib.root())
            .record(
                &broscribe_core::ledger::Owner::Session("sess-discard".into()),
                w3.dir(),
                broscribe_core::ledger::Kind::Journal,
            )
            .unwrap();
        w3.begin_segment(CaptureTrack::Mic, 0, None, RATE as u32, 0)
            .unwrap();
        w3.append(CaptureTrack::Mic, 0, &[0.2; 4000]).unwrap();
        let s3_dir = w3.dir().to_owned();
        w3.finish(250_000_000, "user").unwrap();
        broscribe_core::lifecycle::write_discard_intent(&jroot, "sess-discard").unwrap();
        let del_opts = broscribe_core::lifecycle::DeleteOptions {
            journal_root: jroot.clone(),
            cache_dir: None,
        };
        // Interruption 1: live capture holds journal -> discard stays incomplete with intent intact.
        let partial = broscribe_core::lifecycle::discard_session(
            &fx.lib,
            &fx.probe,
            &del_opts,
            "sess-discard",
            broscribe_core::lifecycle::CaptureOwnership::Agent { live: true },
        )
        .unwrap();
        assert!(!partial.complete);
        assert!(broscribe_core::lifecycle::has_discard_intent(
            &jroot,
            "sess-discard"
        ));
        // Complete discard once capture ends, then repeat idempotently.
        let done = broscribe_core::lifecycle::discard_session(
            &fx.lib,
            &fx.probe,
            &del_opts,
            "sess-discard",
            broscribe_core::lifecycle::CaptureOwnership::NoneRunning,
        )
        .unwrap();
        assert!(done.complete, "{done:?}");
        assert!(!s3_dir.exists());
        assert!(!broscribe_core::lifecycle::has_discard_intent(
            &jroot,
            "sess-discard"
        ));
        let repeat = broscribe_core::lifecycle::discard_session(
            &fx.lib,
            &fx.probe,
            &del_opts,
            "sess-discard",
            broscribe_core::lifecycle::CaptureOwnership::NoneRunning,
        )
        .unwrap();
        assert!(repeat.complete);
        let post_discard = crate::retention::apply(
            &fx.lib,
            &cfg,
            &fx.probe,
            &crate::retention::RetentionOptions {
                journal_root: Some(jroot),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(post_discard.deleted.is_empty() && post_discard.pending.is_empty());

        // 3. Delete Library A's .index/ completely and rebuild -> meetings, notes, tags & search return.
        let index_dir = fx.lib.root().join(broscribe_core::paths::INDEX_DIR);
        std::fs::remove_dir_all(&index_dir).unwrap();
        assert!(!Index::path(fx.lib.root()).exists());
        let rebuilt = fx.lib.write(|tx| Index::rebuild(tx)).unwrap();
        assert_eq!(rebuilt.meetings, 2);
        assert!(rebuilt.utterances > 0);
        assert!(Index::health(fx.lib.root()).unwrap().is_current());
        let idx = Index::open_readonly(fx.lib.root()).unwrap();
        let mut ids = idx.meeting_ids().unwrap();
        ids.sort();
        let mut expected = vec![m1.clone(), m2.clone()];
        expected.sort();
        assert_eq!(ids, expected);
        let loaded_m1 = fx.lib.load_meeting(&m1).unwrap();
        assert_eq!(loaded_m1.tags, vec!["reliability"]);
        assert_eq!(loaded_m1.bookmarks.len(), 1);
        assert_eq!(loaded_m1.notes.len(), 1);
        assert_eq!(loaded_m1.notes[0].text, "Alpha milestone decision");

        // 4. Library B stayed completely untouched.
        assert_eq!(
            lib_b.list_meeting_ids().unwrap(),
            std::slice::from_ref(&b_meeting.id)
        );
        assert_eq!(std::fs::read(&b_audio).unwrap(), b"library-b-audio");
        assert!(Index::health(lib_b.root()).unwrap().is_current());
    }

    #[test]
    fn confirmed_partial_rescue_preserves_originals_and_upgrades_in_place_on_return() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let lib_root = fx.lib.root().canonicalize().unwrap();
        let jroot = journal_root(&fx);
        let sid = "s-partial-e2e";
        let mut w = JournalWriter::create(
            &jroot,
            sid,
            SessionMeta {
                library_root: Some(lib_root.clone()),
                ..SessionMeta::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        for track in CaptureTrack::ALL {
            w.begin_segment(track, 0, None, 16_000, 0).unwrap();
            w.append(track, 0, &vec![0.15; 32_000]).unwrap();
        }
        w.append(CaptureTrack::Mic, 2_000_000_000, &vec![0.2; 19_200])
            .unwrap();
        w.append(CaptureTrack::System, 2_000_000_000, &vec![0.25; 19_200])
            .unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);

        let sys_open = journal::chunk_path(&dir, CaptureTrack::System, 1);
        let sys_backup = fx._tmp.path().join("sys-open-e2e.bak");
        std::fs::rename(&sys_open, &sys_backup).unwrap();

        let preview = journal::inspect_partial_rescue(&dir, &lib_root).unwrap();
        let partial_input = RecordInput {
            session_id: sid.into(),
            journal_dir: dir.clone(),
            cutoff: None,
            partial_rescue: Some(broscribe_ipc::PartialRescueInput {
                preview_token: preview.preview_token.clone(),
                missing_chunks: preview.missing_chunks.clone(),
            }),
        };

        // Worker refuses if source changed after confirmation.
        let mut stale_input = partial_input.clone();
        stale_input.partial_rescue.as_mut().unwrap().preview_token = "wrong-token".into();
        let stale_lease = claim(&fx, &stale_input, false);
        assert_eq!(
            run(
                &fx.env(),
                &mut models(),
                &stale_lease,
                &stale_input,
                false,
                &FakeEncoder::default(),
                &NoQuery,
            )
            .unwrap_err()
            .code(),
            broscribe_core::confirmation::CHANGED_CODE
        );
        stale_lease.fail_terminal(&fx.lib, "stale").unwrap();
        stale_lease.release(&fx.lib).unwrap();

        // Confirmed partial rescue publishes one two-track meeting with disclosed gap,
        // without leaking preview_token into meeting.md, and leaves journal originals untouched.
        let q = Queue::open(fx.lib.root()).unwrap();
        let job_id = fx
            .lib
            .write(|tx| {
                q.restart_finished(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    sid,
                    serde_json::to_value(&partial_input).unwrap(),
                )
            })
            .unwrap();
        let lease = q.claim(&fx.lib, &job_id, &fx.probe).unwrap().unwrap();
        let id = run(
            &fx.env(),
            &mut models(),
            &lease,
            &partial_input,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        lease.release(&fx.lib).unwrap();

        let partial = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(partial.processing.missing_audio_gaps.len(), 1);
        assert_eq!(partial.tracks.len(), 2);
        let md = std::fs::read_to_string(
            fx.lib
                .meeting_dir(&id)
                .unwrap()
                .join(broscribe_core::paths::MEETING_MD),
        )
        .unwrap();
        assert!(md.contains("## Missing audio"));
        assert!(!md.contains(&preview.preview_token));
        assert!(dir.join(journal::MANIFEST_FILE).is_file());

        // Queue prune and DeleteImmediately retention must preserve originals and partial meeting.
        let pruned = fx
            .lib
            .write(|tx| {
                q.prune(
                    tx,
                    &fx.probe,
                    &broscribe_core::queue::PruneCriteria {
                        done: true,
                        failed: true,
                        min_age: std::time::Duration::ZERO,
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        assert!(pruned.removed.is_empty());
        let mut cfg = fx.config.clone();
        cfg.retention = broscribe_core::config::Retention::DeleteImmediately {
            wait_until_named: false,
        };
        let retained = crate::retention::apply(
            &fx.lib,
            &cfg,
            &fx.probe,
            &crate::retention::RetentionOptions {
                journal_root: Some(jroot.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(retained.deleted.is_empty());
        assert!(dir.join(journal::MANIFEST_FILE).is_file());

        // User edits title & saved notes on the partial meeting.
        fx.lib
            .write(|tx| {
                let mut m = tx.library().load_meeting(&id)?;
                m.title = Some("Edited Partial Title".into());
                m.title_source = Some(schema::TitleSource::User);
                m.notes_body = Some("User notes must survive full upgrade.".into());
                tx.save_meeting(&m)?;
                Ok(())
            })
            .unwrap();

        // Missing chunk returns: normal recovery + full final job upgrades the same meeting in place.
        std::fs::rename(&sys_backup, &sys_open).unwrap();
        let rec = journal::recover_orphans(&jroot, &lib_root).unwrap();
        assert_eq!(rec.recovered.len(), 1);
        let full_input = RecordInput {
            session_id: sid.into(),
            journal_dir: dir.clone(),
            cutoff: None,
            partial_rescue: None,
        };
        let full_job = fx
            .lib
            .write(|tx| {
                q.restart_finished(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    sid,
                    serde_json::to_value(&full_input).unwrap(),
                )
            })
            .unwrap();
        let full_lease = q.claim(&fx.lib, &full_job, &fx.probe).unwrap().unwrap();
        let upgraded_id = run(
            &fx.env(),
            &mut models(),
            &full_lease,
            &full_input,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        full_lease.release(&fx.lib).unwrap();

        assert_eq!(upgraded_id, id);
        assert_eq!(fx.lib.list_meeting_ids().unwrap().len(), 1);
        let upgraded = fx.lib.load_meeting(&id).unwrap();
        assert!(upgraded.processing.missing_audio_gaps.is_empty());
        assert_eq!(upgraded.title.as_deref(), Some("Edited Partial Title"));
        assert_eq!(
            upgraded.notes_body.as_deref(),
            Some("User notes must survive full upgrade.")
        );
        let md_after = std::fs::read_to_string(
            fx.lib
                .meeting_dir(&id)
                .unwrap()
                .join(broscribe_core::paths::MEETING_MD),
        )
        .unwrap();
        assert!(!md_after.contains("## Missing audio"));
    }

    #[test]
    fn progressive_partial_rescue_upgrades_2_to_1_preserves_edits_and_refuses_regression() {
        let mut fx = Fixture::new();
        fx.chain = DecoderChain::new(vec![Box::new(FakeEncodedDecoder)]);
        let lib_root = fx.lib.root().canonicalize().unwrap();
        let jroot = journal_root(&fx);
        let sid = "s-partial-progressive";
        let mut w = JournalWriter::create(
            &jroot,
            sid,
            SessionMeta {
                library_root: Some(lib_root.clone()),
                ..SessionMeta::default()
            },
            2.0,
            std::process::id(),
        )
        .unwrap();
        w.begin_segment(CaptureTrack::Mic, 0, None, 16_000, 0)
            .unwrap();
        w.append(CaptureTrack::Mic, 0, &vec![0.15; 32_000]).unwrap();
        // Leave trailing silence in system chunk 0 so the first system
        // utterance finishes cleanly before the 2.0s gap boundary.
        let mut sys_chunk0 = vec![0.15; 19_200];
        sys_chunk0.extend(std::iter::repeat_n(0.0, 12_800));
        w.begin_segment(CaptureTrack::System, 0, None, 16_000, 0)
            .unwrap();
        w.append(CaptureTrack::System, 0, &sys_chunk0).unwrap();
        w.bookmark(55_000_000, Some("Initial mark".into())).unwrap();
        w.note(60_000_000, "Initial note").unwrap();
        w.append(CaptureTrack::Mic, 2_000_000_000, &vec![0.2; 19_200])
            .unwrap();
        w.append(CaptureTrack::System, 2_000_000_000, &vec![0.25; 19_200])
            .unwrap();
        let dir = w.dir().to_owned();
        std::mem::forget(w);

        let mic_open = journal::chunk_path(&dir, CaptureTrack::Mic, 1);
        let sys_open = journal::chunk_path(&dir, CaptureTrack::System, 1);
        let mic_bak = fx._tmp.path().join("mic-open-prog.bak");
        let sys_bak = fx._tmp.path().join("sys-open-prog.bak");
        std::fs::rename(&mic_open, &mic_bak).unwrap();
        std::fs::rename(&sys_open, &sys_bak).unwrap();

        // 1. Save 2-gap partial rescue (2.0s).
        let p2 = journal::inspect_partial_rescue(&dir, &lib_root).unwrap();
        assert_eq!(p2.missing_chunks.len(), 2);
        let in2 = RecordInput {
            session_id: sid.into(),
            journal_dir: dir.clone(),
            cutoff: None,
            partial_rescue: Some(broscribe_ipc::PartialRescueInput {
                preview_token: p2.preview_token.clone(),
                missing_chunks: p2.missing_chunks.clone(),
            }),
        };
        let lease2 = claim(&fx, &in2, false);
        let id = run(
            &fx.env(),
            &mut crate::testutil::models(),
            &lease2,
            &in2,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        lease2.release(&fx.lib).unwrap();

        // User edits title, notes_body, deletes the bookmark, and corrects a system segment.
        let before = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(before.processing.missing_audio_gaps.len(), 2);
        assert_eq!(before.bookmarks.len(), 1);
        let sys_seg = before
            .segments
            .iter()
            .find(|s| s.track == "system" && !s.text.trim().is_empty())
            .expect("system segment");
        let orig_sys_text = sys_seg.text.clone();
        const EDITED_LINE: &str = "Confirmed timeline for phase two.";
        fx.lib
            .write(|tx| {
                let mut index = Index::open(tx.root())?;
                let mut m = tx.library().load_meeting(&id)?;
                m.title = Some("Progressive Partial Title".into());
                m.title_source = Some(schema::TitleSource::User);
                m.notes_body = Some("Saved partial notes.".into());
                tx.save_meeting(&m)?;
                index.upsert_meeting(tx, &m)?;
                ops::edit_bookmark(tx, &mut index, &id, &before.bookmarks[0], true, None)?;
                ops::edit_transcript_text(
                    tx,
                    &mut index,
                    &id,
                    &[ops::SegmentTextEdit {
                        fingerprint: ops::segment_fingerprint(sys_seg),
                        text: EDITED_LINE.into(),
                    }],
                    None,
                    None,
                )?;
                Ok(())
            })
            .unwrap();

        // 2. Restore mic tail (2 gaps -> 1 gap): progressive partial upgrade in place on same ID.
        std::fs::rename(&mic_bak, &mic_open).unwrap();
        let p1 = journal::inspect_partial_rescue(&dir, &lib_root).unwrap();
        assert_eq!(p1.missing_chunks.len(), 1);
        assert_ne!(p1.preview_token, p2.preview_token);
        let in1 = RecordInput {
            session_id: sid.into(),
            journal_dir: dir.clone(),
            cutoff: None,
            partial_rescue: Some(broscribe_ipc::PartialRescueInput {
                preview_token: p1.preview_token.clone(),
                missing_chunks: p1.missing_chunks.clone(),
            }),
        };
        let q = Queue::open(fx.lib.root()).unwrap();
        let j1 = fx
            .lib
            .write(|tx| {
                q.restart_finished(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    sid,
                    serde_json::to_value(&in1).unwrap(),
                )
            })
            .unwrap();
        let lease1 = q.claim(&fx.lib, &j1, &fx.probe).unwrap().unwrap();
        let id1 = run(
            &fx.env(),
            &mut crate::testutil::models(),
            &lease1,
            &in1,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        lease1.release(&fx.lib).unwrap();
        assert_eq!(id1, id);
        assert_eq!(fx.lib.list_meeting_ids().unwrap().len(), 1);

        let mid = fx.lib.load_meeting(&id).unwrap();
        assert_eq!(mid.processing.missing_audio_gaps.len(), 1);
        assert_eq!(
            mid.processing.partial_rescue_token.as_deref(),
            Some(p1.preview_token.as_str())
        );
        assert!((mid.duration_s - 3.2).abs() < 0.05);
        assert_eq!(mid.title.as_deref(), Some("Progressive Partial Title"));
        assert_eq!(mid.notes_body.as_deref(), Some("Saved partial notes."));
        assert!(
            mid.bookmarks.is_empty(),
            "deleted bookmark must stay deleted after partial upgrade"
        );
        let carried = mid
            .segments
            .iter()
            .find(|s| s.track == "system" && s.text == EDITED_LINE)
            .expect("unambiguous system text edit must carry across 2->1 upgrade");
        assert_eq!(
            carried.original_text.as_deref(),
            Some(orig_sys_text.as_str())
        );

        // 3. Regression (mic goes missing again -> 2 gaps) is refused without mutating meeting.
        let mdir = fx.lib.meeting_dir(&id).unwrap();
        let snap_json = std::fs::read(mdir.join(broscribe_core::paths::MEETING_JSON)).unwrap();
        let snap_md = std::fs::read(mdir.join(broscribe_core::paths::MEETING_MD)).unwrap();
        let snap_audio = std::fs::read(mdir.join(&mid.recording.as_ref().unwrap().path)).unwrap();
        std::fs::rename(&mic_open, &mic_bak).unwrap();
        let p_reg = journal::inspect_partial_rescue(&dir, &lib_root).unwrap();
        let in_reg = RecordInput {
            session_id: sid.into(),
            journal_dir: dir.clone(),
            cutoff: None,
            partial_rescue: Some(broscribe_ipc::PartialRescueInput {
                preview_token: p_reg.preview_token,
                missing_chunks: p_reg.missing_chunks,
            }),
        };
        let j_reg = fx
            .lib
            .write(|tx| {
                q.restart_finished(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    sid,
                    serde_json::to_value(&in_reg).unwrap(),
                )
            })
            .unwrap();
        let lease_reg = q.claim(&fx.lib, &j_reg, &fx.probe).unwrap().unwrap();
        let reg_err = run(
            &fx.env(),
            &mut crate::testutil::models(),
            &lease_reg,
            &in_reg,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap_err();
        assert_eq!(
            reg_err.code(),
            broscribe_ipc::recording_words::PARTIAL_RESCUE_REGRESSION
        );
        lease_reg
            .fail_terminal(&fx.lib, reg_err.to_string())
            .unwrap();
        lease_reg.release(&fx.lib).unwrap();
        assert_eq!(
            std::fs::read(mdir.join(broscribe_core::paths::MEETING_JSON)).unwrap(),
            snap_json
        );
        assert_eq!(
            std::fs::read(mdir.join(broscribe_core::paths::MEETING_MD)).unwrap(),
            snap_md
        );
        assert_eq!(
            std::fs::read(mdir.join(&mid.recording.as_ref().unwrap().path)).unwrap(),
            snap_audio
        );

        // 4. Restoring both tails keeps the completed system utterance intact
        // across full upgrade (including original_text so Restore original still
        // works afterwards) while preserving all saved edits.
        std::fs::rename(&mic_bak, &mic_open).unwrap();
        std::fs::rename(&sys_bak, &sys_open).unwrap();
        assert_eq!(
            journal::recover_orphans(&jroot, &lib_root)
                .unwrap()
                .recovered
                .len(),
            1
        );
        let in_full = RecordInput {
            session_id: sid.into(),
            journal_dir: dir.clone(),
            cutoff: None,
            partial_rescue: None,
        };
        let j_full = fx
            .lib
            .write(|tx| {
                q.restart_finished(
                    tx,
                    broscribe_core::queue::RECORD_FINAL_KIND,
                    sid,
                    serde_json::to_value(&in_full).unwrap(),
                )
            })
            .unwrap();
        let lease_full = q.claim(&fx.lib, &j_full, &fx.probe).unwrap().unwrap();
        let full_id = run(
            &fx.env(),
            &mut crate::testutil::models(),
            &lease_full,
            &in_full,
            false,
            &FakeEncoder::default(),
            &NoQuery,
        )
        .unwrap();
        lease_full.release(&fx.lib).unwrap();
        assert_eq!(full_id, id);
        let full = fx.lib.load_meeting(&id).unwrap();
        assert!(full.processing.missing_audio_gaps.is_empty());
        assert!(full.processing.partial_rescue_token.is_none());
        assert!(full.bookmarks.is_empty());
        assert_eq!(full.title.as_deref(), Some("Progressive Partial Title"));
        assert_eq!(full.notes_body.as_deref(), Some("Saved partial notes."));
        let full_edited = full
            .segments
            .iter()
            .find(|s| s.track == "system" && s.text == EDITED_LINE)
            .expect("unambiguous system edit must survive full upgrade too");
        assert_eq!(
            full_edited.original_text.as_deref(),
            Some(orig_sys_text.as_str())
        );
        // Restore original still works after full upgrade.
        let edited_fp = ops::segment_fingerprint(full_edited);
        fx.lib
            .write(|tx| {
                let mut index = Index::open(tx.root())?;
                ops::restore_transcript_text(tx, &mut index, &id, &[edited_fp], None, None)?;
                Ok(())
            })
            .unwrap();
        let restored = fx.lib.load_meeting(&id).unwrap();
        assert!(restored.segments.iter().all(|s| s.original_text.is_none()));
        assert!(
            restored
                .segments
                .iter()
                .any(|s| s.track == "system" && s.text == orig_sys_text)
        );
    }

    #[test]
    fn manual_utterance_people_validation_enforces_1_to_1_without_blocking_live_or_auto() {
        use broscribe_core::PersonId;
        use broscribe_core::schema::{Assignment, Segment, Speaker, UtterancePerson, Word};

        let p1 = PersonId::parse("p-000001").unwrap();
        let p2 = PersonId::parse("p-000002").unwrap();
        let started = schema::now();
        let mk_seg =
            |id, track: &str, start, end, text: &str, original_text: Option<&str>| Segment {
                id,
                track: track.into(),
                speaker: Some(SpeakerId::new(1).unwrap()),
                start,
                end,
                text: text.into(),
                original_text: original_text.map(str::to_owned),
                words: vec![Word {
                    text: text.into(),
                    start,
                    end,
                }],
                speech_overlap: Vec::new(),
            };
        let mk_up = |seg: &Segment, person: &PersonId, live: Option<u64>| {
            let fp = ops::segment_fingerprint(seg);
            UtterancePerson {
                track: fp.track,
                start: fp.start,
                end: fp.end,
                text_sha256: fp.text_sha256,
                person_id: person.clone(),
                at: started,
                live_decision: live,
            }
        };
        let mk_meeting = |segs: Vec<Segment>, ups: Vec<UtterancePerson>| {
            let mut m = Meeting::new(
                MeetingId::parse("m-000001").unwrap(),
                Source::Recording,
                started,
            );
            m.segments = segs;
            m.utterance_people = ups;
            m
        };

        // 1. Stable manual attribution without original_text carries without realigning words.
        let old_seg = mk_seg(0, "system", 0.0, 1.92, "alpha beta", None);
        let old = mk_meeting(vec![old_seg.clone()], vec![mk_up(&old_seg, &p1, None)]);
        let mut new_stable = mk_meeting(
            vec![mk_seg(0, "system", 0.0, 1.94, "alpha beta", None)],
            vec![],
        );
        let orig_words = new_stable.segments[0].words.clone();
        let plan = plan_manual_transcript_edits(&old, &new_stable).unwrap();
        assert!(plan.text_edits.is_empty());
        assert_eq!(plan.utterance_people, vec![(0, 0)]);
        apply_manual_transcript_edits(&old, &mut new_stable, &plan);
        assert_eq!(new_stable.segments[0].words, orig_words);
        assert!(new_stable.segments[0].original_text.is_none());
        assert_eq!(new_stable.utterance_people.len(), 1);
        assert_eq!(new_stable.utterance_people[0].person_id, p1);
        assert_eq!(new_stable.utterance_people[0].end, 1.94);

        // 2. Split or >50ms end drift on manual attribution without original_text is refused.
        let split_new = mk_meeting(
            vec![
                mk_seg(0, "system", 0.0, 0.91, "alpha beta", None),
                mk_seg(1, "system", 2.15, 3.16, "alpha beta", None),
            ],
            vec![],
        );
        assert_eq!(
            plan_manual_transcript_edits(&old, &split_new)
                .err()
                .unwrap()
                .code(),
            broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS
        );
        let drifted_new = mk_meeting(
            vec![mk_seg(0, "system", 0.0, 3.072, "alpha beta", None)],
            vec![],
        );
        assert_eq!(
            plan_manual_transcript_edits(&old, &drifted_new)
                .err()
                .unwrap()
                .code(),
            broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS
        );

        // 3. Combined manual text edit + manual person attribution carries both 1-to-1.
        let combo_seg = mk_seg(0, "system", 0.0, 1.92, "edited line", Some("alpha beta"));
        let combo_old = mk_meeting(vec![combo_seg.clone()], vec![mk_up(&combo_seg, &p1, None)]);
        let mut combo_new = mk_meeting(
            vec![mk_seg(0, "system", 0.0, 1.92, "alpha beta", None)],
            vec![],
        );
        let combo_plan = plan_manual_transcript_edits(&combo_old, &combo_new).unwrap();
        apply_manual_transcript_edits(&combo_old, &mut combo_new, &combo_plan);
        assert_eq!(combo_new.segments[0].text, "edited line");
        assert_eq!(
            combo_new.segments[0].original_text.as_deref(),
            Some("alpha beta")
        );
        assert_eq!(combo_new.utterance_people.len(), 1);
        assert_eq!(
            combo_new.utterance_people[0].text_sha256,
            ops::segment_fingerprint(&combo_new.segments[0]).text_sha256
        );

        // 4. Two manual attributions collapsing onto one segment collide and are refused.
        let s_a = mk_seg(0, "system", 0.0, 1.0, "alpha", None);
        let s_b = mk_seg(1, "system", 0.04, 1.04, "alpha", None);
        let collide_old = mk_meeting(
            vec![s_a.clone(), s_b.clone()],
            vec![mk_up(&s_a, &p1, None), mk_up(&s_b, &p2, None)],
        );
        let collide_new = mk_meeting(vec![mk_seg(0, "system", 0.02, 1.02, "alpha", None)], vec![]);
        assert_eq!(
            plan_manual_transcript_edits(&collide_old, &collide_new)
                .err()
                .unwrap()
                .code(),
            broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS
        );

        // 5. Live-decision entries and automatic speaker assignments never block segmentation changes.
        let mut auto_old = mk_meeting(vec![old_seg.clone()], vec![mk_up(&old_seg, &p1, Some(1))]);
        let mut sp = Speaker::new(SpeakerId::new(1).unwrap(), "system");
        sp.assignment = Assignment::Auto;
        sp.person_id = Some(p1);
        auto_old.speakers.push(sp);
        let auto_plan = plan_manual_transcript_edits(&auto_old, &split_new).unwrap();
        assert!(auto_plan.text_edits.is_empty());
        assert!(auto_plan.utterance_people.is_empty());
    }

    #[test]
    fn round4_partial_upgrade_plan_guards_fingerprint_collisions_splits_groups_and_generated_content()
     {
        use broscribe_core::schema::{
            Action, ActionStatus, Enrichment, GroupOrigin, Segment, Speaker, SpeakerGroup,
            StatusSource, TranscriptTranslation, UtterancePerson,
        };
        let p1 = broscribe_core::PersonId::parse("p-a1a1a1").unwrap();
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let s3 = SpeakerId::new(3).unwrap();
        let mk_seg = |id, sp, start, end, text: &str, orig: Option<&str>| Segment {
            id,
            track: "system".into(),
            speaker: sp,
            start,
            end,
            text: text.into(),
            original_text: orig.map(str::to_owned),
            words: Vec::new(),
            speech_overlap: Vec::new(),
        };
        let mk_sp = |id| Speaker::new(id, "system");
        let base = |segs: Vec<Segment>, sps: Vec<Speaker>| {
            let mut m = Meeting::new(
                MeetingId::parse("m-a00001").unwrap(),
                Source::Recording,
                schema::now(),
            );
            m.segments = segs;
            m.speakers = sps;
            m
        };

        // 1. Resulting fingerprint collision: "four" edited to "for" collides with unedited "for".
        let edited_seg = mk_seg(0, Some(s1), 0.0, 1.0, "for", Some("four"));
        let mut old_col = base(vec![edited_seg.clone()], vec![mk_sp(s1)]);
        let fp = ops::segment_fingerprint(&edited_seg);
        old_col.utterance_people.push(UtterancePerson {
            track: fp.track,
            start: fp.start,
            end: fp.end,
            text_sha256: fp.text_sha256,
            person_id: p1.clone(),
            at: schema::now(),
            live_decision: None,
        });
        let new_col = base(
            vec![
                mk_seg(0, Some(s1), 0.0, 1.0, "four", None),
                mk_seg(1, Some(s1), 0.0, 1.0, "for", None),
            ],
            vec![mk_sp(s1)],
        );
        assert_eq!(
            plan_partial_upgrade(&old_col, &new_col)
                .err()
                .unwrap()
                .code(),
            broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS
        );

        // 2. Structural split/merge flag or saved translations refuse conservatively.
        let mut old_struct = base(
            vec![mk_seg(0, Some(s1), 0.0, 2.0, "hello", None)],
            vec![mk_sp(s1)],
        );
        let new_same = old_struct.clone();
        old_struct.processing.transcript_structure_edited = true;
        assert_eq!(
            plan_partial_upgrade(&old_struct, &new_same)
                .err()
                .unwrap()
                .code(),
            broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS
        );
        old_struct.processing.transcript_structure_edited = false;
        old_struct.translations.insert(
            "pt".into(),
            TranscriptTranslation {
                target_lang: "pt".into(),
                provider: "fake".into(),
                destination: None,
                model: None,
                translated_at: schema::now(),
                source_fingerprint: "fp".into(),
                segments: Vec::new(),
            },
        );
        assert_eq!(
            plan_partial_upgrade(&old_struct, &new_same)
                .err()
                .unwrap()
                .code(),
            broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS
        );

        // 3. Confirmed speaker + User group + enrichment with Done action:
        //    clean 1:1 renumbering carries & marks stale; speaker split refuses.
        let mut sp1 = mk_sp(s1);
        sp1.assignment = Assignment::Confirmed;
        sp1.person_id = Some(p1.clone());
        let sp2 = mk_sp(s2);
        let mut old_rich = base(
            vec![
                mk_seg(0, Some(s1), 0.0, 2.0, "a", None),
                mk_seg(1, Some(s2), 2.5, 4.5, "b", None),
            ],
            vec![sp1, sp2],
        );
        old_rich
            .speaker_groups
            .push(SpeakerGroup::new(s1, [s2], GroupOrigin::User));
        old_rich.enrichment = Some(Enrichment {
            sources: Default::default(),
            provider: "fake".into(),
            model: None,
            requested_model: None,
            model_reported: false,
            created_at: schema::now(),
            stale: false,
            revision: "rev1".into(),
            attribution_revision: String::new(),
            line_people: Default::default(),
            summary: "{{S1}} agreed.".into(),
            topics: Vec::new(),
            keywords: Vec::new(),
            tags: Vec::new(),
            decisions: Vec::new(),
            actions: vec![Action {
                id: "act1".into(),
                text: "Ship fix".into(),
                owner_speaker: Some(s1),
                owner_name: None,
                original_owner: None,
                due_user_set: false,
                due: None,
                at_s: 0.5,
                status: ActionStatus::Done,
                status_source: StatusSource::User,
                status_updated_at: Some(schema::now()),
                stale: false,
            }],
            instructions: None,
            template_id: None,
            template_name: None,
        });
        // Renumbered 1:1 (s1 -> s2, s2 -> s3): succeeds, remaps refs, marks stale, preserves Done.
        let new_renum = base(
            vec![
                mk_seg(0, Some(s2), 0.0, 2.0, "a", None),
                mk_seg(1, Some(s3), 2.5, 4.5, "b", None),
            ],
            vec![mk_sp(s2), mk_sp(s3)],
        );
        let planned = plan_partial_upgrade(&old_rich, &new_renum).unwrap();
        assert_eq!(planned.speaker_map.get(&s1), Some(&s2));
        assert_eq!(planned.user_groups.len(), 1);
        assert_eq!(planned.user_groups[0].kept, s2);
        assert_eq!(planned.user_groups[0].members, vec![s3]);
        let enr = planned.enrichment.as_ref().unwrap();
        assert!(enr.stale);
        assert_eq!(enr.summary, "{{S2}} agreed.");
        assert_eq!(enr.actions[0].owner_speaker, Some(s2));
        assert_eq!(enr.actions[0].status, ActionStatus::Done);

        // Split s1 across s1 + s3: refused before any write.
        let new_split = base(
            vec![
                mk_seg(0, Some(s1), 0.0, 1.0, "a", None),
                mk_seg(1, Some(s3), 1.0, 2.0, "a2", None),
                mk_seg(2, Some(s2), 2.5, 4.5, "b", None),
            ],
            vec![mk_sp(s1), mk_sp(s2), mk_sp(s3)],
        );
        assert_eq!(
            plan_partial_upgrade(&old_rich, &new_split)
                .err()
                .unwrap()
                .code(),
            broscribe_ipc::recording_words::RECORDING_UPGRADE_EDITS_AMBIGUOUS
        );

        // 4. Per-chunk coverage rejects post-checkpoint tail alteration + appended sample
        //    and refuses chunks lacking full-content proof.
        let saved_chunk = schema::SavedPartialChunk {
            track: TrackRole::Mic,
            seq: 0,
            frames: 22_400,
            sha256: Some("aaa".into()),
        };
        assert!(schema::partial_rescue_chunks_preserved(
            std::slice::from_ref(&saved_chunk),
            std::slice::from_ref(&saved_chunk),
        ));
        assert!(!schema::partial_rescue_chunks_preserved(
            std::slice::from_ref(&saved_chunk),
            &[schema::SavedPartialChunk {
                track: TrackRole::Mic,
                seq: 0,
                frames: 22_401,
                sha256: Some("bbb".into()),
            }],
        ));
        assert!(!schema::partial_rescue_chunks_preserved(
            &[schema::SavedPartialChunk {
                track: TrackRole::Mic,
                seq: 0,
                frames: 22_400,
                sha256: None,
            }],
            std::slice::from_ref(&saved_chunk),
        ));
    }

    #[test]
    fn round4_clear_verified_stages_cleans_full_file_and_keeps_modified_or_sampled_large_stage() {
        use std::fs;
        use std::io::{Seek as _, SeekFrom, Write as _};
        let fx = Fixture::new();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let job_id = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    "s-round4-stages",
                    serde_json::json!({"session_id": "s-round4-stages"}),
                )
            })
            .unwrap();
        let lease = queue.claim(&fx.lib, &job_id, &fx.probe).unwrap().unwrap();
        let dir = lease.job_dir();
        let clean = dir.join("audio.m4a");
        let modified_large = dir.join("audio.2.m4a");
        let sampled_large = dir.join("audio.3.m4a");

        // 1. Proven FullFile stage -> removed & dropped from recording_recovery.
        lease.reserve_stage(&fx.lib, &clean).unwrap();
        fs::write(&clean, b"clean-stage").unwrap();
        let mut f = fs::File::open(&clean).unwrap();
        lease
            .created_stage(
                &fx.lib,
                &clean,
                cleanup::FileIdentity::from_file(&f).unwrap(),
            )
            .unwrap();
        let full_clean = broscribe_core::ledger::full_handle_mark(&clean, &mut f).unwrap();
        lease.finish_stage(&fx.lib, &clean, full_clean).unwrap();

        // 2. Large (>2 MiB) FullFile stage edited in middle -> preserved!
        let large_bytes = vec![0x41u8; 3 << 20];
        lease.reserve_stage(&fx.lib, &modified_large).unwrap();
        fs::write(&modified_large, &large_bytes).unwrap();
        let mut f = fs::File::open(&modified_large).unwrap();
        lease
            .created_stage(
                &fx.lib,
                &modified_large,
                cleanup::FileIdentity::from_file(&f).unwrap(),
            )
            .unwrap();
        let full_large = broscribe_core::ledger::full_handle_mark(&modified_large, &mut f).unwrap();
        lease
            .finish_stage(&fx.lib, &modified_large, full_large)
            .unwrap();
        drop(f);
        let mut edit = fs::OpenOptions::new()
            .write(true)
            .open(&modified_large)
            .unwrap();
        edit.seek(SeekFrom::Start(3 << 19)).unwrap();
        edit.write_all(b"X").unwrap();
        drop(edit);

        // 3. Legacy sampled Mark::File (>2 MiB) -> preserved (insufficient proof)!
        lease.reserve_stage(&fx.lib, &sampled_large).unwrap();
        fs::write(&sampled_large, &large_bytes).unwrap();
        let mut f = fs::File::open(&sampled_large).unwrap();
        lease
            .created_stage(
                &fx.lib,
                &sampled_large,
                cleanup::FileIdentity::from_file(&f).unwrap(),
            )
            .unwrap();
        let sampled = broscribe_core::ledger::handle_mark(&sampled_large, &mut f).unwrap();
        assert!(!sampled.is_full_content());
        lease
            .finish_stage(&fx.lib, &sampled_large, sampled)
            .unwrap();
        drop(f);

        lease
            .record_recovery(
                &fx.lib,
                &[
                    cleanup::LeftItem {
                        path: clean.clone(),
                        reason: cleanup::Left::UnverifiedStaging,
                    },
                    cleanup::LeftItem {
                        path: modified_large.clone(),
                        reason: cleanup::Left::UnverifiedStaging,
                    },
                    cleanup::LeftItem {
                        path: sampled_large.clone(),
                        reason: cleanup::Left::UnverifiedStaging,
                    },
                ],
            )
            .unwrap();

        lease.clear_verified_stages(&fx.lib).unwrap();
        let after = queue.get(&job_id).unwrap();
        assert!(!clean.exists(), "proven FullFile stage must be cleaned");
        assert!(
            modified_large.is_file(),
            "middle-edited >2 MiB stage must stay"
        );
        assert!(
            sampled_large.is_file(),
            "legacy sampled >2 MiB stage must stay"
        );
        assert!(
            !after
                .recording_recovery
                .iter()
                .any(|item| item.path == clean),
            "cleaned stage must leave recording_recovery"
        );
        assert_eq!(after.recording_recovery.len(), 2);
    }
}
