//! `doctor`: configuration, library, models, Me enrollment, decoders and
//! what this platform can do (design §4.1); `library check` and `library
//! repair`. Reports problems; exits 0 unless the checks themselves fail.
//!
//! Every read here changes nothing: no library, queue or index is created,
//! no retention, prune or repair runs. A capability the CLI cannot observe
//! is reported unknown, never as passing. `library repair` is the only
//! writer, and only in the scopes named with `--only` and `--yes`.

use std::collections::BTreeMap;

use broscribe_core::config::Config;
use broscribe_core::confirmation::{self, Preview};
use broscribe_core::index::{Index, IndexDatabase, IndexHealth, IndexRepairScope, VectorCache};
use broscribe_core::lifecycle;
use broscribe_core::ops;
use broscribe_core::queue::{PruneCriteria, PruneKeep, Queue};
use broscribe_core::{Error, Library, Result};
use broscribe_models::{Health, ModelStore, Registry};
use broscribe_platform::ProcessProbe;
use broscribe_platform::ffmpeg_decoder::FfmpegDecoder;
use broscribe_platform_native::NativePlatform;
use serde::Serialize;
use serde_json::{Value, json};

use super::diagnostics::{
    Agent, Availability, Capability, CapabilityName, Grant, Permission, Permissions, Runtime,
};
use super::models::{health_str, profile_models, role_names};
use crate::Ctx;
use crate::cli::RepairScopeArg;

/// What a check found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ok,
    Problem,
    /// Not observable from here: never counted as passing.
    Unknown,
}

impl State {
    fn of(ok: bool) -> Self {
        if ok { Self::Ok } else { Self::Problem }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Problem => "problem",
            Self::Unknown => "unknown",
        }
    }
}

struct Check {
    name: &'static str,
    state: State,
    /// Optional checks (ffmpeg, capabilities) never make the report fail.
    required: bool,
    detail: String,
}

impl Check {
    fn new(name: &'static str, ok: bool, detail: impl Into<String>) -> Self {
        Self {
            name,
            state: State::of(ok),
            required: true,
            detail: detail.into(),
        }
    }

    fn optional(name: &'static str, state: State, detail: impl Into<String>) -> Self {
        Self {
            name,
            state,
            required: false,
            detail: detail.into(),
        }
    }
}

/// A serializable enum's snake_case name (`unknown` if it has none).
fn name_of(value: impl Serialize) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".into())
}

fn count_by<T: Serialize>(items: impl IntoIterator<Item = T>) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(name_of(item)).or_insert(0) += 1;
    }
    counts
}

/// [`check_library`]'s findings: `clean` when nothing is pending or
/// unreadable (due deletions and finished jobs are not problems).
struct LibraryCheck {
    value: Value,
    clean: bool,
}

/// The read-only integrity check behind `doctor` (counts only) and
/// `library check` (`ids`: also the identifiers). Never names, titles or
/// paths; a part that cannot be read reports its error code.
fn check_library(
    lib: &Library,
    config: &Config,
    data_dir: &std::path::Path,
    cache_dir: Option<&std::path::Path>,
    probe: &dyn ProcessProbe,
    ids: bool,
    cli: &str,
) -> LibraryCheck {
    let root = lib.root();
    let mut clean = true;
    let index = Index::health_for(lib).map(|health| {
        let mut value = json!({
            "database": health.database,
            "rebuild": health.rebuild,
            "meetings": health.meetings.len(),
            "people": health.people.len(),
            "unreadable_folders": health.unreadable_folders.len(),
        });
        if ids {
            value["meeting_ids"] = json!(health.meetings);
            value["person_ids"] = json!(health.people);
            value["unreadable_folders"] = json!(health.unreadable_folders);
        }
        index_flags(&mut value, &health);
        let ok = !health.needs_maintenance();
        if !ok {
            value["repair"] = format!("{cli} library repair --only index --yes").into();
        }
        (value, ok)
    });
    let lifecycle = lifecycle::diagnose(lib, data_dir, probe).map(|d| {
        let pending = !d.pending_deletions.is_empty()
            || !d.pending_cleanups.is_empty()
            || d.unreadable_deletion_markers > 0
            || d.unaccounted_staged > 0
            || !d.pending_discards.is_empty()
            || !d.unpublished_meetings.is_empty()
            || d.unidentified_folders > 0
            || d.orphan_temp_files > 0;
        let mut value = json!({
            "pending_deletions": d.pending_deletions.len(),
            "pending_cleanups": d.pending_cleanups.len(),
            "deletion_stages": count_by(d.pending_deletions.iter().map(|p| p.stage)),
            "unreadable_deletion_markers": d.unreadable_deletion_markers,
            "unaccounted_staged": d.unaccounted_staged,
            "pending_discards": d.pending_discards.len(),
            "unpublished_meetings": d.unpublished_meetings.len(),
            "unidentified_folders": d.unidentified_folders,
            "orphan_temp_files": d.orphan_temp_files,
        });
        if ids {
            value["deletion_meeting_ids"] = json!(
                d.pending_deletions
                    .iter()
                    .map(|p| &p.meeting_id)
                    .collect::<Vec<_>>()
            );
            value["discard_session_ids"] = json!(d.pending_discards);
            value["pending_cleanup_targets"] = json!(d.pending_cleanups);
            value["unpublished_meeting_ids"] = json!(d.unpublished_meetings);
        }
        (value, !pending)
    });
    let identity = ops::identity_check(lib).map(|c| {
        let mut value = json!({
            "people": c.people,
            "samples": c.samples,
            "people_with_unusable_samples": c.unusable.len(),
            "unusable_samples": c.unusable.iter().map(|u| u.undecodable + u.non_finite).sum::<usize>(),
            "unreadable_voiceprints": c.unreadable_voiceprints.len(),
            "unreadable_live_sidecars": c.unreadable_live_sidecars.len(),
        });
        if ids {
            value["unusable"] = json!(c.unusable);
            value["unreadable_voiceprint_person_ids"] = json!(c.unreadable_voiceprints);
            value["unreadable_live_sidecar_session_ids"] = json!(c.unreadable_live_sidecars);
        }
        (value, c.is_clean())
    });
    let queue = Queue::open_existing(root).and_then(|queue| match queue {
        None => Ok((json!({ "present": false }), true)),
        Some(queue) => {
            let criteria = PruneCriteria {
                failed: true,
                ..PruneCriteria::default()
            };
            queue.prune_plan(probe, &criteria).map(|plan| {
                let unknown = |reason: PruneKeep| {
                    matches!(reason, PruneKeep::Unreadable | PruneKeep::NoRecord)
                };
                let mut value = json!({
                    "present": true,
                    "checked": plan.checked,
                    "removable_finished_jobs": plan.removed.len() + plan.remaining,
                    "empty_folders": plan.empty_folders,
                    "kept": count_by(plan.kept.iter().map(|k| k.reason)),
                });
                if ids {
                    value["unreadable_job_ids"] = json!(
                        plan.kept
                            .iter()
                            .filter(|k| unknown(k.reason))
                            .map(|k| &k.id)
                            .collect::<Vec<_>>()
                    );
                }
                (value, !plan.kept.iter().any(|k| unknown(k.reason)))
            })
        }
    });
    let journal_root = lifecycle::journal_root(data_dir);
    let at = broscribe_pipeline::retention::Locations {
        cache_dir,
        journal_root: Some(&journal_root),
    };
    let retention =
        broscribe_pipeline::retention::explain(lib, config, probe, None, None, at).map(|r| {
            let due = r
                .meetings
                .iter()
                .filter(|m| m.status().is_some_and(|s| s.verdict.is_delete()))
                .count();
            let unverified = r.meetings.iter().filter(|m| m.status().is_none()).count();
            let mut verdicts: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
            for m in &r.meetings {
                // A meeting that cannot be checked counts as `cannot_inspect`.
                let v = serde_json::to_value(&m.verdict).unwrap_or(Value::Null);
                let verdict = v["verdict"].as_str().unwrap_or("unknown").to_owned();
                let reason = v["reason"].as_str().unwrap_or("unknown").to_owned();
                *verdicts
                    .entry(verdict)
                    .or_default()
                    .entry(reason)
                    .or_insert(0) += 1;
            }
            let mut value = json!({
                "due_deletions": due,
                "verdicts": verdicts,
                "unreadable_meetings": r.unreadable,
                "unreadable_jobs": r.unreadable_jobs,
            });
            if ids {
                value["due_meeting_ids"] = json!(
                    r.meetings
                        .iter()
                        .filter(|m| m.status().is_some_and(|s| s.verdict.is_delete()))
                        .map(|m| &m.meeting_id)
                        .collect::<Vec<_>>()
                );
            }
            (
                value,
                r.unreadable == 0 && r.unreadable_jobs == 0 && unverified == 0,
            )
        });
    let mut part = |result: Result<(Value, bool)>| match result {
        Ok((value, ok)) => {
            clean &= ok;
            value
        }
        Err(e) => {
            clean = false;
            json!({ "error": e.code() })
        }
    };
    let value = json!({
        "index": part(index),
        "lifecycle": part(lifecycle),
        "identity": part(identity),
        "queue": part(queue),
        "retention": part(retention),
    });
    LibraryCheck { value, clean }
}

/// The detail line of a library check in `doctor`.
fn library_summary(check: &LibraryCheck, cli: &str) -> String {
    if check.clean {
        return "nothing pending or unreadable".into();
    }
    let v = &check.value;
    let mut parts = Vec::new();
    let mut add = |label: &str, n: &Value| {
        if n.as_u64().is_some_and(|n| n > 0) || n.as_bool() == Some(true) {
            parts.push(format!("{label}: {n}"));
        }
    };
    add("index rebuild needed", &v["index"]["rebuild"]);
    add("index backfill pending", &v["index"]["backfill_pending"]);
    add("manual actions pending", &v["index"]["manual_actions"]);
    add("index meetings pending", &v["index"]["meetings"]);
    add("index people pending", &v["index"]["people"]);
    add("deletions pending", &v["lifecycle"]["pending_deletions"]);
    add(
        "orphaned temporary files",
        &v["lifecycle"]["orphan_temp_files"],
    );
    add("discards pending", &v["lifecycle"]["pending_discards"]);
    add(
        "unpublished meetings",
        &v["lifecycle"]["unpublished_meetings"],
    );
    add("unusable voice samples", &v["identity"]["unusable_samples"]);
    add(
        "unreadable voiceprints",
        &v["identity"]["unreadable_voiceprints"],
    );
    add(
        "unreadable meetings",
        &v["retention"]["unreadable_meetings"],
    );
    add("unreadable jobs", &v["retention"]["unreadable_jobs"]);
    for part in ["index", "lifecycle", "identity", "queue", "retention"] {
        if let Some(code) = v[part]["error"].as_str() {
            parts.push(format!("{part} unreadable ({code})"));
        }
    }
    if parts.is_empty() {
        return format!("See `{cli} library check`.");
    }
    format!("{}; `{cli} library check` lists them", parts.join(", "))
}

/// What capturing, encoding, playback, meeting readers and window titles
/// can do here, worded from the probes `diagnostics` reports (one source,
/// no side effects). A check passes only on an observed fact: a facility
/// found and, where it has one, its permission granted; whatever the CLI
/// cannot observe stays unknown.
fn capability_checks(agent: &Agent, capabilities: &[Capability]) -> Vec<Check> {
    let probe = |name: CapabilityName| capabilities.iter().find(|c| c.name == name).copied();
    let mut checks = Vec::new();
    if let Some(encoder) = probe(CapabilityName::Encoder) {
        checks.push(Check::optional(
            "encoder",
            capability_state(&encoder),
            match encoder.availability {
                Availability::BuiltIn => "built into the system",
                Availability::Found => "ffmpeg (AAC): found",
                Availability::Unknown => {
                    "ffmpeg is not on PATH; only the agent sees one installed beside BroScribe"
                }
                _ => "ffmpeg not found: recordings stay uncompressed until it is installed",
            },
        ));
    }
    if let Some(playback) = probe(CapabilityName::Playback) {
        checks.push(Check::optional(
            "playback",
            capability_state(&playback),
            match playback.availability {
                Availability::BuiltIn => {
                    "built into the system; the player itself is checked when the app plays"
                }
                Availability::Found => {
                    "ffplay and ffprobe found; the player itself is checked when the app plays"
                }
                Availability::Unknown => {
                    "ffplay is not on PATH; only the app sees one installed beside BroScribe"
                }
                _ => "ffplay or ffprobe not found: the app cannot play recordings until they are installed",
            },
        ));
    }
    if let Some(readers) = probe(CapabilityName::MeetingReaders) {
        let base = match readers.availability {
            Availability::BuiltIn => {
                "readers run in the app under its own Accessibility grant, which the CLI cannot read"
            }
            Availability::Reachable => {
                "the accessibility service answers; reading a call is proven only during one"
            }
            _ => "the accessibility service does not answer: meeting readers cannot run",
        };
        let runtime = match readers.runtime {
            Runtime::Observed => "; the current recording's reader is reading",
            Runtime::Degraded => "; the current recording's reader is degraded",
            Runtime::NotChecked => "",
        };
        checks.push(Check::optional(
            "meeting_readers",
            capability_state(&readers),
            format!("{base}{runtime}"),
        ));
    }
    checks.push(match agent {
        Agent::Running {
            permissions:
                Permissions::Answered {
                    microphone,
                    system_audio,
                },
            ..
        } => {
            let state = match (microphone, system_audio) {
                (Grant::Granted, Grant::Granted) => State::Ok,
                (Grant::Denied, _) | (_, Grant::Denied) => State::Problem,
                // Not granted yet, or a system without a grant state: only
                // a recording proves capture.
                _ => State::Unknown,
            };
            Check::optional(
                "capture",
                state,
                format!(
                    "microphone: {}; system audio: {} (the agent's grants)",
                    microphone.as_str(),
                    system_audio.as_str()
                ),
            )
        }
        Agent::Running {
            permissions: Permissions::Stopped,
            ..
        } => Check::optional(
            "capture",
            State::Unknown,
            "BroScribe Agent stopped before it answered",
        ),
        Agent::Running {
            permissions: Permissions::Failed(e),
            ..
        }
        | Agent::Unreachable(e) => Check::optional("capture", State::Unknown, e.to_string()),
        Agent::NotRunning => Check::optional(
            "capture",
            State::Unknown,
            "capture permissions belong to BroScribe Agent, which is not running",
        ),
    });
    if let Some(titles) = probe(CapabilityName::WindowTitles) {
        let available = titles.availability == Availability::Reachable;
        checks.push(Check::optional(
            "window_titles",
            State::of(available),
            format!("available: {available}; detection still works without titles"),
        ));
    }
    checks
}

/// A capability passes when its facility is there and its permission, if
/// any, granted; missing or denied is a problem; anything else unknown.
fn capability_state(capability: &Capability) -> State {
    match capability.availability {
        Availability::NotFound | Availability::Unreachable => State::Problem,
        Availability::Unknown | Availability::NotRunning => State::Unknown,
        Availability::BuiltIn | Availability::Found | Availability::Reachable => {
            match capability.permission {
                Permission::Granted | Permission::NotApplicable => State::Ok,
                Permission::Denied => State::Problem,
                Permission::NotDetermined | Permission::NotExposed | Permission::Unknown => {
                    State::Unknown
                }
            }
        }
    }
}

pub(super) fn doctor(ctx: &mut Ctx<'_>) -> Result<()> {
    let data_dir = ctx.data_dir().to_path_buf();
    let mut checks = Vec::new();

    let config_path = Config::path(&data_dir);
    let mut config = match ctx.raw_config() {
        Ok(c) => {
            let detail = if config_path.is_file() {
                config_path.display().to_string()
            } else {
                format!("{} (not written yet; defaults)", config_path.display())
            };
            checks.push(Check::new("config", true, detail));
            c
        }
        Err(e) => {
            checks.push(Check::new("config", false, e.to_string()));
            Config::default()
        }
    };
    let cli = ctx.cli_hint(Some(&config));
    if config.setup.defer_assistant {
        checks.push(Check::new("setup", true, "Setup assistant deferred."));
    } else if !config.setup.completed_steps.is_empty() {
        checks.push(Check::new(
            "setup",
            true,
            format!("completed: {}", config.setup.completed_steps.join(", ")),
        ));
    } else {
        checks.push(Check::new(
            "setup",
            false,
            format!("not run yet: `{cli} setup`"),
        ));
    }

    let (lib_path, source) = ctx.library_path(&config);
    let lib = match super::diagnostics::open_library(&lib_path)
        .and_then(|l| l.list_meeting_dirs().map(|d| (l, d.len())))
    {
        Ok((l, n)) => {
            checks.push(Check::new(
                "library",
                true,
                format!(
                    "{} (from {}), {n} meetings",
                    lib_path.display(),
                    source.as_str()
                ),
            ));
            // Whether the database answers searches; what is pending is
            // part of `library_integrity` below.
            checks.push(match Index::health(l.root()).map(|h| h.database) {
                Ok(IndexDatabase::Ready) => Check::new("index", true, "ready"),
                Ok(IndexDatabase::NotNeeded) => {
                    Check::new("index", true, "not needed yet: nothing to index")
                }
                Ok(database) => Check::new(
                    "index",
                    false,
                    format!(
                        "{}: run `{cli} library repair --only index --yes`",
                        name_of(database)
                    ),
                ),
                Err(e) => Check::new("index", false, e.to_string()),
            });
            Ok(Some(l))
        }
        Err(Error::NotFound(_)) => {
            checks.push(Check::new(
                "library",
                true,
                format!(
                    "{} (from {}), not created yet",
                    lib_path.display(),
                    source.as_str()
                ),
            ));
            Ok(None)
        }
        Err(e) => {
            checks.push(Check::new("library", false, e.to_string()));
            Err(e.code())
        }
    };

    // Every model the active profile needs, the live preview's included; an
    // invalid profile (unknown model, wrong role, no live model) fails.
    let registry = Registry::load(&data_dir);
    if let Ok(r) = &registry {
        for m in r.migrate_profile(&mut config.profile) {
            let role = m.role.as_str();
            let reembed = if role == "speaker_embedding" {
                " and re-embed saved voices"
            } else {
                ""
            };
            // Pending in-memory migrations are advisory; genuinely missing
            // replacement models or voiceprints still fail required checks below.
            checks.push(Check::optional(
                "model_migration",
                State::Problem,
                format!(
                    "{role} migrated from retired {} to {} in memory; run `{cli} models use {role} {}` to save{reembed}",
                    m.from, m.to, m.to
                ),
            ));
        }
    }
    match registry
        .as_ref()
        .map_err(ToString::to_string)
        .and_then(|r| profile_models(r, &config.profile).map_err(|e| e.to_string()))
    {
        Ok(needed) => {
            let store = ModelStore::new(&data_dir);
            for (entry, roles) in needed {
                let id = &entry.id;
                match store.doctor(entry, false) {
                    Ok(health) => {
                        let mut detail =
                            format!("{}: {id} {}", role_names(&roles), health_str(&health));
                        if health == Health::Missing {
                            detail.push_str(&format!(" (run `{cli} models pull {id}`)"));
                        }
                        if !entry.license_verified {
                            detail.push_str("; licence not verified");
                        }
                        checks.push(Check::new("model", health == Health::Installed, detail));
                    }
                    Err(e) => checks.push(Check::new(
                        "model",
                        false,
                        format!("{}: {id} {e}", role_names(&roles)),
                    )),
                }
            }
        }
        Err(e) => checks.push(Check::new("models", false, e)),
    }

    let model = config.profile.speaker_embedding.as_str();
    let me = match &lib {
        Ok(Some(l)) => (|| -> Result<Check> {
            match l.self_person()? {
                Some(p) => {
                    let n = l
                        .load_voiceprints(&p.id)?
                        .embeddings
                        .iter()
                        .filter(|v| v.model == model)
                        .count();
                    if n > 0 {
                        Ok(Check::new(
                            "me",
                            true,
                            format!("{} ({}), {n} voiceprints for {model}", p.name, p.id),
                        ))
                    } else {
                        Ok(Check::new(
                            "me",
                            false,
                            format!(
                                "{} ({}) has no voiceprint for {model}: `{cli} setup --enroll-me <meeting|file> --range a-b`",
                                p.name, p.id
                            ),
                        ))
                    }
                }
                None => Ok(Check::new(
                    "me",
                    false,
                    format!("no Me person: `{cli} setup --name …`"),
                )),
            }
        })()
        .unwrap_or_else(|e| Check::new("me", false, e.to_string())),
        Ok(None) => Check::new("me", false, "no library yet"),
        Err(code) => Check::new("me", false, format!("cannot read the library ({code})")),
    };
    checks.push(me);

    let ffmpeg = FfmpegDecoder::locate();
    checks.push(match ffmpeg.ffmpeg_path() {
        Some(p) if ffmpeg.is_available() => {
            Check::optional("ffmpeg", State::Ok, p.display().to_string())
        }
        _ => Check::optional(
            "ffmpeg",
            State::Problem,
            "not found: reduced format support (install ffmpeg for more formats)",
        ),
    });
    checks.push(Check::new(
        "decoders",
        !ctx.deps.decoder.is_empty(),
        ctx.deps.decoder.names().join(" → "),
    ));

    let agent = super::diagnostics::ask_agent(&data_dir);
    if agent
        .error()
        .is_some_and(|error| error.code() == broscribe_core::maintenance::ERROR_CODE)
    {
        return Err(super::maintenance::denied());
    }
    let running = agent.is_running();
    let installed = super::daemon::installed(ctx);
    let protocol = agent.protocol();
    let daemon = json!({
        "installed": installed.as_ref().ok().copied(),
        "running": running,
        "protocol": protocol,
        "error": agent.error().map(ToString::to_string).or_else(|| installed.as_ref().err().map(ToString::to_string)),
    });
    checks.push(Check::optional(
        "daemon",
        match &agent {
            Agent::Running { .. } => State::Ok,
            Agent::NotRunning => State::Problem,
            // An agent that cannot be asked (an older protocol, a transport
            // this platform does not wire yet) is not a passing agent.
            Agent::Unreachable(_) => State::Unknown,
        },
        match agent.error() {
            Some(e) => format!("not reachable: {e}"),
            None => format!(
                "installed: {}; running: {running}",
                installed
                    .as_ref()
                    .map(|v| v.to_string())
                    .unwrap_or_else(|e| e.to_string())
            ),
        },
    ));
    let capabilities = capability_checks(&agent, &super::diagnostics::capabilities(&agent));
    let titles = NativePlatform::window_titles_available();
    checks.extend(capabilities);

    // Recorded audio of unsaved journals only: skip `.ledger` bookkeeping and
    // sessions proven finished by `lifecycle::retained_journal_is_finished`.
    let journal_root = lifecycle::journal_root(&data_dir);
    let journal_bytes = pending_journal_bytes(&journal_root);
    checks.push(Check::optional(
        "pending_journal",
        State::of(journal_bytes.is_ok()),
        journal_bytes
            .as_ref()
            .map(|n| format!("{n} bytes"))
            .unwrap_or_else(ToString::to_string),
    ));

    if let Some(state) = agent.state() {
        for code in [
            broscribe_ipc::recording_words::JOURNAL_LIBRARY_MISMATCH,
            broscribe_ipc::recording_words::JOURNAL_LIBRARY_UNKNOWN,
        ] {
            let count = state
                .journal_issues
                .iter()
                .filter(|issue| issue.code == code)
                .count();
            if count > 0
                && let Some(words) = broscribe_ipc::recording_words::journal_library_issue(code)
            {
                checks.push(Check::optional(
                    code,
                    State::Problem,
                    format!("{count} affected. {words}"),
                ));
            }
        }
        let missing_open = state
            .journal_issues
            .iter()
            .filter(|issue| {
                issue.code == broscribe_ipc::recording_words::JOURNAL_OPEN_CHUNK_MISSING
            })
            .count();
        if missing_open > 0 {
            checks.push(Check::optional(
                broscribe_ipc::recording_words::JOURNAL_OPEN_CHUNK_MISSING,
                State::Problem,
                format!(
                    "{missing_open} affected. {}",
                    broscribe_ipc::recording_words::journal_open_chunk_missing_guidance()
                ),
            ));
        }
    }

    let (library_check, due_deletions) = match &lib {
        Ok(Some(lib)) => {
            let check = check_library(
                lib,
                &config,
                &data_dir,
                Some(&ctx.paths.cache_dir),
                ctx.deps.process.as_ref(),
                false,
                &cli,
            );
            let due = match check.value["retention"]["due_deletions"].as_u64() {
                Some(count) => json!({"count": count, "dry_run": true}),
                None => json!({"error": check.value["retention"]["error"], "dry_run": true}),
            };
            checks.push(Check::optional(
                "library_integrity",
                State::of(check.clean),
                library_summary(&check, &cli),
            ));
            (Some(check.value), due)
        }
        Ok(None) => (None, json!({"count": 0, "dry_run": true})),
        Err(code) => (None, json!({"error": code, "dry_run": true})),
    };
    checks.push(Check::optional(
        "due_deletions",
        State::of(due_deletions["error"].is_null()),
        due_deletions.to_string(),
    ));

    let integrations = match super::integrations::service(ctx)
        .and_then(|s| s.statuses().map_err(super::integrations::core))
    {
        Ok(statuses) => json!(statuses),
        Err(e) => json!({"error":e.to_string()}),
    };
    checks.push(Check::optional(
        "integrations",
        State::of(integrations.is_array()),
        integrations.to_string(),
    ));

    let ok = checks.iter().all(|c| c.state == State::Ok || !c.required);
    let rows: Vec<Value> = checks
        .iter()
        .map(|c| {
            json!({
                "check": c.name,
                "ok": c.state == State::Ok,
                "state": c.state.as_str(),
                "required": c.required,
                "detail": c.detail,
            })
        })
        .collect();
    let value = json!({
        "ok": ok,
        "data_dir": data_dir,
        "library": lib_path,
        "library_source": source.as_str(),
        "checks": rows,
        "setup": {
            "deferred": config.setup.defer_assistant,
            "completed_steps": config.setup.completed_steps,
        },
        "daemon": daemon,
        "window_titles_available": titles,
        "pending_journal_bytes": journal_bytes.ok(),
        "due_deletions": due_deletions,
        "library_check": library_check,
        "integrations": integrations,
    });
    ctx.emit(value, |out| {
        for c in &checks {
            let mark = match (c.state, c.required) {
                (State::Ok, _) => "ok  ",
                (State::Problem, true) | (State::Unknown, true) => "FAIL",
                (State::Problem, false) => "warn",
                (State::Unknown, false) => "?   ",
            };
            writeln!(out, "[{mark}] {}: {}", c.name, c.detail)?;
        }
        if ok {
            writeln!(out, "Everything needed is in place.")
        } else {
            writeln!(out, "Some checks failed.")
        }
    })
}

/// `library check`: the read-only integrity check with identifiers.
pub(super) fn library_check(ctx: &mut Ctx<'_>) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let check = check_library(
        &lib,
        &config,
        ctx.data_dir(),
        Some(&ctx.paths.cache_dir),
        ctx.deps.process.as_ref(),
        true,
        &ctx.cli_hint(Some(&config)),
    );
    let mut value = check.value;
    value["clean"] = check.clean.into();
    super::daemon::emit(ctx, value)
}

/// Repair scopes in the order they run. The index repair sees the changes
/// from temporary file cleanup and voice sample repair.
const REPAIR_ORDER: [RepairScopeArg; 4] = [
    RepairScopeArg::Temps,
    RepairScopeArg::Deletions,
    RepairScopeArg::Identity,
    RepairScopeArg::Index,
];

#[derive(Default)]
struct RepairTargets {
    temps: Option<Vec<lifecycle::OrphanTemp>>,
    identity: Option<Vec<ops::IdentityRepairTarget>>,
    index: Option<IndexRepairScope>,
}

impl Serialize for RepairTargets {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct PrivateScope<'a> {
            temps: Option<Vec<lifecycle::OrphanTempConfirmation<'a>>>,
            identity: Option<&'a [ops::IdentityRepairTarget]>,
            index: Option<&'a IndexRepairScope>,
        }
        PrivateScope {
            temps: self.temps.as_ref().map(|items| {
                items
                    .iter()
                    .map(lifecycle::OrphanTemp::confirmation_record)
                    .collect()
            }),
            identity: self.identity.as_deref(),
            index: self.index.as_ref(),
        }
        .serialize(serializer)
    }
}

fn repair_preview(
    ctx: &Ctx<'_>,
    lib: &Library,
    config: &Config,
    only: &[RepairScopeArg],
) -> Result<(Preview<Value>, RepairTargets)> {
    let probe = ctx.deps.process.as_ref();
    let data_dir = ctx.data_dir();
    let lifecycle =
        if only.contains(&RepairScopeArg::Temps) || only.contains(&RepairScopeArg::Deletions) {
            Some(lifecycle::diagnose(lib, data_dir, probe)?)
        } else {
            None
        };
    let mut targets = RepairTargets::default();
    let mut scopes = serde_json::Map::new();
    for scope in REPAIR_ORDER.into_iter().filter(|s| only.contains(s)) {
        let (name, value) = match scope {
            RepairScopeArg::Temps => {
                let diagnosis = lifecycle.as_ref().expect("selected lifecycle scope");
                targets.temps = Some(diagnosis.orphan_temp_targets.clone());
                (
                    "temps",
                    json!({ "removed": null, "orphan_temp_files": diagnosis.orphan_temp_files }),
                )
            }
            RepairScopeArg::Deletions => {
                let diagnosis = lifecycle.as_ref().expect("selected lifecycle scope");
                let pending = &diagnosis.pending_deletions;
                (
                    "deletions",
                    json!({
                        "finished": null,
                        "pending": pending.len(),
                        "meeting_ids": pending.iter().map(|d| &d.meeting_id).collect::<Vec<_>>(),
                        "unreadable_deletion_markers": diagnosis.unreadable_deletion_markers,
                    }),
                )
            }
            RepairScopeArg::Identity => {
                let check = ops::identity_check(lib)?;
                targets.identity = Some(check.repair_targets);
                (
                    "identity",
                    json!({
                        "samples_to_remove": check.unusable.iter().map(|u| u.undecodable + u.non_finite).sum::<usize>(),
                        "person_ids": check.unusable.iter().map(|u| &u.person_id).collect::<Vec<_>>(),
                        "unreadable_voiceprints_left_alone": check.unreadable_voiceprints.len(),
                    }),
                )
            }
            RepairScopeArg::Index => {
                let scope = Index::repair_scope(lib)?;
                let mut report = index_repair_report(&scope.health, None, scope.backfill_people());
                if !scope.skipped_meetings.is_empty() {
                    report["pending"]["skipped_meetings"] = json!(scope.skipped_meetings);
                }
                targets.index = Some(scope);
                ("index", report)
            }
        };
        scopes.insert(name.into(), value);
    }
    let mut report = json!({ "dry_run": true, "scopes": scopes, "agent_notified": null });
    if repair_requests_rechecks(only) {
        report["retention_policy"] = config.retention.cli_value().into();
        let search = super::search_preview(ctx, config)?;
        report["remote_search_provider"] = search["remote_search_provider"].clone();
        report["search_confirmation"] = search["search_confirmation"].clone();
    }
    Ok((
        super::maintenance_preview(lib, "repair", report, &targets)?,
        targets,
    ))
}

fn repair_requests_rechecks(only: &[RepairScopeArg]) -> bool {
    only.contains(&RepairScopeArg::Identity)
}

fn index_flags(value: &mut Value, health: &IndexHealth) {
    if health.backfill_pending() {
        value["backfill_pending"] = json!(true);
        value["profile_backfill"] = json!(health.needs_profile_backfill());
    }
    if health.needs_meeting_backfill() {
        value["meetings_backfill"] = json!(true);
    }
    if health.needs_manual_actions() {
        value["manual_actions"] = json!(true);
    }
}

fn index_repair_report(
    health: &IndexHealth,
    repaired: Option<Value>,
    backfill_people: usize,
) -> Value {
    let mut pending = json!({
        "rebuild": health.rebuild,
        "meetings": health.meetings,
        "people": health.people,
    });
    index_flags(&mut pending, health);
    if health.needs_profile_backfill() {
        pending["backfill_people"] = json!(backfill_people);
    }
    json!({
        "repaired": repaired,
        "database": health.database,
        "pending": pending,
    })
}

/// `library repair --only <scopes> --dry-run|--yes`: what `library check`
/// reports, in the named scopes only; `dry_run` reports what would change.
pub(super) fn library_repair(
    ctx: &mut Ctx<'_>,
    only: &[RepairScopeArg],
    dry_run: bool,
    expect_search: Option<&str>,
    expect_preview: Option<&str>,
) -> Result<()> {
    use broscribe_pipeline::vectors::admit_search;

    if only.is_empty() {
        return Err(Error::InvalidInput(
            "name the scopes to repair with --only (index, deletions, identity, temps)".into(),
        ));
    }
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    if dry_run {
        let (preview, _) = repair_preview(ctx, &lib, &config, only)?;
        let report = super::preview_value(preview);
        return super::daemon::emit(ctx, report);
    }

    let (bound, targets) = lib.admit(|| {
        ctx.check_request_cancelled()?;
        let config = ctx.config()?;
        if let Some(expected) = expect_preview {
            let (preview, targets) = repair_preview(ctx, &lib, &config, only)?;
            let current = confirmation::admit(Some(expected), || Ok(preview))?;
            let search = current.label["search_confirmation"].as_str();
            if expect_search.is_some_and(|expected| Some(expected) != search) {
                return Err(confirmation::changed());
            }
            Ok((search.map(str::to_owned), targets))
        } else if repair_requests_rechecks(only) || expect_search.is_some() {
            Ok((
                Some(admit_search(&config, ctx.data_dir(), expect_search)?),
                RepairTargets::default(),
            ))
        } else {
            Ok((None, RepairTargets::default()))
        }
    })?;
    let probe = ctx.deps.process.as_ref();
    let data_dir = ctx.data_dir();
    let mut scopes = serde_json::Map::new();
    let mut rechecks = false;
    let mut finished_any = false;
    let mut incomplete = false;
    let confirmed = expect_preview.is_some();
    for scope in REPAIR_ORDER.into_iter().filter(|s| only.contains(s)) {
        let name = match scope {
            RepairScopeArg::Temps => "temps",
            RepairScopeArg::Deletions => "deletions",
            RepairScopeArg::Identity => "identity",
            RepairScopeArg::Index => "index",
        };
        let mut value = json!({});
        // Keep counts from durable work even if reading its remaining work fails.
        let result: Result<()> = (|| {
            match scope {
                RepairScopeArg::Temps => {
                    let removed = if let Some(targets) = &targets.temps {
                        lifecycle::sweep_admitted_orphan_temps(&lib, data_dir, probe, targets)?
                    } else {
                        lifecycle::sweep_orphan_temps(&lib, data_dir, probe)?
                    };
                    finished_any |= removed > 0;
                    value["removed"] = removed.into();
                    value["orphan_temp_files"] = lifecycle::diagnose(&lib, data_dir, probe)?
                        .orphan_temp_files
                        .into();
                }
                RepairScopeArg::Deletions => {
                    lifecycle::register_legacy_removals(
                        &lib,
                        probe,
                        &lifecycle::DeleteOptions {
                            journal_root: lifecycle::journal_root(data_dir),
                            cache_dir: Some(ctx.paths.cache_dir.clone()),
                        },
                    )?;
                    let entries = broscribe_core::cleanup::pending_entries(lib.root())?;
                    if !entries.is_empty() {
                        let cli = ctx.cli_hint(Some(&config));
                        value["message"] = format!("Review pending removals in Activity or with {cli} cleanup list. Use {cli} cleanup retry <target> to try a request again.").into();
                    }
                    value["finished"] = 0.into();
                    value["pending"] = entries.len().into();
                    value["meeting_ids"] = json!(
                        entries
                            .iter()
                            .filter_map(|entry| entry.target.meeting())
                            .collect::<Vec<_>>()
                    );
                }
                RepairScopeArg::Identity => {
                    let repair = lib.write_admitted(
                        || {
                            if let Some(expected) = bound.as_deref() {
                                admit_search(&ctx.config()?, data_dir, Some(expected)).map_err(|error| {
                                    if error.code() == confirmation::CHANGED_CODE {
                                        Error::RepairPreviewChanged(
                                            confirmation::RepairPreviewReason::SearchDestinationChanged,
                                        )
                                    } else {
                                        error
                                    }
                                })?;
                            }
                            Ok(())
                        },
                        |tx, ()| {
                            ops::repair_identity_with_search(
                                tx, bound.as_deref(), targets.identity.as_deref(),
                            )
                        },
                    )?;
                    rechecks |= !repair.learning.is_empty();
                    value = json!({
                        "samples_removed": repair.samples_removed,
                        "person_ids": repair.people,
                        "rechecks_requested": repair.learning.len(),
                    });
                }
                RepairScopeArg::Index => {
                    let (report, narrowed) = lib.write_admitted(
                        || match &targets.index {
                            Some(approved) => approved.check(&Index::repair_scope(&lib)?),
                            None => Ok(false),
                        },
                        |tx, narrowed| Ok((Index::repair_pending(tx)?, narrowed)),
                    )?;
                    finished_any = true;
                    let repaired = json!({
                        "rebuilt": report.rebuilt.as_ref().map(|r| json!({
                            "meetings": r.meetings,
                            "people": r.people,
                            "skipped": r.skipped.len(),
                        })),
                        "meetings": report.meetings,
                        "people": report.people,
                        "removed": report.removed,
                        "manual_actions": report.manual_actions,
                        "skipped": report.skipped.len(),
                    });
                    value["repaired"] = repaired;
                    if narrowed {
                        value["narrowed_since_preview"] = true.into();
                    }
                    maintain_vectors_after_repair(ctx, &lib)?;
                    let health = Index::health_for(&lib)?;
                    value["database"] = json!(health.database);
                    let mut pending = json!({
                        "rebuild": health.rebuild,
                        "meetings": health.meetings,
                        "people": health.people,
                    });
                    index_flags(&mut pending, &health);
                    value["pending"] = pending;
                }
            }
            Ok(())
        })();
        if !confirmed {
            result?;
        } else {
            // Each scope revalidates its own targets. A refusal here cannot
            // authorize extra work or stop a later independent scope.
            let (status, error) = match result {
                Err(error) if error.code() == confirmation::CHANGED_CODE => {
                    ("preview_changed", Some(error))
                }
                Err(error) => ("failed", Some(error)),
                Ok(()) => ("done", None),
            };
            value["status"] = status.into();
            if let Some(error) = error {
                incomplete = true;
                value["code"] = error.code().into();
                value["message"] = error.to_string().into();
                if let Error::IdentityRepairPreviewChanged {
                    person_id,
                    person_name,
                } = error
                {
                    value["person_id"] = json!(person_id);
                    value["person_name"] = json!(person_name);
                } else if let Error::RepairPreviewChanged(reason) = error {
                    value["reason"] = json!(reason);
                }
            } else {
                finished_any = true;
            }
        }
        scopes.insert(name.into(), value);
    }
    let agent_notified = rechecks.then(|| super::kick_recheck(ctx));
    let mut report =
        json!({ "dry_run": false, "scopes": scopes, "agent_notified": agent_notified });
    if confirmed {
        report["repair_report"] = true.into();
        let (status, message) = match (incomplete, finished_any) {
            (false, _) => ("done", "Library repair finished."),
            (true, true) => ("partly_done", "Library repair partly done."),
            (true, false) => ("failed", "Library repair did not finish."),
        };
        report["status"] = status.into();
        report["message"] = message.into();
    }
    if incomplete {
        ctx.exit_code = Some(1);
    }
    super::daemon::emit(ctx, report)
}

fn maintain_vectors_after_repair(ctx: &Ctx<'_>, lib: &Library) -> Result<()> {
    let mut cursor = None;
    if let Err(err) = VectorCache::convert_f32_in_turns(lib, None, &mut cursor, || {
        ctx.check_request_cancelled().is_err()
    }) {
        ctx.check_request_cancelled()?;
        tracing::warn!(code = err.code(), "converting legacy f32 vectors to f16");
    }
    ctx.check_request_cancelled()?;
    let system = NativePlatform::system_info();
    if let Err(err) = VectorCache::compact_migrated_cache(
        lib,
        |path| system.free_disk_bytes(path),
        &[],
        || false,
        || ctx.check_request_cancelled().is_err(),
    ) {
        ctx.check_request_cancelled()?;
        tracing::warn!(code = err.code(), "compacting migrated vector cache");
    }
    Ok(())
}

fn pending_journal_bytes(journal_root: &std::path::Path) -> std::io::Result<u64> {
    directory_bytes(journal_root, true)
}

fn directory_bytes(path: &std::path::Path, journal_root: bool) -> std::io::Result<u64> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut total = 0u64;
    for entry in entries {
        let entry = entry?;
        if journal_root && entry.file_name() == broscribe_core::ledger::JOURNAL_DIR {
            continue;
        }
        let kind = entry.file_type()?;
        if kind.is_dir() {
            let path = entry.path();
            if journal_root
                && path.join(lifecycle::SESSION_MANIFEST).is_file()
                && matches!(lifecycle::retained_journal_is_finished(&path), Ok(true))
            {
                continue;
            }
            total = total.saturating_add(directory_bytes(&path, false)?);
        } else if kind.is_file() {
            // Query the entry directly instead of `DirEntry::metadata()` so
            // Windows NTFS returns live MFT sizes after hard-link publication
            // rather than stale `WIN32_FIND_DATA` directory entries.
            total = total.saturating_add(std::fs::symlink_metadata(entry.path())?.len());
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_platform::fakes::FakeProcessProbe;

    #[test]
    fn an_unknown_check_never_passes() {
        let unknown = Check::optional("playback", State::Unknown, "synthetic");
        assert_ne!(unknown.state, State::Ok);
        assert_eq!(unknown.state.as_str(), "unknown");
        assert_eq!(State::of(true), State::Ok);
        assert_eq!(State::of(false), State::Problem);
    }

    fn capability(availability: Availability, permission: Permission) -> Capability {
        Capability {
            name: CapabilityName::Microphone,
            availability,
            permission,
            runtime: Runtime::NotChecked,
        }
    }

    #[test]
    fn a_capability_passes_only_when_present_and_permitted() {
        let state = |a, p| capability_state(&capability(a, p));
        assert_eq!(
            state(Availability::Found, Permission::NotApplicable),
            State::Ok
        );
        assert_eq!(
            state(Availability::Reachable, Permission::Granted),
            State::Ok
        );
        assert_eq!(
            state(Availability::NotFound, Permission::NotApplicable),
            State::Problem
        );
        assert_eq!(
            state(Availability::BuiltIn, Permission::Denied),
            State::Problem
        );
        // A system without a grant state, or another process's grant, is
        // never proof.
        assert_eq!(
            state(Availability::Reachable, Permission::NotExposed),
            State::Unknown
        );
        assert_eq!(
            state(Availability::BuiltIn, Permission::Unknown),
            State::Unknown
        );
        assert_eq!(
            state(Availability::Unknown, Permission::Granted),
            State::Unknown
        );

        // Capture without an agent: unknown, never passing.
        let checks = capability_checks(&Agent::NotRunning, &[]);
        let capture = checks.iter().find(|c| c.name == "capture").unwrap();
        assert_eq!(capture.state, State::Unknown);
    }

    #[test]
    fn checking_a_library_creates_nothing_and_finds_nothing_pending() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library");
        std::fs::create_dir_all(root.join("people")).unwrap();
        let data = dir.path().join("data");
        let lib = Library::open_existing(&root).unwrap();
        let probe = FakeProcessProbe::new(std::process::id());
        let before = std::fs::read_dir(&root).unwrap().count();
        let check = check_library(
            &lib,
            &Config::default(),
            &data,
            None,
            &probe,
            true,
            "broscribe",
        );
        assert!(check.clean, "{}", check.value);
        assert_eq!(check.value["queue"]["present"], false);
        assert_eq!(check.value["retention"]["due_deletions"], 0);
        assert_eq!(check.value["identity"]["unusable_samples"], 0);
        // No queue, index or lock was created by the read.
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), before);
        assert!(!data.exists());
    }

    /// A library with a meeting whose index was deleted, or recreated empty
    /// and incomplete, is not clean: the check names the database state and
    /// creates nothing, and the index repair rebuilds it so search finds the
    /// meeting again (never a no-op with nothing pending).
    #[test]
    fn a_missing_or_incomplete_index_is_reported_and_rebuilt_for_search() {
        use broscribe_core::MeetingId;
        use broscribe_core::index::SearchQuery;
        use broscribe_core::schema::{Meeting, Source};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("library");
        let data = dir.path().join("data");
        let lib = Library::open(&root).unwrap();
        let started = chrono::DateTime::parse_from_rfc3339("2026-11-02T10:00:00Z").unwrap();
        let mut meeting = Meeting::new(
            MeetingId::parse("m-000001").unwrap(),
            Source::Import,
            started,
        );
        meeting.title = Some("Synthetic zebra review".into());
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            Index::open(tx.root())?.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let probe = FakeProcessProbe::new(std::process::id());
        let check = || {
            check_library(
                &lib,
                &Config::default(),
                &data,
                None,
                &probe,
                true,
                "broscribe",
            )
        };
        let found = || {
            Index::open_readonly(&root)
                .unwrap()
                .search_meetings(&SearchQuery {
                    text: Some("zebra".into()),
                    ..SearchQuery::default()
                })
                .unwrap()
                .into_iter()
                .map(|hit| hit.meeting_id)
                .collect::<Vec<_>>()
        };
        assert_eq!(found(), vec![meeting.id.clone()]);
        assert!(check().clean, "{}", check().value);

        let index_dir = root.join(broscribe_core::paths::INDEX_DIR);
        for incomplete in [false, true] {
            std::fs::remove_dir_all(&index_dir).unwrap();
            if incomplete {
                Index::open(&root).unwrap();
            }
            let broken = check();
            assert!(!broken.clean, "{}", broken.value);
            let state = if incomplete { "incomplete" } else { "missing" };
            assert_eq!(broken.value["index"]["database"], state);
            assert_eq!(broken.value["index"]["rebuild"], true);
            assert!(broken.value["index"]["repair"].is_string());
            assert_eq!(index_dir.exists(), incomplete, "the check creates nothing");

            let report = lib.write(Index::repair_pending).unwrap();
            assert_eq!(report.rebuilt.map(|r| r.meetings), Some(1));
            assert_eq!(found(), vec![meeting.id.clone()]);
            let repaired = check();
            assert!(repaired.clean, "{}", repaired.value);
            assert_eq!(repaired.value["index"]["database"], "ready");
        }
    }

    #[test]
    fn enum_names_are_counted_by_their_serialized_form() {
        let counts = count_by([PruneKeep::Held, PruneKeep::Held, PruneKeep::Unreadable]);
        assert_eq!(counts["held"], 2);
        assert_eq!(counts["unreadable"], 1);
    }

    #[test]
    fn library_repair_index_reports_success_when_vector_migration_fails_and_maps_cancel() {
        use broscribe_core::MeetingId;
        use broscribe_core::schema::{Meeting, Segment, Source};
        use broscribe_platform::fakes::FakePaths;
        use std::sync::Arc;
        use std::sync::atomic::AtomicBool;

        let dir = tempfile::tempdir().unwrap();
        let mut deps = crate::tests::deps();
        deps.paths = Box::new(FakePaths::new(dir.path()));
        let paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        let lib = Library::open(paths.library(None, None)).unwrap();
        let mut meeting = Meeting::new(
            MeetingId::parse("m-000001").unwrap(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.title = Some("Synthetic repair check".into());
        meeting.segments.push(Segment {
            id: 1,
            track: "system".into(),
            speaker: None,
            start: 0.0,
            end: 3.0,
            text: "Synthetic repair transcript window.".into(),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        });
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            Index::rebuild(tx)
        })
        .unwrap();
        // Use the real window hash so Index::rebuild -> prune_against_index keeps
        // the legacy row and the BEFORE UPDATE trigger genuinely fires.
        let real_hash = Index::open_readonly(lib.root())
            .unwrap()
            .pending_windows("m", None)
            .unwrap()[0]
            .text_sha256
            .clone();

        // Force a missing index + failing vector migration (non-cancellation error).
        let _ = std::fs::remove_dir_all(lib.root().join(broscribe_core::paths::INDEX_DIR));
        VectorCache::seed_v1_f32_for_test(
            lib.root(),
            &[("m", &real_hash, vec![1.0, 0.0, 0.0, 0.0])],
        );
        VectorCache::install_update_blocker_for_test(lib.root());

        // 1. Confirmed preview repair: non-cancellation vector migration failure
        //    still reports `"status": "done"` (`repaired`, `database`, `pending`)
        //    with exit 0, and the legacy row genuinely failed conversion rather
        //    than being pruned away.
        let mut preview_out = Vec::new();
        let mut preview_err = Vec::new();
        Ctx::scoped(
            &deps,
            true,
            None,
            paths.clone(),
            None,
            &mut preview_out,
            &mut preview_err,
            |ctx| library_repair(ctx, &[RepairScopeArg::Index], true, None, None),
        )
        .unwrap();
        let preview_token =
            serde_json::from_slice::<Value>(&preview_out).unwrap()["preview_confirmation"]
                .as_str()
                .unwrap()
                .to_owned();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let (res, exit_code) = Ctx::scoped(
            &deps,
            true,
            None,
            paths.clone(),
            None,
            &mut out,
            &mut err,
            |ctx| {
                let r = library_repair(
                    ctx,
                    &[RepairScopeArg::Index],
                    false,
                    None,
                    Some(&preview_token),
                );
                (r, ctx.exit_code)
            },
        );
        res.expect("non-cancellation vector failure must not fail library repair");
        assert_eq!(exit_code, None);
        let value: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(value["status"], "done");
        let index_scope = &value["scopes"]["index"];
        assert_eq!(index_scope["status"], "done");
        assert_eq!(index_scope["repaired"]["rebuilt"]["meetings"], 1);
        assert_eq!(index_scope["database"], "ready");
        assert_eq!(index_scope["pending"]["rebuild"], false);
        assert!(
            VectorCache::needs_f32_conversion(lib.root()).unwrap(),
            "trigger must have fired on the surviving legacy row"
        );
        assert_eq!(
            VectorCache::open(lib.root())
                .unwrap()
                .count_non_f16()
                .unwrap(),
            1
        );

        // 2. After removing the blocker, request cancellation during conversion
        //    maps to `"cancelled"`, never `"interrupted"`, leaving the row unconverted.
        VectorCache::remove_update_blocker_for_test(lib.root());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let cancel_err = Ctx::scoped(
            &deps,
            true,
            None,
            paths.clone(),
            None,
            &mut out,
            &mut err,
            |ctx| {
                ctx.request_cancel = Some(Arc::new(AtomicBool::new(true)));
                maintain_vectors_after_repair(ctx, &lib).unwrap_err()
            },
        );
        assert_eq!(cancel_err.code(), "cancelled");
        assert!(VectorCache::needs_f32_conversion(lib.root()).unwrap());

        // 3. Uncancelled maintenance completes conversion cleanly.
        let mut out = Vec::new();
        let mut err = Vec::new();
        Ctx::scoped(&deps, true, None, paths, None, &mut out, &mut err, |ctx| {
            maintain_vectors_after_repair(ctx, &lib).unwrap();
        });
        assert!(!VectorCache::needs_f32_conversion(lib.root()).unwrap());
    }

    #[test]
    fn pending_journal_bytes_excludes_finished_retained_sessions_and_ledgers() {
        let data = tempfile::tempdir().unwrap();
        let root = lifecycle::journal_root(data.path());

        let write_session = |id: &str, chunk: &[u8]| {
            let dir = root.join(id);
            std::fs::create_dir_all(dir.join("mic")).unwrap();
            let manifest = json!({
                "version": lifecycle::SESSION_MANIFEST_VERSION,
                "session_id": id,
                "state": "stopped",
                "owner_pid": 0,
                "started_at": "2026-12-06T10:00:00Z",
                "chunk_seconds": 5.0,
                "mic": { "segments": [], "chunks": [{"seq": 0, "segment": 0, "host_start_ns": 0, "frames": 100}] },
                "system": { "segments": [], "chunks": [] }
            });
            broscribe_core::fsutil::write_json_atomic(
                &dir.join(lifecycle::SESSION_MANIFEST),
                &manifest,
            )
            .unwrap();
            std::fs::write(dir.join("mic/000000.f32"), chunk).unwrap();
            dir
        };

        // Ledger bookkeeping must stay excluded.
        let ledger_dir = root.join(broscribe_core::ledger::JOURNAL_DIR);
        std::fs::create_dir_all(&ledger_dir).unwrap();
        std::fs::write(ledger_dir.join("session-x.json"), [b'L'; 256]).unwrap();

        // Proven-finished session is excluded entirely.
        let finished = write_session("s-finished", &[b'F'; 1024]);
        let mark = broscribe_core::ledger::capture_mark(&finished).unwrap();
        broscribe_core::cleanup::write_journal_metadata(
            &finished.join(lifecycle::SAVED_JOURNAL),
            &mark,
        )
        .unwrap();
        assert_eq!(pending_journal_bytes(&root).unwrap(), 0);

        // Missing marker, mismatched marker, and corrupt marker all stay counted.
        let pending = write_session("s-pending", &[b'P'; 512]);
        let mismatched = write_session("s-mismatched", &[b'M'; 256]);
        broscribe_core::cleanup::write_journal_metadata(
            &mismatched.join(lifecycle::SAVED_JOURNAL),
            &mark,
        )
        .unwrap();
        let corrupt = write_session("s-corrupt", &[b'C'; 128]);
        std::fs::write(corrupt.join(lifecycle::SAVED_JOURNAL), b"{corrupt").unwrap();

        let expected = directory_bytes(&pending, false).unwrap()
            + directory_bytes(&mismatched, false).unwrap()
            + directory_bytes(&corrupt, false).unwrap();
        assert_eq!(pending_journal_bytes(&root).unwrap(), expected);
        assert!(expected >= 512 + 256 + 128);
    }

    #[test]
    fn doctor_distinguishes_an_absent_library_from_failed_deletion_checks() {
        let tmp = tempfile::tempdir().unwrap();
        let library = tmp.path().join("library");
        let check = |expected: Option<&str>| {
            let (code, report) = super::super::retention::tests::run(tmp.path(), &["doctor"]);
            assert_eq!(code, 0, "{report}");
            for name in ["library", "due_deletions"] {
                let row = report["checks"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|row| row["check"] == name)
                    .unwrap();
                assert_eq!(row["ok"], expected.is_none(), "{row}");
            }
            let due = match expected {
                Some(code) => json!({"error": code, "dry_run": true}),
                None => json!({"count": 0, "dry_run": true}),
            };
            assert_eq!(report["due_deletions"], due);
        };
        check(None);
        assert!(!library.exists());
        std::fs::write(&library, b"not a library").unwrap();
        check(Some("invalid_input"));

        #[cfg(unix)]
        {
            // Opening succeeds, but listing meetings fails on the looping link.
            std::fs::remove_file(&library).unwrap();
            let folder = library.join("2026/01/example-000001");
            std::fs::create_dir_all(&folder).unwrap();
            std::os::unix::fs::symlink("meeting.json", folder.join("meeting.json")).unwrap();
            check(Some("io"));
        }
    }

    #[test]
    fn doctor_completes_full_report_on_corrupt_me_voiceprints_and_unreadable_dirs() {
        use broscribe_core::schema::Person;

        let run_doctor = |root: &std::path::Path| {
            let (code, value) = super::super::retention::tests::run(root, &["doctor"]);
            assert_eq!(code, 0, "doctor must finish reporting: {value}");
            assert_eq!(value["ok"], false, "{value}");
            let checks = value["checks"].as_array().unwrap();
            for expected in [
                "config",
                "library",
                "me",
                "ffmpeg",
                "decoders",
                "daemon",
                "pending_journal",
                "library_integrity",
                "due_deletions",
                "integrations",
            ] {
                assert!(
                    checks.iter().any(|row| row["check"] == expected),
                    "missing check {expected} in {value}"
                );
            }
            value
        };

        let assert_me_problem = |root: &std::path::Path| {
            let report = run_doctor(root);
            let me_row = report["checks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["check"] == "me")
                .unwrap();
            assert_eq!(me_row["state"], "problem", "{root:?}: {me_row}");
            assert_eq!(me_row["required"], true, "{root:?}: {me_row}");
        };

        // 1. Corrupt Me voiceprints.json fails the required `me` check without aborting doctor.
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let mut me = Person::new(lib.new_person_id(), "Alex Synthetic");
        me.is_self = true;
        lib.write(|tx| tx.save_person(&me)).unwrap();
        std::fs::write(
            lib.person_dir(&me.id)
                .join(broscribe_core::paths::VOICEPRINTS_JSON),
            b"{truncated-json",
        )
        .unwrap();
        assert_me_problem(tmp.path());

        // 2. Unreadable `people/` (replaced by a file) fails `me` without aborting doctor.
        let tmp2 = tempfile::tempdir().unwrap();
        let lib2 = Library::open(tmp2.path().join("library")).unwrap();
        let people_path = lib2.root().join(broscribe_core::paths::PEOPLE_DIR);
        let _ = std::fs::remove_dir_all(&people_path);
        std::fs::write(&people_path, b"not-a-directory").unwrap();
        assert_me_problem(tmp2.path());

        // 3. Unreadable model replacement directory causes `store.doctor` to error;
        //    doctor turns each error into a failing required `model` check and finishes.
        let tmp3 = tempfile::tempdir().unwrap();
        Library::open(tmp3.path().join("library")).unwrap();
        let data3 = tmp3.path().join("data");
        std::fs::create_dir_all(&data3).unwrap();
        std::fs::write(data3.join(".model-replacements"), b"not-a-directory").unwrap();
        let report3 = run_doctor(tmp3.path());
        let failed_models: Vec<_> = report3["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| {
                row["check"] == "model" && row["state"] == "problem" && row["required"] == true
            })
            .collect();
        assert!(
            !failed_models.is_empty(),
            "expected required failing model rows: {report3}"
        );
        assert!(
            failed_models.iter().any(|row| {
                row["detail"]
                    .as_str()
                    .is_some_and(|detail| detail.contains("not a directory"))
            }),
            "expected store.doctor Err detail mentioning 'not a directory': {failed_models:?}"
        );
    }
}
