//! Local benchmark commands. Each candidate runs in a fresh child process;
//! hypotheses travel only through its stdout pipe, never through argv or logs.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use broscribe_core::{Error, Result};
use broscribe_pipeline::Env;
use broscribe_pipeline::bench::metrics::Metric;
use broscribe_pipeline::bench::worker::{WorkerOptions, WorkerReport, run_worker};
use broscribe_pipeline::bench::{self, RunOptions, WorkerRequest};
use broscribe_platform_native::NativePlatform;
use clap::{Args, Subcommand};

use crate::args::parse_clock;
use crate::{Ctx, to_value};

#[derive(Debug, Subcommand)]
pub(crate) enum BenchCmd {
    /// Build a local labelled set from meeting excerpts.
    Excerpt {
        #[command(subcommand)]
        action: ExcerptCmd,
    },
    /// Compare active, default or '+'-joined model IDs. Append
    /// @<preserve|en|auto>:<empty|approved> to control recognition, for
    /// example whisper-large-v3-turbo@en:empty. Approved terms come from
    /// the set's vocabulary array. No suffix keeps saved settings.
    Run(RunArgs),
    /// Internal child process: emit exactly one worker JSON report.
    #[command(hide = true)]
    Worker(WorkerArgs),
}

#[derive(Debug, Subcommand)]
pub(crate) enum ExcerptCmd {
    /// Copy this range's transcript as a reference to correct by hand.
    Add {
        meeting: String,
        /// Seconds, mm:ss or hh:mm:ss.
        from: String,
        /// Seconds, mm:ss or hh:mm:ss.
        to: String,
        #[arg(long)]
        set: String,
    },
}

#[derive(Debug, Args)]
pub(crate) struct RunArgs {
    #[arg(required = true, num_args = 1..)]
    candidates: Vec<String>,
    #[arg(long)]
    set: String,
    /// Speaker hints for references, or only for fitting with --calibrate.
    #[arg(long)]
    manifest: Option<PathBuf>,
    /// Fit run-local thresholds on a disjoint manifest. Leaves the library and config unchanged.
    #[arg(long, requires = "manifest")]
    calibrate: bool,
}

#[derive(Debug, Args)]
pub(crate) struct WorkerArgs {
    #[arg(long)]
    candidate: String,
    #[arg(long)]
    set: String,
    #[arg(long)]
    manifest: Option<PathBuf>,
    #[arg(long, requires = "manifest")]
    calibrate_only: bool,
    #[arg(long)]
    thresholds: Option<String>,
}

impl BenchCmd {
    pub(crate) fn startup_error(&self, error: Error, stage: &str) -> Error {
        if matches!(self, Self::Run(_)) {
            Error::Service {
                code: error.code(),
                message: stage.into(),
            }
        } else {
            error
        }
    }
}

pub(super) fn dispatch(ctx: &mut Ctx<'_>, action: BenchCmd) -> Result<()> {
    let config = ctx
        .config()
        .map_err(|e| action.startup_error(e, "cannot load benchmark configuration"))?;
    let lib = ctx
        .library_existing(&config)
        .map_err(|e| action.startup_error(e, "cannot open benchmark library"))?;
    let env = Env {
        lib: &lib,
        config: &config,
        decoders: &ctx.deps.decoder,
        probe: ctx.deps.process.as_ref(),
        progress: Some(ctx.pipeline_progress()),
        execution: &ctx.deps.execution,
    };
    match action {
        BenchCmd::Excerpt {
            action:
                ExcerptCmd::Add {
                    meeting,
                    from,
                    to,
                    set,
                },
        } => {
            let added = bench::add_excerpt(
                &env,
                ctx.data_dir(),
                &set,
                &super::meeting_id(&meeting)?,
                parse_clock(&from)?,
                parse_clock(&to)?,
            )?;
            for note in &added.notes {
                ctx.note(note);
            }
            ctx.emit(to_value(&added)?, |out| {
                writeln!(
                    out,
                    "Added {} to set {} ({:.1}–{:.1} s, {} reference words).",
                    added.excerpt_id, added.set, added.start, added.end, added.reference_words
                )?;
                writeln!(
                    out,
                    "Review both reference_text and any reference_words in set.json before setting reference_checked to true."
                )
            })
        }
        BenchCmd::Run(args) => {
            let executable = std::env::current_exe()
                .map_err(|e| Error::io("locating the benchmark executable", e))?;
            let library = std::path::absolute(ctx.library_path(&config).0)
                .map_err(|error| Error::io("resolving benchmark library", error))?;
            let data = ctx.data_dir().to_path_buf();
            let data_override = ctx.paths.data_dir_overridden.then_some(data.as_path());
            let mut launch = |request: &WorkerRequest| {
                let output = worker_command(&executable, &library, data_override, request)
                    .output()
                    .map_err(|e| Error::io("starting a benchmark worker", e))?;
                // On failure stdout may contain a partial hypothesis: never
                // include it in an error or store it in the results.
                if !output.status.success() {
                    return Err(Error::Internal(format!(
                        "bench worker exited with {}",
                        output.status
                    )));
                }
                decode_report(&output.stdout, &request.candidate)
            };
            let result = bench::run(
                &env,
                &data,
                &RunOptions {
                    set: args.set,
                    candidates: args.candidates,
                    manifest: args.manifest,
                    calibrate: args.calibrate,
                },
                &mut launch,
            )?;
            ctx.emit(to_value(&result)?, |out| {
                writeln!(out, "Candidate\tHistorical WER\tDER\tJER\tClusters/speaker\tNaming\tEstimated fixes/meeting\tSeconds\tPeak bytes")?;
                for candidate in &result.results.candidates {
                    let Some(m) = &candidate.metrics else {
                        writeln!(out, "{}\tunavailable: {}", candidate.candidate,
                            candidate.error.as_deref().unwrap_or("worker failed"))?;
                        continue;
                    };
                    writeln!(out, "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                        candidate.candidate, figure(&m.wer), figure(&m.der), figure(&m.jer),
                        figure(&m.clusters_per_true_speaker), figure(&m.naming_accuracy),
                        figure(&m.estimated_manual_fixes_per_meeting),
                        figure(&m.time_to_transcript_s), figure(&m.peak_rss_bytes))?;
                    writeln!(out, "  Naming and estimated fixes cover {} of {} excerpts.", m.naming_excerpts, result.results.excerpts)?;
                    let degraded = candidate.excerpts.iter().filter(|e| e.degraded_voiceprints).count();
                    if degraded > 0 {
                        writeln!(out, "  Degraded voiceprints in {degraded} excerpts. Naming, estimated fixes and publication preview unavailable there.")?;
                    }
                    let incomplete = candidate.excerpts.iter().filter(|e| e.incomplete_source_hashes).count();
                    if incomplete > 0 {
                        writeln!(out, "  Missing source hashes in {incomplete} excerpts. Naming and publication preview unavailable there. Use --handling reference for multi-source imports.")?;
                    }
                    let unverified: Vec<_> = candidate.excerpts.iter()
                        .filter(|e| e.paired_mic_without_me_verification)
                        .map(|e| e.id.as_str()).collect();
                    if !unverified.is_empty() {
                        writeln!(out, "  Mic + system without independent Me samples, calibration or enabled automatic naming in {} of {} excerpts ({}). Exclude these from the pilot. Retained echo can affect WER and speaker groups.",
                            unverified.len(), result.results.excerpts, unverified.join(", "))?;
                    }
                    if let Some(words) = &m.annotated {
                        let c = &words.counts;
                        writeln!(out,"  Track-aligned WER {} ({} of {} excerpts), {} omissions, {} substitutions, {} insertions, {} overlapping reference words.",
                            figure(&words.wer),m.annotated_excerpts,result.results.excerpts,c.edits.deletions,c.edits.substitutions,c.edits.insertions,c.overlap)?;
                        if let Some(view) = &c.displayed {
                            let a = view.recognized;
                            writeln!(out, "  Displayed voice on correct text — {} correct, {} wrong, {} absent, {} uncertain. Text and voice correct over all words {}.",
                                a.correct,a.wrong,a.absent,a.uncertain,figure(&words.displayed_text_and_voice))?;
                            if let Some([low, high]) = view.recognized_correct_range {
                                writeln!(out, "  Equally good speaker mappings give {low} to {high} correct attributions.")?;
                            }
                        } else {
                            writeln!(out, "  Displayed attribution unavailable.")?;
                        }
                    } else {
                        writeln!(out, "  Track and word metrics unavailable without checked annotations on matching tracks.")?;
                    }
                    if let Some(exec) = &m.execution {
                        writeln!(out, "  CPU seconds {}. Language condition verified {}. Initial vocabulary control verified {}.",
                            figure(&exec.cpu_s), exec.language_verified,exec.vocabulary_verified)?;
                        if !exec.cost_complete {
                            writeln!(out, "  Cost comparison inconclusive. Worker CPU seconds {}. Worker peak bytes {}.",
                                figure(&exec.worker_cpu_s), figure(&exec.worker_peak_rss_bytes))?;
                        }
                    }
                    if let Some(source) = &m.diarization_reference {
                        writeln!(out, "  Diarization reference: {source}; collar 0.25 s.")?;
                    }
                }
                writeln!(out, "Results saved locally.")
            })
        }
        BenchCmd::Worker(args) => {
            let usage = NativePlatform::resource_usage();
            let report = run_worker(
                &env,
                ctx.deps.models.as_ref(),
                ctx.data_dir(),
                &WorkerOptions {
                    set: args.set,
                    candidate: args.candidate,
                    manifest: args.manifest,
                    calibrate_only: args.calibrate_only,
                    thresholds: args
                        .thresholds
                        .as_deref()
                        .map(serde_json::from_str)
                        .transpose()
                        .map_err(|_| Error::InvalidInput("invalid benchmark thresholds".into()))?,
                },
                usage.as_ref(),
            )?;
            // A worker always emits JSON, even without the global --json.
            // It is an internal pipe protocol, not human output.
            ctx.emit_json(to_value(&report)?)
        }
    }
}

fn worker_command(
    executable: &Path,
    library: &Path,
    data_override: Option<&Path>,
    request: &WorkerRequest,
) -> Command {
    let mut command = Command::new(executable);
    command
        .arg("--json")
        .arg("--library")
        .arg(library)
        .args(["bench", "worker", "--set"])
        .arg(&request.set)
        .arg("--candidate")
        .arg(&request.candidate)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    match data_override {
        Some(data) => command.env(broscribe_platform::paths::ENV_DATA_DIR, data),
        None => command.env_remove(broscribe_platform::paths::ENV_DATA_DIR),
    };
    if let Some(manifest) = &request.manifest {
        command.arg("--manifest").arg(manifest);
    }
    if let Some(t) = request.thresholds {
        command
            .arg("--thresholds")
            .arg(serde_json::json!(t).to_string());
    }
    if request.calibrate_only {
        command.arg("--calibrate-only");
    }
    command
}

fn decode_report(bytes: &[u8], candidate: &str) -> Result<WorkerReport> {
    let report: WorkerReport = serde_json::from_slice(bytes)
        // serde's data errors may quote transcript text: report no raw data.
        .map_err(|_| Error::Internal("bench worker returned an invalid JSON report".into()))?;
    report.check(candidate)?;
    Ok(report)
}

fn figure(metric: &Metric) -> String {
    match metric {
        Metric::Value { value, .. } => format!("{value:.3}"),
        Metric::Unavailable { unavailable } => format!("unavailable ({unavailable})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Deps;
    use crate::cli::Cli;
    use broscribe_core::schema::{self, Meeting, Segment, Source};
    use broscribe_core::{Library, MeetingId};
    use broscribe_platform::paths::resolve_paths_from;
    use clap::Parser;
    use std::ffi::OsString;

    #[test]
    fn bench_grammar_requires_set_candidates_and_calibration_manifest() {
        for args in [
            vec!["broscribe", "bench", "run", "active", "--set", "synthetic"],
            vec![
                "broscribe",
                "bench",
                "run",
                "whisper-large-v3-turbo@en:empty",
                "whisper-large-v3-turbo@en:approved",
                "--set",
                "synthetic",
            ],
            vec![
                "broscribe",
                "bench",
                "run",
                "active",
                "wespeaker-resnet34-lm",
                "--set",
                "synthetic",
                "--manifest",
                "hints.json",
                "--calibrate",
            ],
            vec![
                "broscribe",
                "bench",
                "excerpt",
                "add",
                "m-000001",
                "00:01",
                "00:03",
                "--set",
                "synthetic",
            ],
        ] {
            Cli::try_parse_from(args).unwrap();
        }
        for args in [
            vec!["broscribe", "bench", "run", "--set", "synthetic"],
            vec!["broscribe", "bench", "run", "active"],
            vec![
                "broscribe",
                "bench",
                "run",
                "active",
                "--set",
                "synthetic",
                "--calibrate",
            ],
        ] {
            assert!(Cli::try_parse_from(args).is_err());
        }
    }

    #[test]
    fn invalid_worker_report_does_not_disclose_transcript() {
        let error =
            decode_report(br#"{"text":"synthetic confidential phrase"}"#, "active").unwrap_err();
        assert!(!error.to_string().contains("confidential"));
    }

    #[test]
    fn bench_excerpt_json_and_worker_protocol_through_cli() {
        let temp = tempfile::tempdir().unwrap();
        let deps = Deps::fake(temp.path());
        let paths = resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        let lib = Library::open(&paths.default_library_dir).unwrap();
        let mut meeting = Meeting::new(
            MeetingId::parse("m-000001").unwrap(),
            Source::Import,
            schema::now(),
        );
        meeting.duration_s = 5.0;
        meeting.segments.push(Segment {
            original_text: None,
            speech_overlap: Vec::new(),
            id: 0,
            track: "t0".into(),
            speaker: None,
            start: 0.0,
            end: 2.0,
            text: "synthetic reference".into(),
            words: vec![],
        });
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let invoke = |args: &[&str]| {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let argv = std::iter::once("broscribe")
                .chain(args.iter().copied())
                .map(OsString::from)
                .collect();
            let code = crate::run_isolated(argv, &deps, &mut out, &mut err);
            assert_eq!(
                code,
                0,
                "{}{}",
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&err)
            );
            out
        };
        let bytes = invoke(&[
            "--json",
            "bench",
            "excerpt",
            "add",
            "m-000001",
            "0",
            "3",
            "--set",
            "synthetic",
        ]);
        let added: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(added["reference_words"], 2);
        assert!(!String::from_utf8_lossy(&bytes).contains("synthetic reference"));
        let set = bench::load_set(&paths.data_dir, "synthetic").unwrap();
        assert_eq!(
            set.excerpts[0].reference_text.as_deref(),
            Some("synthetic reference")
        );
        assert!(!set.excerpts[0].reference_checked);
        // No recording: the worker still returns a valid report, with an
        // unavailable excerpt instead of fabricating a zero score.
        let bytes = invoke(&[
            "bench",
            "worker",
            "--candidate",
            "active",
            "--set",
            "synthetic",
        ]);
        let report = decode_report(&bytes, "active").unwrap();
        assert!(report.excerpts[0].error.is_some());
        assert!(report.peak_rss_bytes.is_some_and(|b| b > 0));
    }
}
