//! Measures the live-speakers analysis on a recording, without capture or
//! daemon: raw mono little-endian f32 PCM is written into a synthetic journal
//! block by block and analysed with the profile's models. Prints the worker's
//! events (`--events`) and a summary JSON line (performance and end-to-end
//! anchor checks; counts only).
//!
//! `cargo run --release -p broscribe-worker --example live_speakers_replay --
//! --library <tmp> --pcm <f32le>`

use std::io::Write as _;
use std::path::PathBuf;

use broscribe_core::config::Config;
use broscribe_core::maintenance::ModeLease;
use broscribe_core::{Error, Library, Result};
use broscribe_models::SherpaProvider;
use broscribe_pipeline::live_identity::{LibraryEvidence, ReplayOptions, SpeakerModels, replay};
use broscribe_platform_native::NativePlatform;
use clap::Parser;

#[derive(Parser)]
struct Args {
    #[arg(long)]
    library: Option<PathBuf>,
    #[arg(long)]
    pcm: PathBuf,
    #[arg(long, default_value_t = 16_000)]
    rate: u32,
    /// Replay the microphone track instead of the system track.
    #[arg(long)]
    mic: bool,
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
    #[arg(long)]
    events: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let native_paths = NativePlatform::paths();
    let paths = broscribe_platform::resolve_paths(native_paths.as_ref())?;
    let lease = ModeLease::acquire_with_claims(
        &paths.data_dir,
        ModeLease::DEFAULT_WAIT,
        Some(&native_paths.profile_claims()),
    )?;
    lease.require_normal()?;
    // As the worker does, so the times compare.
    let _ = NativePlatform::process_priority()
        .set_current_process(broscribe_platform::PriorityClass::Utility);
    let config = Config::load(&paths.data_dir)?;
    let library = Library::open(paths.library(args.library.as_deref(), config.library.as_deref()))?;
    let mut profile = config.profile;

    let bytes = std::fs::read(&args.pcm).map_err(|e| Error::io_at(&args.pcm, e))?;
    let (samples, []) = bytes.as_chunks::<4>() else {
        return Err(Error::InvalidInput(
            "PCM must be little-endian f32 samples".into(),
        ));
    };
    let pcm: Vec<f32> = samples.iter().map(|b| f32::from_le_bytes(*b)).collect();

    let provider = SherpaProvider::from_data_dir(&paths.data_dir)?;
    provider.registry().migrate_profile(&mut profile);
    let diarizer = provider.load_diarizer(&profile.diarization, &profile.speaker_embedding)?;
    let embedder = provider.load_speaker_embedder(&profile.speaker_embedding)?;
    let mut evidence =
        LibraryEvidence::new(library, Some(paths.data_dir), profile.speaker_embedding);

    let journal = tempfile::tempdir().map_err(|e| Error::io_at(&std::env::temp_dir(), e))?;
    let mut options = ReplayOptions::new(journal.path().to_owned(), args.rate);
    if args.mic {
        options.track = broscribe_ipc::Track::Mic;
    }
    options.pace = args.pace;
    options.drift_ppm = args.drift_ppm;
    options.pause = args.pause_at_s.map(|at| (at, args.pause_s));
    if let Some(window) = args.window_s {
        options.settings.window_s = window;
    }
    if let Some(hop) = args.hop_s {
        options.settings.hop_s = hop;
    }
    let output = |e: std::io::Error| Error::Internal(format!("replay output: {e}"));
    let mut out = std::io::stdout().lock();
    let summary = replay(
        &pcm,
        &options,
        &SpeakerModels {
            diarizer: &diarizer,
            embedder: &embedder,
        },
        &mut evidence,
        &mut |event| {
            if args.events {
                let line = event
                    .to_line()
                    .map_err(|e| Error::Internal(e.to_string()))?;
                writeln!(out, "{line}").map_err(output)?;
            }
            Ok(())
        },
    )?;
    let mut summary = serde_json::to_value(&summary)
        .map_err(|e| Error::Internal(format!("replay summary: {e}")))?;
    summary["type"] = "summary".into();
    writeln!(out, "{summary}").map_err(output)
}
