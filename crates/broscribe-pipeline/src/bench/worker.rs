//! `broscribe bench worker`: one candidate in its own process.
//!
//! Measurement children load the candidate's models, run ASR, diarization and
//! identity resolution on every independent track of each excerpt, and report
//! hypotheses plus peak memory ([`ResourceUsage`]). Calibration runs only in
//! a separate `--calibrate-only` child using a temporary library. Both modes
//! only read the user's library; scoring is the parent's job ([`super::run`]).
//!
//! The report carries hypothesis text, so it travels only through the
//! worker's stdout pipe; it is never logged or stored.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use broscribe_core::config::{SpeakerNaming, SpeakerNamingPreset, Thresholds};
use broscribe_core::schema::{self, Meeting, Source, TrackRole};
use broscribe_core::{Error, Library, MeetingId, Result, SpeakerId, ops};
use broscribe_models::{ModelProvider, ModelSet, Registry};
use broscribe_platform::ResourceUsage;
use serde::{Deserialize, Serialize};

use super::conditions::{self, Conditions, LanguageCounts, Observations, PromptCounts};
use super::evidence::{self, Evidence, View};
use super::metrics::{HypIdentity, LabelledTurn};
use super::{CandidateModels, Excerpt, SourceKey, load_set, resolve_profile};
use crate::Env;
use crate::audio::{
    CheckedFiles, TARGET_RATE, TrackSource, decode_whole_with, meeting_tracks, slice_s,
};
use crate::calibrate::{CalibrateOptions, CalibrationReport, calibrate_speakers};
use crate::finish::apply_merge;
use crate::manifest::{self, ManifestSource};
use crate::multitrack::analyze_decoded;

/// Version of the worker's JSON report; the parent refuses others.
pub const WORKER_SCHEMA_VERSION: u32 = 2;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WorkerOptions {
    pub set: String,
    pub candidate: String,
    pub manifest: Option<PathBuf>,
    pub calibrate_only: bool,
    pub thresholds: Option<Thresholds>,
}

/// The worker's stdout document.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerReport {
    pub schema_version: u32,
    pub candidate: String,
    pub models: CandidateModels,
    /// Thresholds the excerpts were resolved with.
    #[serde(default)]
    pub thresholds: Option<Thresholds>,
    /// `calibrated`, `config` or `none`.
    pub thresholds_source: String,
    #[serde(default)]
    pub calibration: Option<WorkerCalibration>,
    /// Largest pool after both filters, for compatibility only.
    pub people_with_voiceprints: usize,
    pub load_s: f64,
    /// Decoding the recordings (shared by all candidates; not part of
    /// `processing_s`).
    #[serde(default)]
    pub decode_s: f64,
    /// False for an external or unrecognized decoder, or a legacy report.
    #[serde(default)]
    pub decoding_in_process: bool,
    pub excerpts: Vec<WorkerExcerpt>,
    /// `getrusage(RUSAGE_SELF)` peak resident memory, in bytes.
    #[serde(default)]
    pub peak_rss_bytes: Option<u64>,
    /// User + system CPU seconds of the worker.
    #[serde(default)]
    pub cpu_s: Option<f64>,
    /// Why the usage could not be measured.
    #[serde(default)]
    pub usage_error: Option<String>,
}

impl WorkerReport {
    /// Checks the contract: schema version and candidate.
    pub fn check(&self, candidate: &str) -> Result<()> {
        if self.schema_version != WORKER_SCHEMA_VERSION {
            return Err(Error::Schema(format!(
                "bench worker report version {} (expected {WORKER_SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if self.candidate != candidate {
            return Err(Error::Internal(format!(
                "bench worker answered for {:?}, not {candidate:?}",
                self.candidate
            )));
        }
        Ok(())
    }
}

/// Calibration done by the worker (thresholds not stored yet).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkerCalibration {
    /// Fitted thresholds; `None` when calibration found too little data.
    #[serde(default)]
    pub thresholds: Option<Thresholds>,
    #[serde(default)]
    pub reason: Option<String>,
    /// Calibration failed with this error.
    #[serde(default)]
    pub error: Option<String>,
    /// [`CalibrationReport`] (counts only, no names).
    #[serde(default)]
    pub report: serde_json::Value,
}

/// One excerpt's hypothesis, times in the recording's timeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerExcerpt {
    pub(super) evidence: Evidence,
    /// Available for this recording after both audio and meeting exclusions.
    #[serde(default)]
    pub people_with_voiceprints: usize,
    #[serde(default)]
    pub degraded_voiceprints: bool,
    #[serde(default)]
    pub incomplete_source_hashes: bool,
    #[serde(default)]
    pub paired_mic_without_me_verification: bool,
    pub language: LanguageCounts,
    pub prompt: PromptCounts,
    pub id: String,
    pub audio_s: f64,
    /// Audio to final transcript: ASR, diarization, merge and resolve.
    pub processing_s: f64,
    pub text: String,
    pub turns: Vec<LabelledTurn>,
    pub speakers: Vec<HypIdentity>,
    #[serde(default)]
    pub error: Option<WorkerError>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WorkerError {
    pub code: String,
    pub message: String,
}

impl WorkerExcerpt {
    fn failed(e: &Excerpt, err: &Error) -> Self {
        Self {
            id: e.id.clone(),
            evidence: Evidence::default(),
            people_with_voiceprints: 0,
            degraded_voiceprints: false,
            incomplete_source_hashes: false,
            paired_mic_without_me_verification: false,
            language: LanguageCounts::default(),
            prompt: PromptCounts::default(),
            audio_s: 0.0,
            processing_s: 0.0,
            text: String::new(),
            turns: Vec::new(),
            speakers: Vec::new(),
            error: Some(WorkerError {
                code: err.code().to_owned(),
                message: if err.to_string().ends_with(ops::RECORDING_CHANGED) {
                    ops::RECORDING_CHANGED.to_owned()
                } else {
                    err.code().to_owned()
                },
            }),
        }
    }
}

/// Runs one candidate (see the module docs). `data_dir` holds the config,
/// the model registry and the set.
pub fn run_worker(
    env: &Env<'_>,
    provider: &dyn ModelProvider,
    data_dir: &Path,
    opts: &WorkerOptions,
    usage: &dyn ResourceUsage,
) -> Result<WorkerReport> {
    if let Some(t) = opts.thresholds {
        t.validate().map_err(Error::InvalidInput)?;
    }
    let registry = Registry::load(data_dir)?;
    let profile = resolve_profile(
        &opts.candidate,
        &env.config.profile,
        &registry,
        opts.calibrate_only,
    )?;
    let set = load_set(data_dir, &opts.set)?;

    let started = Instant::now();
    if opts.calibrate_only {
        let Some(manifest_path) = &opts.manifest else {
            return Err(Error::InvalidInput(
                "bench worker --calibrate-only needs --manifest".into(),
            ));
        };
        let models = provider.load_speakers(&profile)?;
        let load_s = started.elapsed().as_secs_f64();
        let model = models.embedder.model_id();
        if model != profile.speaker_embedding {
            return Err(Error::Internal(
                "calibration embedding model mismatch".into(),
            ));
        }
        env.say(format_args!("calibrating {model}"));
        let mut config = env.config.clone();
        config.profile.clone_from(&profile);
        let env = &Env {
            config: &config,
            ..*env
        };
        let cal = match calibrate_in_temp(env, &models, manifest_path) {
            Ok(report) => {
                let fitted = report.fitted_thresholds;
                WorkerCalibration {
                    thresholds: fitted,
                    reason: fitted
                        .is_none()
                        .then(|| "insufficient calibration evidence".into()),
                    error: None,
                    report: serde_json::json!({
                        "meetings":report.meetings, "analyzed":report.analyzed,
                        "issues_count":report.issues.len(),
                        "duplicates_count":report.duplicates.len(),
                        "failed_count":report.failed.len(),
                        "splits":report.splits, "enrollment":report.enrollment,
                        "fitting":report.fitting, "evaluation":report.evaluation,
                    }),
                }
            }
            Err(e) => WorkerCalibration {
                error: Some(e.code().to_owned()),
                ..WorkerCalibration::default()
            },
        };
        return Ok(WorkerReport {
            schema_version: WORKER_SCHEMA_VERSION,
            candidate: opts.candidate.clone(),
            models: CandidateModels::from(&profile),
            thresholds: cal.thresholds,
            thresholds_source: if cal.thresholds.is_some() {
                "calibrated"
            } else {
                "none"
            }
            .into(),
            calibration: Some(cal),
            load_s,
            ..Default::default()
        });
    }

    let mut models = provider.load(&profile)?;
    let load_s = started.elapsed().as_secs_f64();
    let model = models.embedder.model_id().to_owned();
    let mut models_used = CandidateModels::from(&profile);
    models_used.speaker_embedding.clone_from(&model);

    // Paired Me verification also reads Env::thresholds. Give it the same
    // frozen effective values as both resolvers, without a config write.
    let mut config = env.config.clone();
    config.profile.clone_from(&profile);
    if let Some(t) = opts.thresholds {
        config.identity.insert(model.clone(), t);
        config.set_speaker_naming(
            &model,
            SpeakerNaming {
                preset: SpeakerNamingPreset::Custom,
                auto_name: t.auto_name,
                suggest: t.suggest,
                margin: t.margin,
            },
        )?;
    }
    let env = &Env {
        config: &config,
        ..*env
    };
    let thresholds = env.config.thresholds(&model);
    let thresholds_source = if thresholds.is_some() {
        "config"
    } else {
        "none"
    };
    let mut people_with_voiceprints = 0;
    // Excerpts grouped by recording so each one is decoded once.
    let mut order: Vec<usize> = (0..set.excerpts.len()).collect();
    order.sort_by_key(|&i| set.excerpts[i].source_key());
    let (_, conditions) = Conditions::parse(&opts.candidate)?;
    let observations = std::sync::Arc::default();
    let native_batch = registry.require(&profile.asr)?.runtime == broscribe_models::sherpa::RUNTIME;
    models.asr = conditions::observe(
        models.asr,
        native_batch,
        std::sync::Arc::clone(&observations),
    );
    let mut audio = AudioCache::default();
    let mut out: Vec<Option<WorkerExcerpt>> = vec![None; order.len()];
    for (n, &i) in order.iter().enumerate() {
        let e = &set.excerpts[i];
        env.say(format_args!("[{}/{}] excerpt", n + 1, order.len()));
        *observations.lock().unwrap() = Observations::default();
        let done = process_excerpt(
            env,
            e,
            &mut models,
            &model,
            thresholds.as_ref(),
            &mut audio,
            conditions,
            &set.vocabulary,
            &observations,
        );
        let result = done.unwrap_or_else(|err| WorkerExcerpt::failed(e, &err));
        people_with_voiceprints = people_with_voiceprints.max(result.people_with_voiceprints);
        out[i] = Some(result);
    }

    let (peak_rss_bytes, cpu_s, usage_error) = match usage.self_usage() {
        Ok(u) => (
            Some(u.peak_rss_bytes),
            Some(u.user_cpu_s + u.system_cpu_s),
            None,
        ),
        Err(_) => (None, None, Some("worker resource usage unavailable".into())),
    };
    Ok(WorkerReport {
        schema_version: WORKER_SCHEMA_VERSION,
        candidate: opts.candidate.clone(),
        models: models_used,
        thresholds,
        thresholds_source: thresholds_source.to_owned(),
        calibration: None,
        people_with_voiceprints,
        load_s,
        decode_s: audio.decode_s,
        decoding_in_process: !audio.possible_helper,
        excerpts: out.into_iter().flatten().collect(),
        peak_rss_bytes,
        cpu_s,
        usage_error,
    })
}

/// `calibrate` on a temporary library and config: the thresholds are
/// returned, never written to the user's config or library. The temporary
/// library holds a copy of the user's people metadata so manifest hints link
/// to existing identities as normal calibration would.
fn calibrate_in_temp(
    env: &Env<'_>,
    models: &broscribe_models::adapters::SpeakerModels,
    manifest_path: &Path,
) -> Result<CalibrationReport> {
    let manifest = manifest::read(manifest_path)?;
    let tmp = tempfile::tempdir().map_err(|e| Error::io("creating a temporary folder", e))?;
    let lib = isolated_library(env.lib, &tmp.path().join("library"))?;
    let data = tmp.path().join("data");
    std::fs::create_dir_all(&data).map_err(|e| Error::io_at(&data, e))?;
    let temp_env = Env {
        lib: &lib,
        progress: None,
        ..*env
    };
    calibrate_speakers(
        &temp_env,
        models.diarizer.as_ref(),
        models.embedder.as_ref(),
        &manifest,
        &data,
        &CalibrateOptions::default(),
        true,
    )
}

/// A new library at `root` holding a copy of `source`'s person records
/// (names, aliases, e-mails) and nothing else: no voiceprints, notes or
/// meetings. `source` is only read.
pub(super) fn isolated_library(source: &Library, root: &Path) -> Result<Library> {
    let people = source.list_people()?;
    let lib = Library::open(root.to_path_buf())?;
    if !people.is_empty() {
        lib.write(|tx| {
            for p in &people {
                tx.save_person_with_notes(p, "")?;
            }
            Ok(())
        })?;
    }
    Ok(lib)
}

/// One recording track with its decoded samples.
type DecodedTrack = (TrackSource, Vec<f32>);

/// Last decoded recording, with independent track audio on its own clock.
#[derive(Default)]
struct AudioCache {
    key: Option<SourceKey>,
    tracks: Vec<DecodedTrack>,
    /// The source meeting, or library meetings matching an outside file's hash.
    held_out: Vec<MeetingId>,
    hashes: Vec<String>,
    incomplete_source_hashes: bool,
    // Load once per recording, before timing either identity branch.
    people: ops::PeopleSamples,
    eligible: usize,
    possible_helper: bool,
    decode_s: f64,
}

impl AudioCache {
    fn decode(&mut self, env: &Env<'_>, path: &Path, index: Option<usize>) -> Result<Vec<f32>> {
        let (audio, decoder) = decode_whole_with(env.decoders, path, index, &|| false)?;
        // A preceding decoder may have run and fallen back. A duration
        // retry also reports FFmpeg as the successful decoder.
        let native = |name| {
            matches!(
                name,
                broscribe_platform::symphonia_decoder::SymphoniaDecoder::NAME
                    | "avfoundation"
                    | "media-foundation"
            )
        };
        self.possible_helper |= !native(decoder)
            || env
                .decoders
                .0
                .iter()
                .take_while(|d| d.name() != decoder)
                .any(|d| !native(d.name()));
        Ok(audio.samples)
    }

    fn get(
        &mut self,
        env: &Env<'_>,
        e: &Excerpt,
        record: Option<&Meeting>,
        model: &str,
        dim: usize,
    ) -> Result<()> {
        let key = e.source_key();
        if self.key.as_ref() != Some(&key) {
            self.key = None;
            self.tracks.clear();
            self.held_out.clear();
            self.hashes.clear();
            self.people = ops::PeopleSamples::default();
            let t = Instant::now();
            let mut checked = CheckedFiles::default();
            if let Some(record) = record {
                self.held_out.push(record.id.clone());
                for source in meeting_tracks(record) {
                    // Older records may lack a digest. Check even owned
                    // copies against the exact bytes used for exclusion.
                    let path =
                        crate::confirm::resolve_confirmation_track_path(env.lib, record, &source)?;
                    checked.check(&path, &source.sha256, source.bytes)?;
                    let (hash, bytes) = checked.hash(&path)?;
                    let samples = self.decode(env, &path, Some(source.track_index))?;
                    checked.check(&path, &hash, bytes)?;
                    self.hashes.push(hash);
                    self.tracks.push((source, samples));
                }
            } else if let Some(path) = &e.audio_path {
                let (sha256, bytes) = checked.hash(path)?;
                self.hashes.push(sha256.clone());
                let samples = self.decode(env, path, None)?;
                // The meetings held out are those of the audio read.
                checked.check(path, &sha256, bytes)?;
                self.tracks.push((
                    TrackSource {
                        track: "t0".into(),
                        path: path.clone(),
                        track_index: 0,
                        offset_s: 0.0,
                        sha256,
                        bytes,
                    },
                    samples,
                ));
            }
            let (linked, incomplete) = linked_audio(env.lib, &mut self.hashes)?;
            self.incomplete_source_hashes = incomplete;
            self.held_out.extend(linked);
            self.held_out.sort();
            self.held_out.dedup();
            self.decode_s += t.elapsed().as_secs_f64();
            if self.tracks.is_empty() {
                return Err(Error::NotFound(
                    "benchmark recording is deleted or missing".into(),
                ));
            }
            if !incomplete {
                self.people =
                    ops::load_person_samples_excluding_audio(env.lib, model, &self.hashes)?;
            }
            // Degradation can demote automatic names across the whole pool,
            // including speakers whose own voiceprints are intact.
            self.eligible = if self.people.is_degraded() {
                0
            } else {
                self.people.benchmark_people_count(&self.held_out, dim)
            };
            self.key = Some(key);
        }
        Ok(())
    }
}

/// Follow all known copies, including different AAC encodings of the
/// same original tracks. A composite fingerprint alone cannot identify
/// standalone enrollments from its components. A linked Reference import
/// can supply those missing hashes. Inspect metadata only, in one scan.
/// On return, `hashes` contains the sorted, distinct linked hashes.
pub(super) fn linked_audio(
    lib: &Library,
    hashes: &mut Vec<String>,
) -> Result<(Vec<MeetingId>, bool)> {
    let mut by_hash = BTreeMap::<String, Vec<usize>>::new();
    let mut records = Vec::new();
    let mut composites = BTreeSet::new();
    let mut resolved = BTreeSet::new();
    for dir in lib.list_meeting_dirs()? {
        let m = lib.load_meeting_without_segments_at(&dir)?;
        let Some(r) = m.recording else { continue };
        if let Some(key) = &r.source_sha256 {
            composites.insert(key.clone());
            if !r.sources.is_empty() && r.sources.iter().all(|s| !s.sha256.is_empty()) {
                resolved.insert(key.clone());
            }
        }
        let keys: Vec<_> = std::iter::once(r.sha256)
            .chain(r.source_sha256)
            .chain(r.sources.into_iter().map(|s| s.sha256))
            .filter(|h| !h.is_empty())
            .collect();
        for key in &keys {
            by_hash.entry(key.clone()).or_default().push(records.len());
        }
        records.push((m.id, keys));
    }
    let mut known = BTreeSet::new();
    let mut meetings = BTreeSet::new();
    while let Some(hash) = hashes.pop() {
        if let Some(indices) = by_hash.remove(&hash) {
            for i in indices {
                let (id, keys) = &mut records[i];
                meetings.insert(id.clone());
                hashes.append(keys);
            }
        }
        known.insert(hash);
    }
    let incomplete = composites.difference(&resolved).any(|h| known.contains(h));
    hashes.extend(known);
    Ok((meetings.into_iter().collect(), incomplete))
}

/// Only for constructing the in-memory meeting. Never exclude samples by this ID.
fn outside_meeting_id() -> MeetingId {
    MeetingId::parse("m-000000").expect("valid meeting ID")
}

/// Analyzes one excerpt the way an import would: every track through the
/// role-aware production analyzer (a mic + system pair with the meeting's
/// setup and echo handling, participant tracks as one person), merge once,
/// then resolve against the library's people, excluding samples taken from
/// this meeting or from the same audio.
#[allow(clippy::too_many_arguments)]
fn process_excerpt(
    env: &Env<'_>,
    e: &Excerpt,
    models: &mut ModelSet,
    model: &str,
    thresholds: Option<&Thresholds>,
    audio: &mut AudioCache,
    conditions: Conditions,
    approved: &[String],
    observations: &std::sync::Mutex<Observations>,
) -> Result<WorkerExcerpt> {
    let record = e
        .meeting_id
        .as_ref()
        .map(|id| env.lib.load_meeting(id))
        .transpose()?;
    audio.get(env, e, record.as_ref(), model, models.embedder.dim())?;
    let (tracks, held_out, people) = (&audio.tracks, &audio.held_out, &audio.people);
    // Always replaced, so one excerpt's names never carry into the next.
    let mut prompt = conditions.configure(models.asr.as_mut(), approved, || match &record {
        Some(r) => crate::reprocess::hotwords(env.lib, &env.config.hotwords, r),
        None => crate::reprocess::library_hotwords(Some(env.lib), &env.config.hotwords),
    })?;
    let mut m = Meeting::new(
        e.meeting_id.clone().unwrap_or_else(outside_meeting_id),
        Source::Import,
        schema::now(),
    );
    let (setup, handling) = match &record {
        Some(record) => {
            m.participants.clone_from(&record.participants);
            m.tracks.clone_from(&record.tracks);
            m.setup.clone_from(&record.setup);
            m.processing
                .echo_report
                .clone_from(&record.processing.echo_report);
            crate::reprocess::capture_setup(record)?
        }
        None => (None, None),
    };
    // Keep every slot, even outside the excerpt. Both pairing and the
    // anonymous track scores depend on the complete recording's sources.
    let mut inputs = Vec::new();
    let mut slices: Vec<&[f32]> = Vec::new();
    let mut audio_s: f64 = 0.0;
    for (source, samples) in tracks {
        let role = record.as_ref().map_or(TrackRole::Mixed, |r| {
            crate::reprocess::track_role(r, &source.track)
        });
        let from = (e.start - source.offset_s).max(0.0);
        let slice = slice_s(samples, from, e.end - source.offset_s);
        let offset_s = if slice.is_empty() {
            0.0
        } else {
            (source.offset_s - e.start).max(0.0)
        };
        audio_s = audio_s.max(offset_s + slice.len() as f64 / f64::from(TARGET_RATE));
        inputs.push(ManifestSource {
            path: source.path.clone(),
            audio_track_index: Some(source.track_index),
            role,
            person_hint: None,
            offset_s,
        });
        slices.push(slice);
    }
    if audio_s == 0.0 {
        return Err(Error::InvalidInput(format!(
            "bench excerpt {}: the range is outside the recording",
            e.id
        )));
    }
    let languages = conditions.spans(
        record.as_ref().map_or(&[], |r| r.languages.as_slice()),
        e.start,
        audio_s,
    );
    // Held out from every identity decision: this meeting and any meeting
    // recorded from the same audio, so no evaluation-derived sample (Me's
    // included) verifies or names a speaker.
    let t = Instant::now();
    let analysis = analyze_decoded(
        env,
        &inputs,
        &slices,
        models,
        &languages,
        setup,
        handling,
        held_out,
        (!audio.incomplete_source_hashes).then_some(audio.hashes.as_slice()),
    )?;
    // Analysis labels tracks `t<i>` by input; keep the meeting's track IDs
    // (roles and setup refer to them) and move times to the recording's clock.
    let label = |track: &str| -> Result<String> {
        track
            .strip_prefix('t')
            .and_then(|i| i.parse::<usize>().ok())
            .and_then(|i| tracks.get(i))
            .map(|(source, _)| source.track.clone())
            .ok_or_else(|| Error::Internal("analysis returned an unknown track".into()))
    };
    for mut speaker in analysis.speakers {
        speaker.track = label(&speaker.track)?;
        for [start, end] in &mut speaker.clean_speech {
            *start += e.start;
            *end += e.start;
        }
        if let Some(centroid) = &mut speaker.centroid {
            for range in &mut centroid.ranges {
                range[0] += e.start as f32;
                range[1] += e.start as f32;
            }
        }
        m.speakers.push(speaker);
    }
    for mut segment in analysis.segments {
        segment.track = label(&segment.track)?;
        segment.start += e.start;
        segment.end += e.start;
        for [start, end] in &mut segment.speech_overlap {
            *start += e.start;
            *end += e.start;
        }
        for word in &mut segment.words {
            word.start += e.start;
            word.end += e.start;
        }
        m.segments.push(segment);
    }
    let mut diar = analysis.diar_segments;
    for turn in &mut diar {
        turn.start += e.start;
        turn.end += e.start;
    }
    m.duration_s = e.start + audio_s;
    let analysis_s = t.elapsed().as_secs_f64();
    let mut evidence = Evidence::raw(&m, diar, &analysis.inferred_times);
    evidence.sources = tracks
        .iter()
        .map(|(source, _)| source.track.clone())
        .collect();
    if !audio.incomplete_source_hashes
        && !people.is_degraded()
        && evidence::can_replay(env, record.as_ref())
    {
        let mut fresh = m.clone();
        let start = Instant::now();
        if let Ok(view) = evidence::display(
            &mut fresh,
            model,
            people,
            held_out,
            thresholds,
            env.config.calendar.invitees_for_suggestions(),
        ) {
            evidence.displayed = Some(view);
            evidence.displayed_processing_s = Some(analysis_s + start.elapsed().as_secs_f64());
        } else {
            evidence.display_failed = true;
        }
    }

    // Historical calibration is a separate branch from the raw analysis.
    let start = Instant::now();
    let floor = m.roster_floor();
    let (turns, remap) = merge_turns(
        &mut m,
        model,
        thresholds.and_then(|t| t.merge),
        floor,
        &evidence.turns,
    )?;
    // The production finalization policy: the paired microphone keeps the
    // two-track pass's decisions.
    // Benchmarks keep every independent roster prior, as shipped by default,
    // holding out `held_out` directly without cloning the voiceprint corpus.
    crate::finish::resolve_identities_excluding(&mut m, model, people, held_out, thresholds, true)?;
    let processing_s = analysis_s + start.elapsed().as_secs_f64();
    evidence.calibration = View::resolved(&m, remap);
    let speakers = m
        .speakers
        .iter()
        .map(|s| HypIdentity {
            label: s.id.to_string(),
            assignment: s.assignment,
            person: s.person_id.as_ref().map(ToString::to_string),
            suggested: s.suggestion.as_ref().map(|x| x.person_id.to_string()),
        })
        .collect();
    let mut segments: Vec<_> = m.segments.iter().collect();
    segments.sort_by(|a, b| a.start.total_cmp(&b.start));
    let text = segments
        .iter()
        .map(|s| s.text.trim())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let language = observations.lock().unwrap().language;
    // Prompt counts describe preparation. Only a decode can attest to delivery.
    prompt.verified &= language.regions > 0;
    Ok(WorkerExcerpt {
        evidence,
        people_with_voiceprints: audio.eligible,
        degraded_voiceprints: people.is_degraded(),
        incomplete_source_hashes: audio.incomplete_source_hashes,
        paired_mic_without_me_verification: analysis.paired_mic_without_me_verification,
        language,
        prompt,
        id: e.id.clone(),
        audio_s,
        processing_s,
        text,
        turns,
        speakers,
        error: None,
    })
}

/// Merges `m` once and labels the diarized turns through the merge's
/// `(merged, kept)` folds, so clusters merged away (wordless ones included)
/// score as the speaker that kept them.
pub(super) fn merge_turns(
    m: &mut Meeting,
    model: &str,
    merge: Option<f32>,
    floor: Option<usize>,
    diar: &[crate::Turn],
) -> Result<(Vec<LabelledTurn>, BTreeMap<SpeakerId, SpeakerId>)> {
    let remap: BTreeMap<SpeakerId, SpeakerId> =
        apply_merge(m, model, merge, floor)?.into_iter().collect();
    let turns = diar
        .iter()
        .map(|turn| LabelledTurn {
            start: turn.start,
            end: turn.end,
            label: remap
                .get(&turn.speaker)
                .copied()
                .unwrap_or(turn.speaker)
                .to_string(),
        })
        .collect();
    Ok((turns, remap))
}
