//! Unsaved transcripts. Neither recognition nor export opens a library.
//! On save only the analysis crosses into the ordinary import transaction.

use super::*;
use crate::analyze::{Turn, analyze_ephemeral_models, analyze_speech, build_speakers, clusters};
use crate::audio::DecodedAudio;
use crate::reprocess::speech_models_used;
use broscribe_core::config::Config;
use broscribe_models::ModelProvider;
use broscribe_platform::DecoderChain;

/// Transport for one private temporary file, never a queue payload.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreparedImport {
    pub sha256: String,
    pub bytes: u64,
    pub meeting: Meeting,
    turns: Vec<Turn>,
}

pub(super) enum ImportAnalysis<'a, 'm> {
    Compute(&'a mut ImportModels<'m>),
    Prepared(&'a dyn ModelProvider, Box<PreparedImport>),
}

fn transcript(id: MeetingId, decoded: &DecodedAudio, path: &Path, opts: &ImportOptions) -> Meeting {
    let started_at = opts
        .started_at
        .or(decoded.info.created_at)
        .or_else(|| file_mtime(path))
        .unwrap_or_else(broscribe_core::schema::now);
    let mut m = Meeting::new(id, Source::Import, started_at);
    m.started_at_known = opts.started_at.is_some() && !opts.started_at_guessed;
    m.import_kind = opts.kind;
    m.title = opts.title.clone().or_else(|| title_from_path(path));
    m.title_source = Some(if opts.title.is_some() {
        TitleSource::User
    } else {
        TitleSource::File
    });
    m.participants = opts.participants.clone();
    m.duration_s = decoded.duration_s();
    if let Some(lang) = &opts.language {
        m.languages.push(LanguageSpan {
            lang: lang.clone(),
            from_s: 0.0,
            to_s: m.duration_s,
        });
    }
    m.tracks.push(Track {
        id: TRACK_ID.to_owned(),
        role: TrackRole::Mixed,
    });
    m
}

pub(super) fn compute(
    env: &Env<'_>,
    models: &mut ImportModels<'_>,
    path: &Path,
    opts: &ImportOptions,
) -> Result<Meeting> {
    env.say(format_args!("{}: decoding", path.display()));
    let decoded = decode_16k(env.decoders, path)?;
    env.say(format_args!(
        "{}: analyzing {:.0} s",
        path.display(),
        decoded.duration_s()
    ));
    let mut m = transcript(env.lib.new_meeting_id()?, &decoded, path, opts);
    m.hotwords = env.config.hotwords.clone();
    let analysis = match (models, opts.kind) {
        (ImportModels::Meeting(models), ImportKind::Meeting) => {
            if models.asr.accepts_hotwords() {
                models
                    .asr
                    .set_hotwords(&crate::reprocess::hotwords(env.lib, &m.hotwords, &m)?)?;
            }
            m.models = models_used(env, models.embedder.model_id(), true);
            analyze_with_languages(
                &decoded.samples,
                models,
                AnalyzeOptions {
                    progress: env.progress,
                    ..Default::default()
                },
                &m.languages,
            )?
        }
        (ImportModels::Speech(models), ImportKind::OtherAudio) => {
            if models.asr.accepts_hotwords() {
                models.asr.set_hotwords(&m.hotwords)?;
            }
            m.models = speech_models_used(&env.config.profile);
            analyze_speech(&decoded.samples, models, &m.languages, env.progress)?
        }
        _ => {
            return Err(Error::InvalidInput(
                "model set does not match the import kind".into(),
            ));
        }
    };
    m.speakers = analysis.speakers;
    m.segments = analysis.segments;
    Ok(m)
}

/// Analyze exactly one local file without writing a job, audio or meeting.
/// Names in the library are not read and voice embeddings are not computed.
pub fn transcribe_file_ephemeral(
    config: &Config,
    decoders: &DecoderChain,
    provider: &dyn ModelProvider,
    path: &Path,
    opts: &ImportOptions,
) -> Result<PreparedImport> {
    let path = absolute(path)?;
    if !path.is_file() || opts.setup_session.is_some() {
        return Err(Error::InvalidInput("Choose one file to transcribe.".into()));
    }
    let (sha256, bytes) = file_sha256(&path)?;
    let decoded = decode_16k(decoders, &path)?;
    let mut m = transcript(MeetingId::random(), &decoded, &path, opts);
    if opts.auto_language {
        m.languages.clear();
    } else if opts.language.is_none()
        && let Some(lang) = &config.default_language
    {
        m.languages.push(LanguageSpan {
            lang: lang.clone(),
            from_s: 0.0,
            to_s: m.duration_s,
        });
    }
    for p in &mut m.participants {
        p.is_self = false;
        p.person_id = None;
        p.evidence.clear();
    }
    m.models = speech_models_used(&config.profile);
    let analysis = match opts.kind {
        ImportKind::Meeting => {
            let mut models = provider.load_ephemeral(&config.profile)?;
            if models.asr.accepts_hotwords() {
                models.asr.set_hotwords(&config.hotwords)?;
            }
            m.models.diarization = Some(config.profile.diarization.clone());
            analyze_ephemeral_models(&decoded.samples, &mut models, &m.languages)?
        }
        ImportKind::OtherAudio => {
            let mut models = provider.load_speech(&config.profile)?;
            if models.asr.accepts_hotwords() {
                models.asr.set_hotwords(&config.hotwords)?;
            }
            analyze_speech(&decoded.samples, &mut models, &m.languages, None)?
        }
    };
    m.speakers = analysis.speakers;
    m.segments = analysis.segments;
    let prepared = PreparedImport {
        sha256,
        bytes,
        meeting: m,
        turns: analysis.diar_segments,
    };
    let (sha, len) = file_sha256(&path)?;
    prepared.verify_source(&sha, len)?;
    Ok(prepared)
}

impl PreparedImport {
    pub(super) fn verify_source(&self, sha: &str, bytes: u64) -> Result<()> {
        if self.sha256 != sha || self.bytes != bytes {
            return Err(Error::InvalidInput(
                "The recording changed. Transcribe it again before saving.".into(),
            ));
        }
        Ok(())
    }

    /// Reject ordinary saved meetings and injected identity or publication
    /// state. Speaker coverage is derived from the same raw turns on save.
    pub fn validated(mut self) -> Result<Self> {
        let m = &self.meeting;
        let invalid = || {
            Error::InvalidInput("Invalid temporary transcript. Transcribe the file again.".into())
        };
        let in_range = |a: f64, b: f64| 0.0 <= a && a <= b && b <= m.duration_s + 1.0;
        if self.sha256.len() != 64
            || !self.sha256.bytes().all(|c| c.is_ascii_hexdigit())
            || !m.duration_s.is_finite()
            || m.duration_s < 0.0
            || m.participants
                .iter()
                .any(|p| p.is_self || p.person_id.is_some() || !p.evidence.is_empty())
            || m.models.speaker_embedding.is_some()
            || m.models.asr.is_none()
            || m.models.vad.is_none()
            || m.import_kind.is_meeting() != m.models.diarization.is_some()
            || (!m.import_kind.is_meeting() && !self.turns.is_empty())
            || self
                .turns
                .iter()
                .any(|t| t.end <= t.start || !in_range(t.start, t.end))
            || !self.turns.is_sorted_by(|a, b| a.start <= b.start)
            || m.languages.iter().any(|l| !in_range(l.from_s, l.to_s))
            || m.segments.iter().enumerate().any(|(i, s)| {
                s.id as usize != i
                    || s.track != TRACK_ID
                    || !in_range(s.start, s.end)
                    || s.speaker
                        .is_some_and(|id| !m.speakers.iter().any(|sp| sp.id == id))
                    || (!m.import_kind.is_meeting() && !s.speech_overlap.is_empty())
                    || s.original_text.is_some()
            })
        {
            return Err(invalid());
        }
        let mut clean = Meeting::new(m.id.clone(), Source::Import, m.started_at);
        clean.started_at_known = m.started_at_known;
        clean.created_at = m.created_at;
        clean.updated_at = m.updated_at;
        clean.title = m.title.clone();
        clean.title_source = m.title_source;
        clean.import_kind = m.import_kind;
        clean.participants = m.participants.clone();
        clean.duration_s = m.duration_s;
        clean.languages = m.languages.clone();
        clean.tracks.push(Track {
            id: TRACK_ID.to_owned(),
            role: TrackRole::Mixed,
        });
        clean.models = m.models.clone();
        clean.speakers = clusters(&self.turns);
        // JSON floating-point round trips can slightly change derived sums.
        for (speaker, saved) in clean.speakers.iter_mut().zip(&m.speakers) {
            if (speaker.talk_s - saved.talk_s).abs() > 0.000_001 {
                return Err(invalid());
            }
            speaker.talk_s = saved.talk_s;
        }
        // Segment text can be larger than the runner's output budget. Compare
        // the remaining fields without making another copy of the transcript.
        let segments = std::mem::take(&mut self.meeting.segments);
        if clean != self.meeting {
            return Err(invalid());
        }
        self.meeting.segments = segments;
        Ok(self)
    }

    pub(super) fn finish(
        self,
        env: &Env<'_>,
        provider: &dyn ModelProvider,
        audio: &Path,
        opts: &ImportOptions,
    ) -> Result<Meeting> {
        let decoded = decode_16k(env.decoders, audio)?;
        let (sha, len) = file_sha256(audio)?;
        self.verify_source(&sha, len)?;
        let mut m = self.meeting;
        if (m.duration_s - decoded.duration_s()).abs() > 0.001 {
            return Err(Error::InvalidInput(
                "The transcript and recording durations differ.".into(),
            ));
        }
        m.id = env.lib.new_meeting_id()?;
        m.created_at = broscribe_core::schema::now();
        m.updated_at = m.created_at;
        m.hotwords = env.config.hotwords.clone();
        if let Some(title) = &opts.title {
            m.title = Some(title.clone());
            m.title_source = Some(TitleSource::User);
        }
        if let Some(started_at) = opts.started_at {
            m.started_at = started_at;
            m.started_at_known = !opts.started_at_guessed;
        }
        m.participants = opts.participants.clone();
        if m.import_kind.is_meeting() {
            let embedder = provider.load_embedder(&env.config.profile.speaker_embedding)?;
            m.speakers = build_speakers(&decoded.samples, &self.turns, embedder.as_ref())?;
            m.models.speaker_embedding = Some(embedder.model_id().to_owned());
        }
        Ok(m)
    }
}

/// Save the exact transcript the user saw. The ordinary lease, deduplication
/// and Move journal apply. A crashed worker never recomputes the transcript.
pub fn save_transcript(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    path: &Path,
    opts: &ImportOptions,
    prepared: PreparedImport,
    completed: &mut Vec<MoveRecovery>,
) -> Result<ImportOutcome> {
    let prepared = prepared.validated()?;
    if opts.setup_session.is_some() || !path.is_file() {
        return Err(Error::InvalidInput(
            "Choose the original recording to save.".into(),
        ));
    }
    let mut opts = opts.clone();
    opts.kind = prepared.meeting.import_kind;
    if opts.started_at.is_none() {
        opts.started_at = Some(prepared.meeting.started_at);
        opts.started_at_guessed = !prepared.meeting.started_at_known;
    }
    if opts.participants.is_empty() {
        opts.participants.clone_from(&prepared.meeting.participants);
    }
    opts.language = prepared.meeting.languages.first().map(|l| l.lang.clone());
    opts.auto_language = opts.language.is_none();
    import(
        env,
        ImportAnalysis::Prepared(provider, Box::new(prepared)),
        path,
        Request::Direct(&opts, false, &|| Ok(())),
        completed,
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::Fixture;
    use broscribe_models::{DiarSegment, fakes::FakeModelProvider};

    #[test]
    fn temporary_transcript_has_no_voice_data_and_saves_without_recognizing_again() {
        for handling in [Handling::Move, Handling::Copy, Handling::Reference] {
            let fx = Fixture::new();
            let audio = fx.wav("speech.wav", &[(Some(0), 6.0)]);
            let mut provider = FakeModelProvider {
                schedule: vec![DiarSegment {
                    start_s: 0.1,
                    end_s: 5.9,
                    speaker: 1,
                }],
                ..Default::default()
            };
            let opts = ImportOptions {
                handling: Some(handling),
                ..Default::default()
            };
            let result =
                transcribe_file_ephemeral(&fx.config, &fx.chain, &provider, &audio, &opts).unwrap();
            assert!(audio.exists());
            assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
            assert!(result.meeting.recording.is_none());
            assert!(result.meeting.speakers[0].centroid.is_none());
            assert!(!result.meeting.speakers[0].clean_speech.is_empty());
            let bytes = serde_json::to_vec(&result).unwrap();
            provider.asr_words = vec!["different".into()];
            provider.schedule.clear();
            let saved = save_transcript(
                &fx.env(),
                &provider,
                &audio,
                &opts,
                serde_json::from_slice(&bytes).unwrap(),
                &mut vec![],
            )
            .unwrap();
            let m = fx.lib.load_meeting(&saved.meeting_id).unwrap();
            assert_eq!(m.segments, result.meeting.segments);
            assert_eq!(m.known_start(), None, "the file's own time");
            assert_eq!(
                m.speakers[0].clean_speech,
                result.meeting.speakers[0].clean_speech
            );
            assert!(m.speakers[0].centroid.is_some());
            assert_eq!(
                m.models.speaker_embedding,
                Some(fx.config.profile.speaker_embedding.clone())
            );
            assert_eq!(m.processing.status, ProcessingStatus::Done);
            assert_eq!(audio.exists(), handling != Handling::Move);
        }
    }

    #[test]
    fn save_cannot_take_a_queued_recording_of_the_other_kind() {
        let fx = Fixture::new();
        let audio = fx.wav("speech.wav", &[(Some(0), 4.0)]);
        let provider = FakeModelProvider::default();
        let opts = ImportOptions {
            kind: ImportKind::OtherAudio,
            handling: Some(Handling::Move),
            ..Default::default()
        };
        let prepared =
            transcribe_file_ephemeral(&fx.config, &fx.chain, &provider, &audio, &opts).unwrap();
        let queue = Queue::open(fx.lib.root()).unwrap();
        let id = fx
            .lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_KIND,
                    &prepared.sha256,
                    serde_json::json!({"path": audio}),
                )
            })
            .unwrap();
        let result = save_transcript(&fx.env(), &provider, &audio, &opts, prepared, &mut vec![]);
        assert!(matches!(result, Err(Error::LibraryBusy(_))));
        assert!(queue.get(&id).unwrap().claimable_state());
        assert!(queue.list(IMPORT_OTHER_AUDIO_KIND).unwrap().is_empty());
        assert!(audio.exists());
    }

    #[test]
    fn other_audio_rejects_source_drift_and_never_uses_speakers_or_auto_enrichment() {
        let fx = Fixture::new();
        let audio = fx.wav("speech.wav", &[(Some(0), 6.0)]);
        let provider = FakeModelProvider {
            schedule: vec![DiarSegment {
                start_s: 0.0,
                end_s: 6.0,
                speaker: 1,
            }],
            ..Default::default()
        };
        let opts = ImportOptions {
            kind: ImportKind::OtherAudio,
            handling: Some(Handling::Copy),
            ..Default::default()
        };
        let mut prepared =
            transcribe_file_ephemeral(&fx.config, &fx.chain, &provider, &audio, &opts).unwrap();
        assert!(prepared.meeting.speakers.is_empty() && prepared.turns.is_empty());
        assert!(!prepared.meeting.segments.is_empty());
        let bytes = serde_json::to_vec(&prepared).unwrap();
        prepared.meeting.notes_body = Some("unrelated field".into());
        assert!(prepared.validated().is_err());
        let prepared = serde_json::from_slice(&bytes).unwrap();
        let wrong = fx.wav("wrong.wav", &[(Some(1), 6.0)]);
        assert!(
            save_transcript(&fx.env(), &provider, &wrong, &opts, prepared, &mut vec![]).is_err()
        );
        assert!(fx.lib.list_meeting_dirs().unwrap().is_empty());
        let saved = save_transcript(
            &fx.env(),
            &provider,
            &audio,
            &opts,
            serde_json::from_slice(&bytes).unwrap(),
            &mut vec![],
        )
        .unwrap();
        let mut speech = provider.load_speech(&fx.config.profile).unwrap();
        let direct = import_file(&fx.env(), &mut speech, &wrong, &opts).unwrap();
        for outcome in [saved, direct] {
            let m = fx.lib.load_meeting(&outcome.meeting_id).unwrap();
            assert!(!outcome.enrichment_allowed);
            assert_eq!(m.import_kind, ImportKind::OtherAudio);
            assert!(m.speakers.is_empty() && m.segments.iter().all(|s| s.speaker.is_none()));
            assert_eq!(m.models, speech_models_used(&fx.config.profile));
        }
        let index = Index::open_unmigrated(fx.lib.root()).unwrap();
        assert_eq!(index.count_meetings_without_summary().unwrap(), 0);
    }
}
