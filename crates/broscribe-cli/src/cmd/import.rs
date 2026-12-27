//! `import` (file, folder, manifest) and `identity calibrate`, through the
//! pipeline. Progress goes to stderr; results to stdout.

use std::path::{Path, PathBuf};

use broscribe_core::config::Config;
use broscribe_core::render::format_hms;
use broscribe_core::schema::{Handling, ImportKind, Participant};
use broscribe_core::{Error, Library, MeetingId, Result, names, ops};
use broscribe_models::Registry;
use broscribe_models::llm::ProviderRegistry;
use broscribe_pipeline::import::{
    FolderReport, ImportModels, MoveRecovery, PreparedImport, import_file_with_recoveries,
    import_media_folder_without_moves, import_media_without_moves, is_media_source,
    save_transcript,
};
use broscribe_pipeline::{
    BatchOptions, CalibrateOptions, Env, ImportOptions, ImportOutcome, calibrate, import_folder,
    import_manifest, manifest,
};
use serde_json::{Value, json};

use super::write_value;
use crate::args::parse_start;
use crate::cli::{HandlingArg, ImportArgs, ImportCmd, ImportKindArg};
use crate::{Ctx, Deps, to_value};

mod transcript;

/// A `--participant` value: `Name <email>`, `<email>`, an e-mail or a name.
#[derive(Clone, Debug, PartialEq, Eq)]
struct ParticipantArg {
    name: Option<String>,
    email: Option<String>,
}

fn parse_participant(s: &str) -> Result<ParticipantArg> {
    let invalid = || {
        Error::InvalidInput(
            "not a participant (expected \"Name <email>\", a name or an e-mail)".into(),
        )
    };
    let s = s.trim();
    if let Some((name, rest)) = s.split_once('<') {
        let email = rest.trim().strip_suffix('>').ok_or_else(invalid)?.trim();
        if !names::is_email(email) {
            return Err(invalid());
        }
        let name = name.trim();
        return Ok(ParticipantArg {
            name: (!name.is_empty()).then(|| name.to_owned()),
            email: Some(email.to_owned()),
        });
    }
    if s.is_empty() || s.contains('>') {
        return Err(invalid());
    }
    if s.contains('@') && !s.contains(char::is_whitespace) {
        if !names::is_email(s) {
            return Err(invalid());
        }
        return Ok(ParticipantArg {
            name: None,
            email: Some(s.to_owned()),
        });
    }
    Ok(ParticipantArg {
        name: Some(s.to_owned()),
        email: None,
    })
}

/// The same participant: equal folded e-mails when both have one, else
/// equal folded names, or the same known person (the user included). An
/// address that did not lead to the known person of that name is a namesake's.
fn same_participant(a: &Participant, b: &Participant) -> bool {
    let key = |v: Option<&str>| v.map(manifest::fold).filter(|s| !s.is_empty());
    let same_name = key(a.name.as_deref()).is_some_and(|n| Some(n) == key(b.name.as_deref()));
    let known = |p: &Participant| p.is_self || p.person_id.is_some();
    let same_key = match (key(a.email.as_deref()), key(b.email.as_deref())) {
        (Some(x), Some(y)) => x == y,
        (Some(_), None) => same_name && !known(b),
        (None, Some(_)) => same_name && !known(a),
        (None, None) => same_name,
    };
    same_key || (a.is_self && b.is_self) || (a.person_id.is_some() && a.person_id == b.person_id)
}

/// Match participants at save time only. Temporary transcripts carry names
/// and e-mails, never links to people in a library.
fn participants_from_args(
    lib: Option<&Library>,
    config: &Config,
    args: &[String],
    prepared: Option<&PreparedImport>,
) -> Result<Vec<Participant>> {
    let participants = if args.is_empty()
        && let Some(p) = prepared
    {
        p.meeting
            .participants
            .iter()
            .map(|participant| ParticipantArg {
                name: participant.name.clone(),
                email: participant.email.clone(),
            })
            .collect()
    } else {
        args.iter()
            .map(|arg| parse_participant(arg))
            .collect::<Result<Vec<_>>>()?
    };
    if participants.is_empty() {
        return Ok(Vec::new());
    }
    let people = lib
        .map(Library::list_people)
        .transpose()?
        .unwrap_or_default();
    let mut out: Vec<Participant> = Vec::new();
    for p in participants {
        let matched = manifest::match_person(&people, p.name.as_deref(), p.email.as_deref());
        let is_self = lib.is_some()
            && (manifest::is_user(&config.setup, p.name.as_deref(), p.email.as_deref())
                || matched.is_some_and(|person| person.is_self));
        let participant = Participant {
            name: p.name,
            email: p.email,
            is_self,
            person_id: if is_self {
                people
                    .iter()
                    .find(|person| person.is_self)
                    .map(|person| person.id.clone())
            } else {
                matched.map(|person| person.id.clone())
            },
            evidence: Vec::new(),
        };
        match out.iter_mut().find(|q| same_participant(q, &participant)) {
            Some(known) => {
                if known.email.is_none() {
                    known.email = participant.email;
                }
                if known.name.is_none() {
                    known.name = participant.name;
                }
                if known.person_id.is_none() && !known.is_self {
                    known.person_id = participant.person_id;
                    known.is_self = participant.is_self;
                }
            }
            None => out.push(participant),
        }
    }
    Ok(out)
}

/// Adds `participants` to meetings that were imported before (a new import
/// takes them through its options), keeping the entries already there.
fn add_participants(
    lib: &Library,
    meetings: &[MeetingId],
    participants: &[Participant],
) -> Result<()> {
    if participants.is_empty() || meetings.is_empty() {
        return Ok(());
    }
    ops::with_index(lib, |tx, index| {
        let mut participants = participants.to_vec();
        tx.clear_missing_participant_links(&mut participants)?;
        for id in meetings {
            let mut m = tx.load_meeting(id)?;
            // Deduplication is by file contents, independent of the requested kind.
            if !m.import_kind.is_meeting() {
                continue;
            }
            let before = m.participants.len();
            for p in &participants {
                if !m.participants.iter().any(|q| same_participant(q, p)) {
                    m.participants.push(p.clone());
                }
            }
            if m.participants.len() != before {
                m.updated_at = broscribe_core::schema::now();
                tx.save_meeting(&m)?;
                index.upsert_meeting(tx, &m)?;
            }
        }
        Ok(())
    })
}

fn env<'a>(
    deps: &'a Deps,
    lib: &'a Library,
    config: &'a Config,
    progress: &'a dyn broscribe_pipeline::ProgressSink,
) -> Env<'a> {
    Env {
        lib,
        config,
        decoders: &deps.decoder,
        probe: deps.process.as_ref(),
        execution: &deps.execution,
        progress: Some(progress),
    }
}

fn asr_takes_language(data_dir: &Path, config: &Config, lang: &str) -> Result<bool> {
    let registry = Registry::load(data_dir)?;
    Ok(registry
        .get(&config.profile.asr)
        .is_some_and(|entry| entry.takes_language() && entry.recognises_language(lang)))
}

fn outcome_line(o: &ImportOutcome) -> String {
    if o.already_exists {
        return format!(
            "Already imported: {} ({})",
            o.meeting_id,
            o.source_path.display()
        );
    }
    let kept_note = if o.kept_job_folders.is_empty() {
        String::new()
    } else {
        let count = o.kept_job_folders.len();
        let suffix = if count == 1 { "" } else { "s" };
        format!(
            ". Kept {count} finished import folder{suffix} in place ({})",
            o.kept_job_folders[0].reason
        )
    };
    format!(
        "Imported {}  {}  {}: {} segments, {} speakers ({} named automatically, {} suggested){}{}",
        o.meeting_id,
        o.title.as_deref().unwrap_or("(untitled)"),
        format_hms(o.duration_s),
        o.segments,
        o.speakers,
        o.auto_named,
        o.suggested,
        if o.copied_from_managed_storage {
            ". Copied into the library from BroScribe storage."
        } else {
            ""
        },
        kept_note,
    )
}

fn completed_move_line(r: &MoveRecovery) -> Option<String> {
    r.meeting_id.as_ref().map(|id| {
        format!(
            "Finished the interrupted import of {}: imported as {id}{}",
            r.source.display(),
            if r.source_kept_in_managed_storage {
                ". The original stayed in BroScribe storage."
            } else {
                ""
            },
        )
    })
}

/// Follow-ups of other files' interrupted `move` imports that an import's
/// recovery completed (their jobs are gone, so these are the only ones they
/// get): search vectors and retention, and the enrichment `auto_enrich`
/// gives a single-file import (never a file of a folder import). Returns
/// the enrichment result, as [`super::enrich::queue_after_import`].
pub(super) fn follow_up_completed_moves(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    moves: &[MoveRecovery],
) -> Value {
    let publications: Vec<_> = moves
        .iter()
        .filter_map(|recovery| recovery.publication.clone())
        .collect();
    for publication in &publications {
        refresh_recovered_search(ctx, lib, config, publication);
    }
    super::retain_publications(ctx, lib, &publications);
    let single: Vec<_> = moves
        .iter()
        .filter(|r| !r.folder && r.enrichment_allowed)
        .filter_map(|r| r.publication.clone())
        .collect();
    let approval = super::enrich::Approval::Settings;
    super::enrich::queue_after_import(ctx, lib, &single, approval, false)
}

pub(super) fn refresh_import_search(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    publications: &[broscribe_core::publication::TranscriptRevision],
) {
    if let Err(error) = super::refresh_vectors(ctx, lib, config, publications) {
        ctx.note(format!("note: search vectors not updated: {error}"));
    }
}

fn refresh_recovered_search(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    publication: &broscribe_pipeline::vectors::SearchPublication,
) {
    if let Err(error) = broscribe_pipeline::vectors::refresh_publication_with(
        lib,
        publication,
        config,
        "",
        ctx.data_dir(),
        || ctx.text_model(config),
    ) {
        ctx.note(format!("note: search vectors not updated: {error}"));
    }
}

/// Both enrichment results of one import (`Null`: none tried), each as
/// [`super::enrich::queue_after_import`] gives it: every queued job, refused
/// meeting and transaction error of either is kept, `a`'s first.
fn merge_enrichment(a: Value, b: Value) -> Value {
    match (a, b) {
        (Value::Null, v) | (v, Value::Null) => v,
        (a, b) => {
            let both = |key: &str| -> Vec<Value> {
                [&a, &b]
                    .into_iter()
                    .filter_map(|v| v[key].as_array())
                    .flatten()
                    .cloned()
                    .collect()
            };
            json!({
                "queued": both("queued"),
                "failed": both("failed"),
                "errors": both("errors"),
            })
        }
    }
}

fn import_manifest_input(args: &ImportArgs) -> Result<Option<manifest::Manifest>> {
    if let Some(content) = &args.manifest_content {
        return manifest::parse(&content.to_string()).map(Some);
    }
    args.manifest.as_deref().map(manifest::read).transpose()
}

fn manifest_has_audio(entry: &manifest::ManifestMeeting, file_ok: impl Fn(&Path) -> bool) -> bool {
    if entry.sources.is_empty() {
        file_ok(&entry.audio_path)
    } else {
        file_ok(&entry.audio_path) && entry.sources.iter().all(|s| file_ok(&s.path))
    }
}

fn utf8_recording_paths(recordings: &[PathBuf]) -> Result<Vec<String>> {
    recordings
        .iter()
        .map(|path| {
            path.to_str().map(str::to_owned).ok_or_else(|| {
                Error::InvalidInput(format!(
                    "Recording path is not valid UTF-8: {}",
                    path.display()
                ))
            })
        })
        .collect()
}

fn preview_json_payload(
    kind: &str,
    recordings: &[PathBuf],
    skipped: &[PathBuf],
    issues: Value,
    import_kind: ImportKind,
    mcp: bool,
    transcribe_only: bool,
) -> Result<(Value, Vec<String>)> {
    let count = recordings.len();
    let recording_paths = utf8_recording_paths(recordings)?;
    let mut value = json!({
        "dry_run": true, "kind": kind, "count": count, "recordings": recording_paths,
        "import_kind": import_kind, "diarize": import_kind.is_meeting(), "issues": issues,
    });
    if mcp {
        value["skipped_count"] = json!(skipped.len());
        return Ok((value, Vec::new()));
    }
    let skipped_display: Vec<String> = skipped
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    value["skipped"] = json!(skipped_display);
    if transcribe_only {
        value["transcribe_only"] = json!(true);
    }
    Ok((value, skipped_display))
}

fn preview(ctx: &mut Ctx<'_>, a: &ImportArgs, import_kind: ImportKind) -> Result<()> {
    use broscribe_core::import_files::{folder_media, is_media};

    let mcp = ctx.request_library.is_some();
    let eligible = |path: &Path| {
        if mcp {
            is_media_source(path)
        } else {
            path.is_file()
        }
    };
    let (kind, recordings, skipped, issues) = if let Some(manifest) = import_manifest_input(a)? {
        let mut recordings = Vec::new();
        let mut skipped = Vec::new();
        for m in &manifest.meetings {
            if manifest_has_audio(m, eligible) {
                recordings.push(m.audio_path.clone());
            } else {
                skipped.push(m.audio_path.clone());
            }
        }
        ("manifest", recordings, skipped, to_value(&manifest.issues)?)
    } else {
        let path = a
            .path
            .as_deref()
            .ok_or_else(|| Error::InvalidInput("give a file or folder to inspect".into()))?;
        a.participants
            .iter()
            .try_for_each(|value| parse_participant(value).map(|_| ()))?;
        a.date.as_deref().map(parse_start).transpose()?;
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_dir() => {
                let (mut recordings, mut skipped) =
                    folder_media(path).map_err(|e| Error::io_at(path, e))?;
                if mcp {
                    recordings.retain(|path| {
                        if eligible(path) {
                            return true;
                        }
                        skipped.push(path.clone());
                        false
                    });
                }
                ("folder", recordings, skipped, json!([]))
            }
            Ok(meta) if meta.is_file() && is_media(path) && eligible(path) => {
                ("file", vec![path.into()], Vec::new(), json!([]))
            }
            Ok(_) => ("file", Vec::new(), vec![path.into()], json!([])),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(Error::NotFound(path.display().to_string()));
            }
            Err(e) => return Err(Error::io_at(path, e)),
        }
    };
    let count = recordings.len();
    let (value, skipped_display) = preview_json_payload(
        kind,
        &recordings,
        &skipped,
        issues.clone(),
        import_kind,
        mcp,
        a.transcribe_only,
    )?;
    if mcp {
        return ctx.emit_json(value);
    }
    ctx.emit(value, |out| {
        writeln!(out, "{kind}: {count} recording(s)")?;
        for path in &skipped_display {
            writeln!(out, "Skipped: {path}")?;
        }
        if let Some(issues) = issues.as_array() {
            for issue in issues {
                super::write_value(out, issue, 0)?;
            }
        }
        Ok(())
    })
}

fn checked_kind(a: &ImportArgs) -> Result<ImportKind> {
    if a.no_diarize && a.kind == Some(ImportKindArg::Meeting) {
        return Err(Error::InvalidInput(
            "--no-diarize conflicts with --kind meeting".into(),
        ));
    }
    let kind = if a.no_diarize || a.kind == Some(ImportKindArg::OtherAudio) {
        ImportKind::OtherAudio
    } else {
        ImportKind::Meeting
    };
    if (a.manifest.is_some() || a.manifest_content.is_some())
        && (!kind.is_meeting() || a.transcribe_only)
    {
        return Err(Error::InvalidInput(
            "A manifest imports meetings into the library.".into(),
        ));
    }
    if !kind.is_meeting() && a.enrich {
        return Err(Error::InvalidInput(
            "--enrich requires --kind meeting".into(),
        ));
    }
    if a.out.is_some() && (!a.transcribe_only || a.dry_run) {
        return Err(Error::InvalidInput(
            "Use out only with --transcribe-only and without --dry-run.".into(),
        ));
    }
    if a.transcribe_only && a.path.as_deref().is_none_or(|path| !path.is_file()) {
        return Err(Error::InvalidInput(
            "--transcribe-only requires a single recording file.".into(),
        ));
    }
    Ok(kind)
}

pub(super) fn import(ctx: &mut Ctx<'_>, mut a: ImportArgs) -> Result<()> {
    let prepared = match a.action.take() {
        Some(ImportCmd::ExportTranscript { .. }) => return transcript::export(ctx),
        Some(ImportCmd::SaveTranscript { handling, .. }) => {
            a.handling = handling;
            Some(transcript::read_save_spec(ctx, &mut a)?)
        }
        None => None,
    };
    let kind = match &prepared {
        Some(p) => p.meeting.import_kind,
        None => checked_kind(&a)?,
    };
    if !kind.is_meeting()
        && (!a.participants.is_empty()
            || prepared
                .as_ref()
                .is_some_and(|p| !p.meeting.participants.is_empty()))
    {
        return Err(Error::InvalidInput(
            "Participants require a meeting import.".into(),
        ));
    }
    if a.title.is_some() && a.path.as_deref().is_some_and(Path::is_dir) {
        return Err(Error::InvalidInput(
            "Choose a single recording to specify a title.".into(),
        ));
    }
    let mcp = ctx.request_library.is_some();
    let mut handling = a.handling.map(|h| match h {
        HandlingArg::Copy => Handling::Copy,
        HandlingArg::Reference => Handling::Reference,
        HandlingArg::Move => Handling::Move,
    });
    if a.dry_run && !mcp {
        return preview(ctx, &a, kind);
    }
    let config = ctx.config()?;
    if mcp {
        let resolved = handling.unwrap_or(config.import_handling);
        if resolved == Handling::Move {
            return Err(Error::InvalidInput("MCP imports require Copy or Reference. Choose a handling explicitly or change the default in BroScribe.".into()));
        }
        handling = Some(resolved);
    }
    if a.dry_run {
        return preview(ctx, &a, kind);
    }
    let mut notes = Vec::new();
    if a.manifest.is_none()
        && a.manifest_content.is_none()
        && let Some(lang) = &a.lang
        && !asr_takes_language(ctx.data_dir(), &config, lang)?
    {
        let note = format!(
            "--lang {lang} has no effect on recognition with {}.",
            config.profile.asr
        );
        ctx.note(format!("note: {note}"));
        notes.push(note);
    }
    if a.transcribe_only {
        return transcript::transcribe(ctx, &config, &a, kind);
    }
    let deps = ctx.deps;
    // Pin the destination before a requested import begins.
    let requested_confirmation = if a.enrich {
        let providers = ProviderRegistry::load_with_config(ctx.data_dir(), &config)?;
        Some(broscribe_pipeline::enrich::llm_confirmation(&config, &providers, None)?.1)
    } else {
        None
    };
    let lib = if mcp {
        ctx.library_existing(&config)?
    } else {
        ctx.create_library(&config)?
    };

    if let Some(manifest) = import_manifest_input(&a)? {
        if mcp
            && manifest.meetings.iter().any(|entry| {
                !manifest_has_audio(entry, |path| {
                    broscribe_core::import_files::is_media(path)
                        && (!path.exists() || is_media_source(path))
                })
            })
        {
            return Err(Error::InvalidInput(
                "manifest audio paths must name supported audio or video files".into(),
            ));
        }
        let existing = if a.enrich {
            super::enrich::unenriched_manifest_meetings(&lib, &manifest)?
        } else {
            Vec::new()
        };
        let mut models = deps.models.load(&config.profile)?;
        let run_manifest = if mcp {
            broscribe_pipeline::batch::import_manifest_without_decode_details
        } else {
            import_manifest
        };
        let summary = run_manifest(
            &env(deps, &lib, &config, &ctx.background_notes()),
            &mut models,
            &manifest,
            &BatchOptions {
                handling,
                encoder: broscribe_platform_native::NativePlatform::audio_encoder(),
            },
        )?;
        drop(models);
        for n in &summary.notes {
            ctx.note(n);
        }
        refresh_import_search(ctx, &lib, &config, &summary.search);
        let retention = broscribe_pipeline::retention::apply_targets(
            &lib,
            ctx.data_dir(),
            ctx.deps.process.as_ref(),
            &summary.retention,
            &ctx.paths.cache_dir,
        );
        super::report_retention(ctx, retention.as_ref());
        let mut value = to_value(&summary)?;
        if a.enrich {
            let mut revisions = summary.search;
            let published: std::collections::HashSet<_> =
                revisions.iter().map(|rev| rev.meeting().clone()).collect();
            revisions.extend(
                existing
                    .into_iter()
                    .filter(|rev| !published.contains(rev.meeting())),
            );
            value["enrichment"] = super::enrich::queue_after_import(
                ctx,
                &lib,
                &revisions,
                requested_confirmation.as_deref().into(),
                true,
            );
        }
        return ctx.emit(value.clone(), |out| write_value(out, &value, 0));
    }

    let Some(path) = a.path.as_deref() else {
        return Err(Error::InvalidInput(
            "give a file or folder to import, or --manifest <file>".into(),
        ));
    };
    let participants =
        participants_from_args(Some(&lib), &config, &a.participants, prepared.as_ref())?;
    let opts = ImportOptions {
        kind,
        handling,
        language: a.lang.clone(),
        auto_language: a.auto_language,
        title: a.title.clone(),
        started_at: a.date.as_deref().map(parse_start).transpose()?,
        started_at_guessed: false,
        participants: participants.clone(),
        setup_session: None,
    };
    if !path.exists() {
        return Err(Error::NotFound(path.display().to_string()));
    }
    if mcp && !path.is_dir() && !is_media_source(path) {
        return Err(Error::InvalidInput(
            "choose a supported audio or video file".into(),
        ));
    }
    let progress = ctx.background_notes();
    let env = env(deps, &lib, &config, &progress);
    let mut completed = Vec::new();
    let result = if let Some(prepared) = prepared {
        save_transcript(
            &env,
            deps.models.as_ref(),
            path,
            &opts,
            prepared,
            &mut completed,
        )
    } else {
        let (mut full, mut speech);
        let models = match kind {
            ImportKind::Meeting => {
                full = deps.models.load(&config.profile)?;
                ImportModels::Meeting(&mut full)
            }
            ImportKind::OtherAudio => {
                speech = deps.models.load_speech(&config.profile)?;
                ImportModels::Speech(&mut speech)
            }
        };
        if path.is_dir() {
            let report = if mcp {
                import_media_folder_without_moves(&env, models, path, &opts)?
            } else {
                import_folder(&env, models, path, &opts)?
            };
            return finish_folder(
                ctx,
                &env,
                report,
                &participants,
                &notes,
                requested_confirmation.as_deref(),
            );
        }
        if mcp {
            import_media_without_moves(&env, models, path, &opts, &|| ctx.check_request_cancelled())
        } else {
            import_file_with_recoveries(&env, models, path, &opts, &mut completed)
        }
    };
    let outcome = match result {
        Ok(o) => o,
        Err(e) => {
            follow_up_completed_moves(ctx, &lib, &config, &completed);
            return Err(e);
        }
    };
    if outcome.already_exists && outcome.import_kind.is_meeting() {
        add_participants(
            &lib,
            std::slice::from_ref(&outcome.meeting_id),
            &participants,
        )?;
    }
    if outcome.use_configured_search {
        refresh_import_search(ctx, &lib, &config, outcome.publication.as_slice());
    } else if let Some(publication) = &outcome.publication {
        refresh_recovered_search(ctx, &lib, &config, publication);
    }
    super::retain_publications(ctx, &lib, outcome.publication.as_slice());
    let moved = follow_up_completed_moves(ctx, &lib, &config, &completed);
    let mut value = to_value(&outcome)?;
    let enrichment = if !outcome.enrichment_allowed {
        Value::Null
    } else {
        super::enrich::queue_after_import(
            ctx,
            &lib,
            outcome.publication.as_slice(),
            requested_confirmation.as_deref().into(),
            false,
        )
    };
    if !outcome.already_exists || !moved.is_null() {
        value["enrichment"] = merge_enrichment(enrichment, moved);
    }
    value["completed_moves"] = to_value(&completed)?;
    value["notes"] = json!(notes);
    value["participants"] = json!(if outcome.import_kind.is_meeting() {
        participants.len()
    } else {
        0
    });
    ctx.emit(value, |out| {
        writeln!(out, "{}", outcome_line(&outcome))?;
        for line in completed.iter().filter_map(completed_move_line) {
            writeln!(out, "{line}")?;
        }
        Ok(())
    })
}

fn finish_folder(
    ctx: &mut Ctx<'_>,
    env: &Env<'_>,
    report: FolderReport,
    participants: &[Participant],
    notes: &[String],
    requested_confirmation: Option<&str>,
) -> Result<()> {
    let (lib, config) = (env.lib, env.config);
    let existing: Vec<MeetingId> = report
        .imported
        .iter()
        .filter(|o| o.already_exists)
        .map(|o| o.meeting_id.clone())
        .collect();
    add_participants(lib, &existing, participants)?;
    let publications: Vec<_> = report
        .imported
        .iter()
        .filter(|outcome| outcome.use_configured_search)
        .filter_map(|outcome| outcome.publication.clone())
        .collect();
    for publication in report
        .imported
        .iter()
        .filter(|outcome| !outcome.use_configured_search)
        .filter_map(|outcome| outcome.publication.as_ref())
    {
        refresh_recovered_search(ctx, lib, config, publication);
    }
    refresh_import_search(ctx, lib, config, &publications);
    let completed: Vec<_> = report
        .imported
        .iter()
        .filter_map(|outcome| outcome.publication.clone())
        .collect();
    super::retain_publications(ctx, lib, &completed);
    let moved = follow_up_completed_moves(ctx, lib, config, &report.completed_moves);
    let mut value = to_value(&report)?;
    let mut enrichment = Value::Null;
    if requested_confirmation.is_some() {
        let new: Vec<_> = report
            .imported
            .iter()
            .filter(|o| o.enrichment_allowed)
            .filter_map(|o| o.publication.clone())
            .collect();
        enrichment =
            super::enrich::queue_after_import(ctx, lib, &new, requested_confirmation.into(), false);
    }
    let enrichment = merge_enrichment(enrichment, moved);
    if requested_confirmation.is_some() || !enrichment.is_null() {
        value["enrichment"] = enrichment;
    }
    value["notes"] = json!(notes);
    let has_meetings = report
        .imported
        .iter()
        .any(|outcome| outcome.import_kind.is_meeting());
    value["participants"] = json!(if has_meetings { participants.len() } else { 0 });
    ctx.emit(value, |out| {
        for o in &report.imported {
            writeln!(out, "{}", outcome_line(o))?;
        }
        for line in report
            .completed_moves
            .iter()
            .filter_map(completed_move_line)
        {
            writeln!(out, "{line}")?;
        }
        for f in &report.failed {
            writeln!(
                out,
                "Failed {}: [{}] {}",
                f.path.display(),
                f.code,
                f.message
            )?;
        }
        writeln!(
            out,
            "{} imported, {} failed.",
            report.imported.len(),
            report.failed.len()
        )
    })
}

pub(super) fn calibrate_cmd(ctx: &mut Ctx<'_>, manifest_path: &Path) -> Result<()> {
    let deps = ctx.deps;
    let config = ctx.config()?;
    let lib = ctx.create_library(&config)?;
    let manifest = manifest::read(manifest_path)?;
    let mut models = deps.models.load(&config.profile)?;
    let report = calibrate(
        &env(deps, &lib, &config, &ctx.background_notes()),
        &mut models,
        &manifest,
        ctx.paths.data_dir.as_path(),
        &CalibrateOptions {
            include_names: false,
        },
    )?;
    let value: Value = to_value(&report)?;
    ctx.emit(value.clone(), |out| {
        writeln!(out, "Calibration for {}:", config.profile.speaker_embedding)?;
        write_value(out, &value, 1)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn participant_forms() {
        let p = parse_participant(" Ana Example <ana@example.com> ").unwrap();
        assert_eq!(p.name.as_deref(), Some("Ana Example"));
        assert_eq!(p.email.as_deref(), Some("ana@example.com"));
        let p = parse_participant("<bo@example.com>").unwrap();
        assert_eq!((p.name, p.email.as_deref()), (None, Some("bo@example.com")));
        let p = parse_participant("bo@example.com").unwrap();
        assert_eq!(p.email.as_deref(), Some("bo@example.com"));
        let p = parse_participant("Bo Test").unwrap();
        assert_eq!((p.name.as_deref(), p.email), (Some("Bo Test"), None));
        for bad in [
            "Ana <not-an-email>",
            "Ana <ana@example.com",
            "  ",
            "@",
            "ana@",
            "ana@@example.com",
            "Ana <@example.com>",
            "Ana <ana@@example.com>",
            "Ana <<ana@example.com>>",
        ] {
            let error = parse_participant(bad).unwrap_err().to_string();
            // It can reach a log: never the participant itself.
            assert!(!error.contains("example.com"), "{error}");
        }
    }

    #[test]
    fn merged_enrichment_keeps_every_outcome_of_both_results_in_either_order() {
        let current = json!({
            "queued": [],
            "failed": [{"meeting_id": "m-current", "code": "schema", "message": "unreadable record"}],
            "errors": [{"code": "io", "message": "commit failed"}],
        });
        let recovered = json!({
            "queued": ["job-recovered"],
            "failed": [],
            "errors": [{"code": "library_busy", "message": "queue lock held"}],
        });
        assert_eq!(
            merge_enrichment(current.clone(), recovered.clone()),
            json!({
                "queued": ["job-recovered"],
                "failed": [{"meeting_id": "m-current", "code": "schema", "message": "unreadable record"}],
                "errors": [
                    {"code": "io", "message": "commit failed"},
                    {"code": "library_busy", "message": "queue lock held"},
                ],
            })
        );
        assert_eq!(
            merge_enrichment(recovered.clone(), current.clone()),
            json!({
                "queued": ["job-recovered"],
                "failed": [{"meeting_id": "m-current", "code": "schema", "message": "unreadable record"}],
                "errors": [
                    {"code": "library_busy", "message": "queue lock held"},
                    {"code": "io", "message": "commit failed"},
                ],
            })
        );
        assert_eq!(merge_enrichment(Value::Null, recovered.clone()), recovered);
        assert_eq!(merge_enrichment(current.clone(), Value::Null), current);
        assert_eq!(merge_enrichment(Value::Null, Value::Null), Value::Null);
    }

    #[test]
    fn repeated_participants_are_stored_once() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let args: Vec<String> = [
            "Ana Example <ana@example.com>",
            "<ANA@example.com>",
            "Bo Test",
            " bo test ",
            "Bo Test <bo@example.com>",
        ]
        .map(String::from)
        .to_vec();
        let out = participants_from_args(Some(&lib), &Config::default(), &args, None).unwrap();
        let keys: Vec<_> = out
            .iter()
            .map(|p| (p.name.as_deref(), p.email.as_deref()))
            .collect();
        assert_eq!(
            keys,
            [
                (Some("Ana Example"), Some("ana@example.com")),
                (Some("Bo Test"), Some("bo@example.com")),
            ]
        );
    }

    #[test]
    fn a_duplicate_with_an_address_links_an_unknown_alias_in_either_order() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let id = broscribe_core::PersonId::parse("p-000001").unwrap();
        let mut person = broscribe_core::schema::Person::new(id.clone(), "Sam Test");
        person.emails.push("a@example.com".into());
        for is_self in [false, true] {
            person.is_self = is_self;
            ops::with_index(&lib, |tx, _| tx.save_person(&person)).unwrap();
            let mut args = ["Alias", "Alias <a@example.com>"].map(String::from);
            for _ in 0..2 {
                let rows =
                    participants_from_args(Some(&lib), &Config::default(), &args, None).unwrap();
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].person_id.as_ref(), Some(&id));
                assert_eq!(rows[0].is_self, is_self);
                args.reverse();
            }
        }
    }

    #[test]
    fn a_guests_address_never_goes_to_a_known_namesake() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let id = broscribe_core::PersonId::parse("p-000001").unwrap();
        let mut sam = broscribe_core::schema::Person::new(id.clone(), "Sam Test");
        sam.emails.push("a@example.com".into());
        ops::with_index(&lib, |tx, _| tx.save_person(&sam)).unwrap();
        let rows = |args: [&str; 2]| {
            let args = args.map(String::from);
            participants_from_args(Some(&lib), &Config::default(), &args, None)
                .unwrap()
                .into_iter()
                .map(|p| (p.email, p.person_id))
                .collect::<Vec<_>>()
        };
        let guest = (Some("b@example.com".to_owned()), None);
        let known = (None, Some(id.clone()));
        assert_eq!(
            rows(["Sam Test", "Sam Test <b@example.com>"]),
            [known.clone(), guest.clone()]
        );
        assert_eq!(
            rows(["Sam Test <b@example.com>", "Sam Test"]),
            [guest, known]
        );
        assert_eq!(
            rows(["Sam Test", "Sam Test <a@example.com>"]),
            [(Some("a@example.com".to_owned()), Some(id))]
        );
    }

    #[cfg(unix)]
    #[test]
    fn preview_handles_non_utf8_skipped_and_rejects_non_utf8_media_without_panicking() {
        use clap::Parser as _;
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let deps = crate::Deps::fake(root);
        let paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();

        // Always verify payload construction directly (works on APFS as well as Linux).
        let valid_rec = PathBuf::from("/synthetic/meeting.wav");
        let bad_skipped = PathBuf::from(OsString::from_vec(b"/synthetic/notes-\xff.txt".to_vec()));
        let bad_media = PathBuf::from(OsString::from_vec(b"/synthetic/rec-\xff.wav".to_vec()));

        let (cli_val, skipped_display) = preview_json_payload(
            "folder",
            std::slice::from_ref(&valid_rec),
            std::slice::from_ref(&bad_skipped),
            json!([]),
            ImportKind::Meeting,
            false,
            false,
        )
        .expect("CLI payload must handle non-UTF-8 skipped entry without panicking");
        assert_eq!(cli_val["count"], 1);
        assert_eq!(cli_val["recordings"], json!(["/synthetic/meeting.wav"]));
        assert_eq!(skipped_display.len(), 1);
        assert!(skipped_display[0].contains("notes-"));
        assert_eq!(cli_val["skipped"], json!(skipped_display));

        let (mcp_val, mcp_skipped) = preview_json_payload(
            "folder",
            std::slice::from_ref(&valid_rec),
            std::slice::from_ref(&bad_skipped),
            json!([]),
            ImportKind::Meeting,
            true,
            false,
        )
        .expect("MCP payload must handle non-UTF-8 skipped entry without panicking");
        assert_eq!(mcp_val["count"], 1);
        assert_eq!(mcp_val["skipped_count"], 1);
        assert!(mcp_val.get("skipped").is_none());
        assert!(mcp_skipped.is_empty());

        for mcp in [false, true] {
            let err = preview_json_payload(
                "folder",
                std::slice::from_ref(&bad_media),
                &[],
                json!([]),
                ImportKind::Meeting,
                mcp,
                false,
            )
            .expect_err("non-UTF-8 media path must return invalid_input");
            assert_eq!(err.code(), "invalid_input", "mcp={mcp}: {err}");
        }

        let run_preview = |folder: &Path, json_mode: bool, mcp: bool| {
            let args = match crate::cli::Cli::try_parse_from([
                "broscribe",
                "import",
                "--dry-run",
                folder.to_str().unwrap(),
            ])
            .unwrap()
            .command
            {
                crate::cli::Command::Import(a) => a,
                other => panic!("{other:?}"),
            };
            let mut out = Vec::new();
            let mut err = Vec::new();
            let res = Ctx::scoped(
                &deps,
                json_mode,
                None,
                paths.clone(),
                None,
                &mut out,
                &mut err,
                |ctx| {
                    if mcp {
                        ctx.request_library = Some(paths.default_library_dir.clone());
                    }
                    preview(ctx, &args, ImportKind::Meeting)
                },
            );
            (res, String::from_utf8_lossy(&out).into_owned())
        };

        // 1. Valid recording alongside a non-UTF-8 skipped entry succeeds on CLI
        //    (both text and JSON) and MCP without panicking.
        let skipped_dir = root.join("with-skipped");
        std::fs::create_dir_all(&skipped_dir).unwrap();
        let valid_wav = skipped_dir.join("meeting.wav");
        std::fs::write(&valid_wav, b"RIFF0000WAVE").unwrap();
        let non_utf8_note = skipped_dir.join(OsString::from_vec(b"notes-\xff.txt".to_vec()));
        if std::fs::write(&non_utf8_note, b"synthetic").is_ok() {
            let (res, text) = run_preview(&skipped_dir, false, false);
            res.expect("text preview must tolerate non-UTF-8 skipped entries");
            assert!(text.contains("folder: 1 recording(s)"), "{text}");
            assert!(text.contains("Skipped:"), "{text}");

            let (res, json_out) = run_preview(&skipped_dir, true, false);
            res.expect("JSON preview must tolerate non-UTF-8 skipped entries");
            let parsed: Value = serde_json::from_str(&json_out).unwrap();
            assert_eq!(parsed["count"], 1, "{parsed}");
            assert_eq!(parsed["recordings"], json!([valid_wav.to_str().unwrap()]));
            assert_eq!(parsed["skipped"].as_array().unwrap().len(), 1, "{parsed}");

            let (res, mcp_out) = run_preview(&skipped_dir, true, true);
            res.expect("MCP preview must tolerate non-UTF-8 skipped entries");
            let parsed: Value = serde_json::from_str(&mcp_out).unwrap();
            assert_eq!(parsed["count"], 1, "{parsed}");
            assert_eq!(parsed["skipped_count"], 1, "{parsed}");
            assert!(parsed.get("skipped").is_none(), "{parsed}");
        }

        // 2. A non-UTF-8 media filename returns structured `invalid_input` rather
        //    than panicking inside `serde_json::json!`.
        let media_dir = root.join("with-bad-media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let non_utf8_wav = media_dir.join(OsString::from_vec(b"rec-\xff.wav".to_vec()));
        if std::fs::write(&non_utf8_wav, b"RIFF0000WAVE").is_ok() {
            for (json_mode, mcp) in [(false, false), (true, false), (true, true)] {
                let (res, _) = run_preview(&media_dir, json_mode, mcp);
                let error = res.expect_err("non-UTF-8 media path must return invalid_input");
                assert_eq!(
                    error.code(),
                    "invalid_input",
                    "json={json_mode} mcp={mcp}: {error}"
                );
            }
        }
    }
}
