//! One process per job; sensitive material never travels in arguments.
use broscribe_core::config::{Config, Profile};
use broscribe_core::publication::TranscriptRevision;
use broscribe_core::queue::{JobId, Queue, TRANSLATE_KIND};
use broscribe_core::{Error, Library, Result};
use broscribe_ipc::live::SpeakersEvent;
use broscribe_ipc::{LiveEvent, WorkerProblem};
use broscribe_models::{ExecutionContext, Role, SherpaProvider};
use broscribe_platform::resolve_paths;
use broscribe_platform_native::NativePlatform;
use clap::{Parser, Subcommand};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    library: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Serve warm dictation requests from stdin.
    Dictate,
    RunOne {
        job_id: String,
    },
    /// Settle interrupted Move journals, including foreground-only imports.
    RecoverMoves,
    Live {
        session_id: String,
    },
    /// The companion live-speakers worker of a recording (plan D); the
    /// session's start line arrives on stdin.
    LiveSpeakers {
        session_id: String,
    },
    /// Isolated measurement replay (plan D): raw mono little-endian f32 PCM
    /// written into a synthetic journal block by block and analysed by the
    /// live-speakers code with the profile's models; no capture, no daemon.
    /// Prints the worker's events (`--events`) and a summary JSON line
    /// (performance and end-to-end anchor checks; counts only).
    LiveSpeakersReplay {
        #[arg(long)]
        pcm: PathBuf,
        #[arg(long, default_value_t = 16_000)]
        rate: u32,
        /// `system` or `mic`.
        #[arg(long, default_value = "system")]
        track: String,
        /// 0: as fast as possible; 1: real time.
        #[arg(long, default_value_t = 1.0)]
        pace: f64,
        /// Synthetic device clock deviation (ppm).
        #[arg(long, default_value_t = 0.0)]
        drift_ppm: f64,
        /// Insert a pause after this many seconds of audio…
        #[arg(long)]
        pause_at_s: Option<f64>,
        /// …lasting this long.
        #[arg(long, default_value_t = 0.0)]
        pause_s: f64,
        #[arg(long)]
        window_s: Option<f64>,
        #[arg(long)]
        hop_s: Option<f64>,
        /// Folder for the synthetic journal (default: a new temporary one,
        /// removed afterwards).
        #[arg(long)]
        journal_root: Option<PathBuf>,
        #[arg(long)]
        events: bool,
    },
    Retention {
        #[arg(long = "meeting")]
        meetings: Vec<String>,
    },
    #[command(hide = true)]
    RetentionPublications {
        #[arg(required = true)]
        publications: Vec<String>,
    },
}
pub fn main() -> ExitCode {
    match run(Args::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("worker failed ({})", e.code());
            ExitCode::FAILURE
        }
    }
}

/// Send retained-file notices to the agent's inherited stderr. Ordinary
/// progress continues through the worker's JSON job events on stdout.
struct KeptAudioNotes;

impl broscribe_pipeline::ProgressSink for KeptAudioNotes {
    fn say(&self, _: std::fmt::Arguments<'_>) {}

    fn kept_audio(&self, path: &Path, reason: &str) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "{} stays in place. {reason}",
            path.display()
        );
    }
}

fn run(args: Args) -> broscribe_core::Result<()> {
    let native_paths = NativePlatform::paths();
    let mut paths = resolve_paths(native_paths.as_ref())?;
    let lease = broscribe_core::maintenance::ModeLease::acquire_with_claims(
        &paths.data_dir,
        broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
        Some(&native_paths.profile_claims()),
    )?;
    lease.require_normal()?;
    paths.cache_dir =
        broscribe_core::maintenance::profile_storage(&paths.data_dir, &paths.cache_dir);
    let _ = NativePlatform::process_priority()
        .set_current_process(broscribe_platform::PriorityClass::Utility);
    if matches!(args.command, Command::Dictate) {
        return crate::dictation::run(&paths.data_dir);
    }
    let read_config = || load_config(&args.command, &paths.data_dir, &mut std::io::stdout());
    let explicit_library = args.library.is_some() || paths.library_from_env.is_some();
    let config = if explicit_library && matches!(args.command, Command::RunOne { .. }) {
        None
    } else {
        Some(read_config()?)
    };
    let root = paths.library(
        args.library.as_deref(),
        config.as_ref().and_then(|config| config.library.as_deref()),
    );
    let run_one_id = match &args.command {
        Command::RunOne { job_id } => Some(JobId::parse(job_id)?),
        _ => None,
    };
    let translation = run_one_id.as_ref().is_some_and(|id| {
        Queue::open_existing(&root)
            .ok()
            .flatten()
            .and_then(|queue| queue.get(id).ok())
            .is_some_and(|job| job.kind == TRANSLATE_KIND)
    });
    let mut config = match config {
        Some(config) => config,
        // The translation runner reads its own settings after checking the receipt.
        None if translation => Config::default(),
        None => read_config()?,
    };
    let lib = Library::open(root)?
        .with_cleanup_profile(&paths.data_dir)
        .with_playback_cache(&broscribe_platform::stable_path(&paths.cache_dir))
        .with_managed_media_roots([
            paths.data_dir.clone(),
            paths.cache_dir.clone(),
            native_paths.data_dir(),
            native_paths.cache_dir(),
        ]);
    let probe = NativePlatform::process_probe();
    match args.command {
        Command::Dictate => unreachable!("dictation uses no meeting library"),
        Command::Live { session_id: _ } => {
            let mut out = std::io::stdout();
            let (provider, live) = live_settings(&mut out, &paths.data_dir, &mut config.profile)?;
            let (mut vad, asr) = crate::load_live_models(&mut out, &live, || {
                Ok((
                    provider.load_vad(&config.profile.vad)?,
                    provider.load_live(&live)?,
                ))
            })
            .map_err(|e| live_failed(&mut out, LiveStage::Load, e))?;
            crate::live(
                &mut std::io::stdin().lock(),
                &mut std::io::stdout().lock(),
                &mut *vad,
                &asr,
                &live,
            )
        }
        Command::LiveSpeakers { session_id } => {
            let mut input = std::io::BufReader::new(std::io::stdin());
            let start = crate::speakers::read_start(&mut input)?;
            if start.session_id != session_id {
                return Err(broscribe_core::Error::InvalidInput(
                    "live speakers start names another session".into(),
                ));
            }
            let mut out = std::io::stdout();
            let provider = live_speakers_settings(&mut out, &paths.data_dir, &mut config.profile)?;
            let (diarizer, embedder) = crate::speakers::load_models(
                &mut out,
                &config.profile.diarization,
                &config.profile.speaker_embedding,
                || {
                    Ok((
                        provider.load_diarizer(
                            &config.profile.diarization,
                            &config.profile.speaker_embedding,
                        )?,
                        provider.load_speaker_embedder(&config.profile.speaker_embedding)?,
                    ))
                },
            )
            .map_err(|e| live_speakers_failed(&mut out, LiveStage::Load, e))?;
            let mut evidence = broscribe_pipeline::live_identity::LibraryEvidence::new(
                lib.clone(),
                Some(paths.data_dir.clone()),
                config.profile.speaker_embedding.clone(),
            );
            crate::speakers::run(
                &start,
                Box::new(input),
                Box::new(out),
                &broscribe_pipeline::live_identity::SpeakerModels {
                    diarizer: &diarizer,
                    embedder: &embedder,
                },
                (
                    config.profile.diarization.as_str(),
                    config.profile.speaker_embedding.as_str(),
                ),
                &mut evidence,
            )
        }
        Command::LiveSpeakersReplay {
            pcm,
            rate,
            track,
            pace,
            drift_ppm,
            pause_at_s,
            pause_s,
            window_s,
            hop_s,
            journal_root,
            events,
        } => {
            let track = match track.as_str() {
                "system" => broscribe_ipc::Track::System,
                "mic" => broscribe_ipc::Track::Mic,
                _ => {
                    return Err(broscribe_core::Error::InvalidInput(
                        "--track is system or mic".into(),
                    ));
                }
            };
            let provider = SherpaProvider::from_data_dir(&paths.data_dir)?;
            provider.registry().migrate_profile(&mut config.profile);
            let diarizer = provider.load_diarizer(
                &config.profile.diarization,
                &config.profile.speaker_embedding,
            )?;
            let embedder = provider.load_speaker_embedder(&config.profile.speaker_embedding)?;
            let mut evidence = broscribe_pipeline::live_identity::LibraryEvidence::new(
                lib.clone(),
                Some(paths.data_dir.clone()),
                config.profile.speaker_embedding.clone(),
            );
            crate::speakers::replay_file(
                &crate::speakers::ReplayFile {
                    pcm,
                    rate,
                    track,
                    pace,
                    drift_ppm,
                    pause: pause_at_s.map(|at| (at, pause_s)),
                    window_s,
                    hop_s,
                    journal_root,
                    events,
                },
                &broscribe_pipeline::live_identity::SpeakerModels {
                    diarizer: &diarizer,
                    embedder: &embedder,
                },
                &mut evidence,
                &mut std::io::stdout().lock(),
            )
        }
        Command::RunOne { .. } | Command::RecoverMoves => {
            let provider = if run_one_id.is_none() {
                broscribe_models::Registry::builtin()?.migrate_profile(&mut config.profile);
                None
            } else if translation {
                Some(SherpaProvider::new(
                    broscribe_models::Registry::builtin()?,
                    &paths.data_dir,
                ))
            } else {
                let provider = SherpaProvider::from_data_dir(&paths.data_dir)?;
                provider.registry().migrate_profile(&mut config.profile);
                Some(provider)
            };
            let decoders = NativePlatform::decoder_chain();
            let execution = ExecutionContext::new(
                NativePlatform::process_tree_control(),
                NativePlatform::trust_store(),
            );
            let env = broscribe_pipeline::Env {
                lib: &lib,
                config: &config,
                decoders: &decoders,
                probe: probe.as_ref(),
                execution: &execution,
                progress: Some(&KeptAudioNotes),
            };
            let secrets = std::sync::Arc::from(NativePlatform::secret_store(&paths.data_dir));
            let opts = broscribe_pipeline::worker::WorkerOptions {
                cache_dir: paths.cache_dir,
                once: true,
                encoder: NativePlatform::audio_encoder(),
                calendar_authority: std::sync::Arc::from(NativePlatform::calendar_authority(
                    &paths.data_dir,
                )),
                data_dir: paths.data_dir,
                secrets,
            };
            let result = if let Some((id, provider)) = run_one_id.zip(provider) {
                broscribe_pipeline::worker::work_job(&env, &provider, &opts, &id, &mut |event| {
                    use std::io::Write;
                    let mut out = std::io::stdout().lock();
                    if serde_json::to_writer(&mut out, event).is_ok() {
                        let _ = writeln!(out);
                        let _ = out.flush();
                    }
                })?
            } else {
                broscribe_pipeline::worker::recover_interrupted_moves(&env, &opts)?
            };
            if let Err(e) = broscribe_pipeline::vectors::refresh_completed(
                &lib,
                &result,
                &opts.data_dir,
                opts.secrets.as_ref(),
                &execution,
            ) {
                eprintln!("note: search vectors not updated ({})", e.code());
            }
            if result.failed > 0 {
                return Err(broscribe_core::Error::Internal("job failed".into()));
            }
            Ok(())
        }
        Command::Retention { meetings } => {
            let meetings = if meetings.is_empty() {
                None
            } else {
                Some(
                    meetings
                        .iter()
                        .map(|id| broscribe_core::MeetingId::parse(id))
                        .collect::<broscribe_core::Result<Vec<_>>>()?,
                )
            };
            broscribe_pipeline::retention::apply_current(
                &lib,
                &paths.data_dir,
                probe.as_ref(),
                &broscribe_pipeline::retention::RetentionOptions {
                    meetings,
                    cache_dir: Some(paths.cache_dir),
                    ..Default::default()
                },
            )?;
            Ok(())
        }
        Command::RetentionPublications { publications } => {
            let publications = publications
                .iter()
                .map(|value| serde_json::from_str::<TranscriptRevision>(value))
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|error| Error::InvalidInput(format!("transcript revision: {error}")))?;
            broscribe_pipeline::retention::apply_publications(
                &lib,
                &paths.data_dir,
                probe.as_ref(),
                &publications,
                &paths.cache_dir,
            )?;
            Ok(())
        }
    }
}

/// Where a live worker failed.
#[derive(Clone, Copy)]
enum LiveStage {
    /// Its settings: the config, the model registry and the profile's live
    /// and VAD models, all checked before any model loads.
    Settings,
    /// Loading the checked models.
    Load,
}

/// The terminal problem of a live worker failure, by stage and error kind;
/// `None`: a crash the daemon restarts (I/O, decoding, inference, …).
fn live_terminal(stage: LiveStage, e: &Error) -> Option<WorkerProblem> {
    match (stage, e) {
        (_, Error::ModelMissing(_)) => Some(WorkerProblem::ModelMissing),
        (
            LiveStage::Settings,
            Error::InvalidInput(_)
            | Error::Unsupported(_)
            | Error::Schema(_)
            | Error::NotConfigured(_),
        ) => Some(WorkerProblem::InvalidSettings),
        _ => None,
    }
}

/// Ends a live worker on `e`. A terminal failure first writes the
/// [`LiveEvent::Unavailable`] line on `out`, so the daemon shows the
/// preview unavailable instead of restarting a worker that cannot run.
fn live_failed(out: &mut dyn Write, stage: LiveStage, e: Error) -> Error {
    if let Some(reason) = live_terminal(stage, &e)
        && let Ok(line) = (LiveEvent::Unavailable { reason }).to_line()
    {
        // Best effort: a daemon that misses it still sees the exit.
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }
    e
}

/// Ends a live-speakers worker on `e`, writing [`SpeakersEvent::Unavailable`]
/// for terminal failures so the daemon stops restarting it.
fn live_speakers_failed(out: &mut dyn Write, stage: LiveStage, e: Error) -> Error {
    if let Some(reason) = live_terminal(stage, &e)
        && let Ok(line) = (SpeakersEvent::Unavailable { reason }).to_line()
    {
        let _ = writeln!(out, "{line}").and_then(|()| out.flush());
    }
    e
}

/// The config. A live worker whose config cannot be used ends as
/// [`live_failed`] / [`live_speakers_failed`] does at its settings stage.
fn load_config(command: &Command, data_dir: &Path, out: &mut dyn Write) -> Result<Config> {
    Config::load(data_dir).map_err(|e| match command {
        Command::Live { .. } => live_failed(out, LiveStage::Settings, e),
        Command::LiveSpeakers { .. } => live_speakers_failed(out, LiveStage::Settings, e),
        _ => e,
    })
}

fn require_sherpa_model(registry: &broscribe_models::Registry, id: &str, role: Role) -> Result<()> {
    let entry = registry.require(id)?;
    if !entry.has_role(role) {
        return Err(Error::InvalidInput(format!(
            "model {} does not have the {role:?} role",
            entry.id
        )));
    }
    if entry.runtime != broscribe_models::sherpa::RUNTIME {
        return Err(Error::Unsupported(format!(
            "model {} runs on `{}`, not `{}`",
            entry.id,
            entry.runtime,
            broscribe_models::sherpa::RUNTIME
        )));
    }
    Ok(())
}

/// The live worker's settings stage, before any model loads: the model
/// registry (with the user's `models.toml`), the profile's declared live
/// model (never another one picked because it happens to be installed) and
/// its VAD model, checked for the role and runtime loading needs. Returns
/// the provider and the live model's ID; a failure ends the worker as
/// [`live_failed`] does.
fn live_settings(
    out: &mut dyn Write,
    data_dir: &Path,
    profile: &mut Profile,
) -> Result<(SherpaProvider, String)> {
    resolve_live(data_dir, profile).map_err(|e| live_failed(out, LiveStage::Settings, e))
}

fn resolve_live(data_dir: &Path, profile: &mut Profile) -> Result<(SherpaProvider, String)> {
    let provider = SherpaProvider::from_data_dir(data_dir)?;
    let registry = provider.registry();
    registry.migrate_profile(profile);
    registry.require_as(&profile.vad, Role::Vad)?;
    let live = registry.live_model(profile)?.id.clone();
    Ok((provider, live))
}

/// The live-speakers worker's settings stage: checks the registry and the
/// profile's diarization and speaker-embedding models before loading them.
fn live_speakers_settings(
    out: &mut dyn Write,
    data_dir: &Path,
    profile: &mut Profile,
) -> Result<SherpaProvider> {
    resolve_live_speakers(data_dir, profile)
        .map_err(|e| live_speakers_failed(out, LiveStage::Settings, e))
}

fn resolve_live_speakers(data_dir: &Path, profile: &mut Profile) -> Result<SherpaProvider> {
    let provider = SherpaProvider::from_data_dir(data_dir)?;
    let registry = provider.registry();
    registry.migrate_profile(profile);
    require_sherpa_model(registry, &profile.diarization, Role::Diarization)?;
    require_sherpa_model(registry, &profile.speaker_embedding, Role::SpeakerEmbedding)?;
    Ok(provider)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events(out: &[u8]) -> Vec<LiveEvent> {
        std::str::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| LiveEvent::parse(l).unwrap())
            .collect()
    }

    fn unavailable(reason: WorkerProblem) -> Option<LiveEvent> {
        Some(LiveEvent::Unavailable { reason })
    }

    /// The settings stage over a synthetic data folder and `profile`: the
    /// error code and the last line the worker wrote.
    fn settings(data_dir: &Path, profile: &Profile) -> (&'static str, Option<LiveEvent>) {
        let mut out = Vec::new();
        let mut profile = profile.clone();
        let err = live_settings(&mut out, data_dir, &mut profile)
            .map(|_| ())
            .unwrap_err();
        (err.code(), events(&out).pop())
    }

    #[test]
    fn a_missing_live_model_ends_with_the_terminal_unavailable_line() {
        let mut out = Vec::new();
        let err = crate::load_live_models(&mut out, "live-m", || -> Result<()> {
            Err(Error::ModelMissing("live-m is not installed".into()))
        })
        .map_err(|e| live_failed(&mut out, LiveStage::Load, e))
        .unwrap_err();
        assert_eq!(err.code(), "model_missing");
        assert_eq!(events(&out).pop(), unavailable(WorkerProblem::ModelMissing));
    }

    /// Loading failures other than a missing model, and settings that
    /// could not be read for a transient reason, are crashes the daemon
    /// retries: no terminal line.
    #[test]
    fn other_failures_stay_crashes() {
        for (stage, e) in [
            (LiveStage::Load, Error::Inference("synthetic".into())),
            (LiveStage::Load, Error::InvalidInput("synthetic".into())),
            (
                LiveStage::Settings,
                Error::io("reading", std::io::Error::other("synthetic")),
            ),
        ] {
            let mut out = Vec::new();
            let code = e.code();
            assert_eq!(live_failed(&mut out, stage, e).code(), code);
            assert!(events(&out).is_empty(), "{code}");
        }
    }

    /// A hand-edited profile whose live or VAD setting cannot run ends the
    /// worker as invalid settings; an unlisted ASR model as missing.
    #[test]
    fn hand_edited_profiles_end_the_worker_with_their_terminal_problem() {
        let tmp = tempfile::tempdir().unwrap();
        let default = Config::default().profile;
        let vad_as_asr = Profile {
            asr: default.vad.clone(),
            ..default.clone()
        };
        assert_eq!(
            settings(tmp.path(), &vad_as_asr),
            ("invalid_input", unavailable(WorkerProblem::InvalidSettings))
        );
        let asr_as_vad = Profile {
            vad: default.asr.clone(),
            ..default.clone()
        };
        assert_eq!(
            settings(tmp.path(), &asr_as_vad),
            ("invalid_input", unavailable(WorkerProblem::InvalidSettings))
        );
        let unlisted = Profile {
            asr: "not-a-model".into(),
            ..default.clone()
        };
        assert_eq!(
            settings(tmp.path(), &unlisted),
            ("model_missing", unavailable(WorkerProblem::ModelMissing))
        );
        let mut out = Vec::new();
        let mut ok_profile = default.clone();
        let (_, live) = live_settings(&mut out, tmp.path(), &mut ok_profile).unwrap();
        assert!(!live.is_empty());
        assert!(out.is_empty());

        let mut webrtc_profile = Profile {
            vad: "webrtc-vad".into(),
            ..default
        };
        let mut out = Vec::new();
        let (provider, live) = live_settings(&mut out, tmp.path(), &mut webrtc_profile).unwrap();
        assert!(!live.is_empty());
        assert!(out.is_empty());
        assert!(provider.load_vad(&webrtc_profile.vad).is_ok());
    }

    /// An unreadable config or user model registry ends the live worker as
    /// invalid settings; other commands only fail.
    #[test]
    fn unusable_config_files_end_the_live_worker_as_invalid_settings() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(Config::path(tmp.path()), "profile = [[[").unwrap();
        let live = Command::Live {
            session_id: "synthetic".into(),
        };
        let mut out = Vec::new();
        let err = load_config(&live, tmp.path(), &mut out).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert_eq!(
            events(&out).pop(),
            unavailable(WorkerProblem::InvalidSettings)
        );
        let mut out = Vec::new();
        let speakers = Command::LiveSpeakers {
            session_id: "synthetic".into(),
        };
        let err = load_config(&speakers, tmp.path(), &mut out).unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert_eq!(
            speaker_events(&out).pop(),
            Some(SpeakersEvent::Unavailable {
                reason: WorkerProblem::InvalidSettings
            })
        );
        let mut out = Vec::new();
        let retention = Command::Retention {
            meetings: Vec::new(),
        };
        load_config(&retention, tmp.path(), &mut out).unwrap_err();
        assert!(out.is_empty());

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("models.toml"), "[[[").unwrap();
        assert_eq!(
            settings(tmp.path(), &Config::default().profile),
            ("invalid_input", unavailable(WorkerProblem::InvalidSettings))
        );
    }

    fn speaker_events(out: &[u8]) -> Vec<SpeakersEvent> {
        std::str::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| SpeakersEvent::parse(l).unwrap())
            .collect()
    }

    #[test]
    fn missing_or_invalid_live_speaker_models_emit_terminal_unavailable_line() {
        let mut out = Vec::new();
        let err = crate::speakers::load_models(&mut out, "d", "e", || -> Result<()> {
            Err(Error::ModelMissing("d is not installed".into()))
        })
        .map_err(|e| live_speakers_failed(&mut out, LiveStage::Load, e))
        .unwrap_err();
        assert_eq!(err.code(), "model_missing");
        assert_eq!(
            speaker_events(&out).pop(),
            Some(SpeakersEvent::Unavailable {
                reason: WorkerProblem::ModelMissing
            })
        );

        let tmp = tempfile::tempdir().unwrap();
        let default = Config::default().profile;
        let mut wrong_role = Profile {
            diarization: default.vad.clone(),
            ..default.clone()
        };
        let mut out = Vec::new();
        let err = live_speakers_settings(&mut out, tmp.path(), &mut wrong_role)
            .map(|_| ())
            .unwrap_err();
        assert_eq!(err.code(), "invalid_input");
        assert_eq!(
            speaker_events(&out).pop(),
            Some(SpeakersEvent::Unavailable {
                reason: WorkerProblem::InvalidSettings
            })
        );

        let mut unlisted = Profile {
            speaker_embedding: "not-a-model".into(),
            ..default
        };
        let mut out = Vec::new();
        let err = live_speakers_settings(&mut out, tmp.path(), &mut unlisted)
            .map(|_| ())
            .unwrap_err();
        assert_eq!(err.code(), "model_missing");
        assert_eq!(
            speaker_events(&out).pop(),
            Some(SpeakersEvent::Unavailable {
                reason: WorkerProblem::ModelMissing
            })
        );
    }
}
