//! Command implementations.
//!
//! `--spec-stdin` inputs that only replace argv values (`import`, `export`,
//! `setup`, `setup voice`, `people lookup --query-stdin`) are read here, so
//! a command implementation sees one set of values whichever transport
//! carried them, and refuses the same combinations.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use broscribe_core::config::Config;
use broscribe_core::{Error, Library, MeetingId, Result, SpeakerId};
use broscribe_pipeline::retention::{RecordingOutcome, RetentionOptions};
use broscribe_pipeline::vectors;

use crate::Ctx;
use crate::cli::{
    AgentsCmd, AppCmd, AudioCmd, CleanupCmd, Command, EnrichCmd, ExportSpec, IdentityCmd,
    IdentitySpec, ImportArgs, ImportSpec, IndexCmd, LibraryCmd, LookupSpec, McpCmd, MeExpectedArgs,
    MeetingCmd, PeopleCmd, ProvidersCmd, QueueCmd, RetentionCmd, SetupCmd, SetupSpec,
    TranscriptCmd,
};

pub(crate) mod actions;
mod activity;
mod agents;
mod app;
mod audio;
mod audio_check;
pub(crate) mod bench;
mod calendar;
mod cleanup;
pub(crate) mod daemon;
mod detect;
pub(crate) mod diagnostics;
mod dictate;
mod doctor;
mod enrich;
mod export;
mod follow_up;
pub(crate) mod identity_checks;
pub(crate) mod identity_review;
mod import;
pub(crate) mod integrations;
pub(crate) mod lifecycle;
pub(crate) mod maintenance;
mod meeting_edits;
mod models;
mod providers;
mod queue;
pub(crate) mod read;
pub(crate) mod readers;
pub(crate) mod record;
mod reprocess;
pub(crate) mod retention;
mod settings;
mod setup;
pub(crate) mod templates;
mod timeline;
mod translate;
mod uninstall;
pub(crate) mod update;
mod visual;
mod voice;
mod write;

impl Ctx<'_> {
    fn cli_hint(&self, config: Option<&broscribe_core::config::Config>) -> String {
        let loaded;
        let config = match config {
            Some(config) => config,
            None => {
                loaded = self.config().unwrap_or_default();
                &loaded
            }
        };
        let (path, source) = self.resolved_library_path(config);
        format_cli_hint(&path, source, cfg!(windows))
    }
}

fn format_cli_hint(path: &Path, source: crate::LibrarySource, powershell: bool) -> String {
    if source == crate::LibrarySource::Default {
        return "broscribe".into();
    }
    format!(
        "broscribe --library {}",
        agents::cli_arg_quote(&path.to_string_lossy(), powershell)
    )
}

/// Short canonical-path fingerprint binding a printed command to one library.
pub(crate) use broscribe_platform::library_fingerprint;

/// Refuses a bound command when the opened library differs from `expected`.
/// Call under the same lock as the change before touching a request or file.
pub(crate) fn check_expected_library(root: &Path, expected: Option<&str>) -> Result<()> {
    if let Some(expected) = expected
        && library_fingerprint(root) != expected
    {
        return Err(Error::InvalidInput(
            "This command is for a different library. Nothing was changed. Run the command from the library you meant to change.".into(),
        ));
    }
    Ok(())
}

/// Formats a printed removal confirmation, cancellation or retry command bound
/// to the opened library.
pub(super) fn format_bound_removal_command(cli: &str, library_fp: &str, args: &[&str]) -> String {
    let mut cmd = format!("{cli} {}", args.join(" "));
    if !args.contains(&"--expected-recording") {
        cmd.push_str(" --expect-library ");
        cmd.push_str(library_fp);
    }
    cmd
}
pub(crate) use write::review_listing;
pub(crate) use write::undo_recording_name;

fn maintenance_config_base() -> Option<PathBuf> {
    std::env::var_os(broscribe_platform::paths::ENV_MAINTENANCE_CONFIG_BASE)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn require_working_directory_outside_installation(
    root: &Path,
    retry_guidance: impl FnOnce() -> String,
) -> Result<()> {
    let cwd = std::env::current_dir()
        .map_err(|error| Error::io("resolving the working directory", error))?;
    if broscribe_platform::uninstall::path_within(&cwd, root, true) {
        return Err(Error::Service {
            code: "installation_working_directory",
            message: format!(
                "Your terminal's current folder is inside the BroScribe installation ({}).{}",
                broscribe_platform::plain_verbatim(root).display(),
                retry_guidance(),
            ),
        });
    }
    Ok(())
}

pub(crate) use write::forget_preview;
pub(crate) use write::replacement_preview;

pub(crate) fn dispatch(ctx: &mut Ctx<'_>, command: Command) -> Result<()> {
    match command {
        Command::Maintenance { action } => maintenance::run(ctx, action),
        Command::Version => {
            let version = env!("CARGO_PKG_VERSION");
            ctx.emit(serde_json::json!({ "version": version }), |out| {
                writeln!(out, "broscribe {version}")
            })
        }
        Command::Diagnostics => diagnostics::run(ctx),
        Command::Uninstall(args) => uninstall::run(ctx, args),
        Command::Import(mut a) => {
            if a.spec_stdin {
                import_spec(&mut a, ctx.input_json("import")?)?;
            }
            import::import(ctx, a)
        }
        Command::Search(a) => read::search(ctx, a),
        Command::Visual { action } => visual::run(ctx, action),
        Command::Meetings(a) => read::meetings(ctx, a),
        Command::Meeting { action } => match action {
            MeetingCmd::Notes {
                meeting,
                stdin,
                clear,
                expect,
            } => meeting_edits::notes(ctx, &meeting, stdin && !clear, expect.as_deref()),
            MeetingCmd::ReviewNotes {
                meeting,
                dismiss,
                expect,
            } => meeting_edits::review_notes(ctx, &meeting, dismiss, expect.as_deref()),
            MeetingCmd::CheckRecording { meeting } => timeline::check_recording(ctx, &meeting),
            MeetingCmd::PrepareAudio { meeting } => timeline::prepare_audio(ctx, &meeting),
            MeetingCmd::Clip {
                meeting,
                from,
                to,
                out,
                spec_stdin,
            } => timeline::meeting_clip(ctx, &meeting, &from, &to, out.as_deref(), spec_stdin),
            MeetingCmd::Timeline { meeting } => timeline::timeline(ctx, &meeting),
            MeetingCmd::Ask { meeting, from, to } => read::ask(ctx, &meeting, &from, &to),
            MeetingCmd::ReviewPassages {
                meeting,
                check_audio,
                expect,
            } => timeline::review_passages(ctx, &meeting, check_audio, expect.as_deref()),
            MeetingCmd::RereadPassage(args) => timeline::reread_passage(ctx, args),
            MeetingCmd::Bookmark {
                meeting,
                at,
                label,
                remove,
            } => timeline::bookmark(ctx, &meeting, &at, label.as_deref(), remove),
        },
        Command::Show { meeting } => read::show(ctx, &meeting),
        Command::Transcript { action, args } => match action {
            None => read::transcript(ctx, args),
            Some(TranscriptCmd::Attribute {
                meeting,
                segments,
                fingerprints_stdin,
                person,
                clear,
            }) => write::attribute(ctx, &meeting, &segments, fingerprints_stdin, person, clear),
            Some(TranscriptCmd::Edit {
                meeting,
                segment,
                text_stdin,
                restore,
                spec_stdin,
            }) => write::edit_transcript(ctx, &meeting, segment, text_stdin, restore, spec_stdin),
            Some(TranscriptCmd::Replace {
                meeting,
                spec_stdin: _,
                dry_run,
                expect,
            }) => write::replace_transcript(ctx, &meeting, dry_run, expect.as_deref()),
            Some(TranscriptCmd::Translate {
                meeting,
                to,
                provider,
                expect_providers,
                queue,
            }) => translate::run(
                ctx,
                &meeting,
                &to,
                provider.as_deref(),
                expect_providers.as_deref(),
                queue,
            ),
            Some(TranscriptCmd::Split {
                meeting,
                segment,
                at_word,
                at_seconds,
                trailing,
                speaker,
                spec_stdin,
            }) => write::split_transcript(
                ctx,
                &meeting,
                segment,
                at_word,
                at_seconds,
                &trailing,
                speaker.as_deref(),
                spec_stdin,
            ),
            Some(TranscriptCmd::Merge {
                meeting,
                segment,
                keep,
                spec_stdin,
            }) => write::merge_transcript(ctx, &meeting, segment, keep, spec_stdin),
        },
        Command::People { action } => match action {
            None => read::people(ctx, None),
            Some(PeopleCmd::List { query }) => read::people(ctx, query.as_deref()),
            Some(PeopleCmd::Samples { person }) => timeline::samples(ctx, &person),
            Some(PeopleCmd::Clip {
                person,
                sample,
                out,
            }) => timeline::person_clip(ctx, &person, &sample, &out),
            Some(PeopleCmd::Recheck { person }) => identity_checks::recheck(ctx, person.as_deref()),
            Some(PeopleCmd::KeepIdentification { .. }) => {
                let spec = ctx.input_json("people keep-identification")?;
                identity_checks::keep(ctx, spec)
            }
            Some(PeopleCmd::KeepSample { .. }) => {
                let spec = ctx.input_json("people keep-sample")?;
                identity_checks::keep_sample(ctx, spec)
            }
            Some(PeopleCmd::ReopenIdentification {
                person,
                meeting,
                speaker,
                sample,
                all,
                spec_stdin,
            }) => identity_checks::reopen(
                ctx,
                person.as_deref(),
                meeting.as_deref(),
                speaker.as_deref(),
                sample.as_deref(),
                all,
                spec_stdin,
            ),
            Some(PeopleCmd::RemoveSample {
                person,
                sample,
                dry_run,
                yes,
            }) => identity_checks::remove_sample(ctx, &person, &sample, dry_run || !yes),
            Some(PeopleCmd::Review) => identity_review::review(ctx),
            Some(PeopleCmd::Identify { .. }) => {
                let spec = ctx.input_json("people identify")?;
                identity_review::identify(ctx, spec)
            }
            Some(PeopleCmd::MergePreview { a, b }) => identity_review::merge_preview(ctx, &a, &b),
            Some(PeopleCmd::Merge { resume, .. }) => identity_review::merge(ctx, resume),
            Some(PeopleCmd::NotSame { a, b }) => identity_review::not_same(ctx, &a, &b),
            Some(PeopleCmd::Add(a)) => {
                let spec = if a.spec_stdin {
                    ctx.input_json("people add")?
                } else {
                    let notes = a
                        .notes_file
                        .as_deref()
                        .map(|p| std::fs::read_to_string(p).map_err(|e| Error::io_at(p, e)))
                        .transpose()?
                        .unwrap_or_default();
                    broscribe_core::ops::NewPersonSpec {
                        name: a.name.unwrap_or_default(),
                        aliases: a.aliases,
                        emails: a.emails,
                        company: a.company,
                        role: a.role,
                        notes,
                    }
                };
                meeting_edits::add_person(ctx, spec)
            }
            Some(PeopleCmd::Show { person }) => read::person(ctx, &person),
            Some(PeopleCmd::Lookup {
                query,
                query_stdin: _,
                integration,
                account,
            }) => {
                // clap gives exactly one of the argument and `--query-stdin`.
                let query = match query {
                    Some(query) => query,
                    None => ctx.input_json::<LookupSpec>("people lookup")?.query,
                };
                read::lookup_people(ctx, &query, integration, account.as_deref())
            }
            Some(PeopleCmd::Photo { person, account }) => {
                read::person_photo(ctx, &person, account.as_deref())
            }
            Some(PeopleCmd::Forget(args)) => write::forget(ctx, args, false),
            Some(PeopleCmd::ForgetVoice(args)) => write::forget(ctx, args, true),
            Some(PeopleCmd::Edit(a)) => write::edit_person(ctx, a),
            Some(PeopleCmd::UndoEdit { person, undo_id }) => {
                write::undo_edit(ctx, &person, &undo_id)
            }
        },
        Command::Speakers { action } => write::speakers(ctx, action),
        Command::Tag { meeting, changes } => write::tag(ctx, &meeting, &changes),
        Command::Title {
            meeting,
            title,
            stdin,
            history,
        } => lifecycle::title(ctx, &meeting, title, stdin, history),
        Command::Date { meeting, date } => lifecycle::date(ctx, &meeting, &date),
        Command::Delete {
            meeting,
            dry_run,
            record_refusal,
            manual_actions,
            expect_preview,
            expect_library,
            ..
        } => lifecycle::delete(
            ctx,
            &meeting,
            dry_run,
            record_refusal,
            manual_actions,
            expect_preview.as_deref(),
            expect_library.as_deref(),
        ),
        Command::Identity { action } => match action {
            IdentityCmd::EditSession => identity_review::edit_session(ctx),
            IdentityCmd::Calibrate { manifest } => import::calibrate_cmd(ctx, &manifest),
            IdentityCmd::ReResolve {
                dry_run,
                expect_search,
                expect_preview,
            } => write::re_resolve(
                ctx,
                dry_run,
                expect_search.as_deref(),
                expect_preview.as_deref(),
            ),
            IdentityCmd::Status => queue::identity_status(ctx),
        },
        Command::Models { action } => models::models(ctx, action),
        Command::Index {
            action:
                IndexCmd::Rebuild {
                    dry_run,
                    expect_search,
                },
        } => write::rebuild(ctx, dry_run, expect_search.as_deref()),
        Command::Setup { action, args } => match action.map(|action| *action) {
            None => {
                let mut args = args;
                if args.spec_stdin {
                    let spec: SetupSpec = ctx.input_json("setup")?;
                    args.name = spec.name;
                    args.emails = spec.emails;
                    args.expected = MeExpectedArgs::from_spec(
                        spec.expected_self_id,
                        spec.expected_absent,
                        spec.expected_name,
                        spec.expected_emails,
                    );
                    args.people_file = spec.people_file;
                }
                setup::setup(ctx, args)
            }
            Some(SetupCmd::RecordingAccess { request }) => setup::recording_access(ctx, request),
            Some(SetupCmd::AudioCheck { echo_handling }) => {
                audio_check::run(ctx, true, echo_handling)
            }
            Some(SetupCmd::Summaries) => setup::complete_step(ctx, "summaries"),
            Some(SetupCmd::MeetingApps { app, policy }) => {
                if let Some((app, policy)) = app.zip(policy) {
                    detect::set_policy(ctx, app, policy)?;
                }
                setup::complete_step(ctx, "meeting_apps")
            }
            Some(SetupCmd::Finish) => setup::complete_step(ctx, "assistant"),
            Some(SetupCmd::Languages) => setup::complete_step(ctx, "languages"),
            Some(SetupCmd::Voice(mut a)) => {
                if a.spec_stdin {
                    let spec: IdentitySpec = ctx.input_json("setup voice")?;
                    a.name = spec.name;
                    a.emails = spec.emails;
                    a.expected = MeExpectedArgs::from_spec(
                        spec.expected_self_id,
                        spec.expected_absent,
                        spec.expected_name,
                        spec.expected_emails,
                    );
                }
                voice::setup_voice(ctx, a)
            }
            Some(SetupCmd::Try(a)) => voice::setup_try(ctx, a),
            Some(SetupCmd::MicTest) => voice::mic_test(ctx),
            Some(SetupCmd::VoiceStatus) => voice::voice_status(ctx),
            Some(SetupCmd::ModelCheck) => setup::model_check(ctx),
            Some(SetupCmd::Defer) => setup::set_deferred(ctx, true),
            Some(SetupCmd::Resume) => setup::set_deferred(ctx, false),
        },
        Command::Doctor => doctor::doctor(ctx),
        Command::Dictate { action } => dictate::run(ctx, action),
        Command::Settings { action } => settings::run(ctx, action),
        Command::Library { action } => match action {
            LibraryCmd::Switch { path, timeout } => settings::switch_library(ctx, &path, timeout),
            LibraryCmd::Filters => read::filters(ctx),
            LibraryCmd::DiskUsage { meetings } => settings::disk_usage(ctx, meetings),
            LibraryCmd::Check => doctor::library_check(ctx),
            LibraryCmd::Repair {
                only,
                dry_run,
                expect_search,
                expect_preview,
                ..
            } => doctor::library_repair(
                ctx,
                &only,
                dry_run,
                expect_search.as_deref(),
                expect_preview.as_deref(),
            ),
        },
        Command::Daemon { action } => daemon::run(ctx, action),
        Command::Record { action } => record::run(ctx, action),
        Command::Detect { action } => detect::run(ctx, action),
        Command::Calendar { action } => calendar::run(ctx, action),
        Command::Readers { action } => readers::run(ctx, action),
        Command::Integrations { action } => integrations::run(ctx, action),
        Command::AudioCheck {
            save,
            echo_handling,
        } => audio_check::run(ctx, save, echo_handling),
        Command::Mcp { action } => match action {
            None => {
                let config = ctx.config()?;
                let (library, _) = ctx.library_path(&config);
                let admission = ctx.admission.ok_or_else(|| {
                    Error::Internal("MCP invocation has no mode admission".into())
                })?;
                crate::mcp::serve_admitted(ctx.deps, library, admission, ctx.env_selectors)
            }
            Some(McpCmd::Enable) => agents::mcp_switch(ctx, true),
            Some(McpCmd::Disable) => agents::mcp_switch(ctx, false),
            Some(McpCmd::Status) => agents::mcp_status(ctx),
            Some(McpCmd::Tools { action }) => agents::mcp_tools(ctx, action),
            Some(McpCmd::Register { agent }) => agents::mcp_register(ctx, &agent, true),
            Some(McpCmd::Unregister { agent }) => agents::mcp_register(ctx, &agent, false),
        },
        Command::Agents { action } => match action {
            AgentsCmd::Status => agents::status(ctx),
            AgentsCmd::Install => agents::install(ctx, agents::Change::Install),
            AgentsCmd::Uninstall => agents::install(ctx, agents::Change::Uninstall),
            AgentsCmd::Refresh => agents::install(ctx, agents::Change::Refresh),
        },
        Command::App { action } => match action {
            AppCmd::Show => {
                let value = daemon::required_call(ctx, broscribe_ipc::Call::AppShow)?;
                daemon::emit(ctx, value)
            }
            AppCmd::OpenAtLogin { state } => app::open_at_login(ctx, state),
            AppCmd::StatusItem { state } => app::status_item(ctx, state),
            AppCmd::HideControlsFromScreenSharing { state } => {
                app::hide_controls_from_screen_sharing(ctx, state)
            }
            AppCmd::About => app::about(ctx),
            AppCmd::Permissions { request } => app::permissions(ctx, request),
            AppCmd::ReadingSize { size } => app::reading_size(ctx, size),
            AppCmd::LiveIdentity { state } => app::live_identity(ctx, state),
            AppCmd::UncalibratedMeSuggestions { state } => {
                app::uncalibrated_me_suggestions(ctx, state)
            }
        },
        Command::Update { action } => update::run(ctx, action),
        Command::Activity { watch } => activity::run(ctx, watch),
        Command::Queue { action } => match action {
            QueueCmd::Work {
                json_progress,
                once,
            } => queue::work(ctx, json_progress, once),
            QueueCmd::Status => queue::status(ctx),
            QueueCmd::RetryPlayback { job } => queue::retry_playback(ctx, &job),
            QueueCmd::RepairTranslation { job, run } => queue::repair_translation(ctx, &job, &run),
            QueueCmd::Cancel { job, run } => meeting_edits::cancel_generation(ctx, &job, run),
            QueueCmd::Dismiss { job, attempt } => queue::dismiss(ctx, &job, attempt.as_deref()),
            QueueCmd::DiscardSetup { session } => queue::discard_setup(ctx, session.as_deref()),
            QueueCmd::Prune(args) => queue::prune(ctx, &args),
        },
        Command::Audio { action } => match action {
            AudioCmd::PinStatus => audio::pin_status(ctx),
            AudioCmd::CheckStatus => audio::check_status(ctx),
            AudioCmd::Devices => voice::audio_devices(ctx),
            AudioCmd::Channel {
                device,
                channel,
                average,
            } => audio::channel(ctx, &device, channel, average),
            AudioCmd::Pin { device, clear } => audio::pin(ctx, device.filter(|_| !clear)),
        },
        Command::Cleanup { action } => match action {
            CleanupCmd::List => cleanup::list(ctx),
            CleanupCmd::Retry {
                target,
                expect_entry,
                expect_library,
                confirm_discard,
            } => cleanup::retry(
                ctx,
                &target,
                expect_entry.as_deref(),
                expect_library.as_deref(),
                confirm_discard.as_deref(),
            ),
            CleanupCmd::Dismiss {
                target,
                from_other_profile,
                expect_entry,
                expect_library,
            } => cleanup::dismiss(
                ctx,
                &target,
                expect_entry.as_deref(),
                expect_library.as_deref(),
                from_other_profile,
            ),
        },
        Command::Retention { action } => match action {
            RetentionCmd::ApplyPublications => retention::apply_publications(ctx),
            RetentionCmd::Apply {
                meetings,
                dry_run,
                policy,
                expect_policy,
                expect_preview,
            } => retention::apply(
                ctx,
                &meetings,
                dry_run,
                policy,
                expect_policy,
                expect_preview.as_deref(),
            ),
            RetentionCmd::Policy {
                policy,
                dry_run,
                yes,
            } => retention::policy(ctx, policy, dry_run, yes),
            RetentionCmd::Keep { meeting } => retention::set_keep(ctx, &meeting, true),
            RetentionCmd::StopKeeping { meeting } => retention::set_keep(ctx, &meeting, false),
            RetentionCmd::DeleteNow {
                meeting,
                dry_run,
                record_refusal,
                expected_recording,
                ..
            } => retention::delete_now(
                ctx,
                &meeting,
                dry_run,
                record_refusal,
                expected_recording.as_deref(),
            ),
            RetentionCmd::Explain { meetings } => retention::explain(ctx, &meetings),
        },
        Command::Enrich { action, args } => match action {
            None => enrich::run(ctx, args),
            Some(EnrichCmd::Instructions { action }) => enrich::instructions(ctx, action),
            Some(EnrichCmd::Template { action }) => enrich::default_template(ctx, action),
            Some(EnrichCmd::Restore { meeting, expect }) => {
                meeting_edits::restore(ctx, &meeting, None, expect)
            }
        },
        Command::Templates { action } => templates::run(ctx, action),
        Command::FollowUp {
            meeting,
            action,
            to_participants,
        } => follow_up::run(ctx, &meeting, action, to_participants),
        Command::Export(mut a) => {
            if a.spec_stdin {
                let spec = ctx.input_json::<ExportSpec>("export")?;
                a.out = Some(spec.out);
                a.include_saved_notes = spec.include_saved_notes.unwrap_or(a.include_saved_notes);
                a.include_timed_notes = spec.include_timed_notes;
                a.saved_notes_revision = spec.saved_notes_revision;
            }
            export::run(ctx, a)
        }
        Command::Actions { action, args } => match action {
            None => actions::list(ctx, args),
            Some(action) => actions::change(ctx, action),
        },
        Command::Decisions(a) => actions::decisions(ctx, a),
        Command::Providers { action } => match action {
            ProvidersCmd::List => providers::list(ctx),
            ProvidersCmd::Add {
                name,
                base_url,
                model,
            } => providers::add(ctx, name.as_deref(), &base_url, &model),
            ProvidersCmd::Remove { id } => providers::remove(ctx, &id),
            ProvidersCmd::Configure {
                id,
                base_url,
                model,
            } => providers::configure(ctx, &id, &base_url, &model),
            ProvidersCmd::SetModel { id, model, default } => {
                providers::set_model(ctx, &id, if default { None } else { model.as_deref() })
            }
            ProvidersCmd::Prefer { id } => providers::prefer(ctx, &id),
            ProvidersCmd::Enable {
                id,
                accept,
                expect_origin,
                expect_consent,
            } => {
                let (origin, consent) = (expect_origin.as_deref(), expect_consent.as_deref());
                providers::enable(ctx, &id, accept, origin, consent)
            }
            ProvidersCmd::Disable { id } => providers::disable(ctx, &id),
            ProvidersCmd::Test { id } => providers::test(ctx, &id),
            ProvidersCmd::SetKey { id, expect_origin } => {
                providers::set_key(ctx, &id, expect_origin.as_deref())
            }
            ProvidersCmd::DeleteKey { id } => providers::delete_key(ctx, &id),
            ProvidersCmd::Models { id } => providers::models(ctx, &id),
        },
        Command::Reprocess(a) => reprocess::run(ctx, a),
        Command::Bench { action } => bench::dispatch(ctx, action),
    }
}

pub(crate) fn meeting_id(s: &str) -> Result<MeetingId> {
    MeetingId::parse(s.trim())
        .map_err(|_| Error::InvalidInput(format!("not a meeting ID (expected m-…): {s:?}")))
}

/// Puts an `import --spec-stdin` input in the argv fields it replaces,
/// refusing what clap refuses beside `--manifest`.
fn import_spec(a: &mut ImportArgs, spec: ImportSpec) -> Result<()> {
    match spec {
        ImportSpec::Recording {
            path,
            title,
            participants,
            out,
        } => (a.path, a.title, a.participants, a.out) = (Some(path), title, participants, out),
        ImportSpec::Manifest(_) if a.lang.is_some() || a.auto_language || a.date.is_some() => {
            return Err(Error::InvalidInput(
                "--lang, --auto-language and --date do not apply to a manifest: each meeting carries its own".into(),
            ));
        }
        ImportSpec::Manifest(manifest) => a.manifest = Some(manifest),
    }
    Ok(())
}

pub(crate) fn speaker_id(s: &str) -> Result<SpeakerId> {
    SpeakerId::parse(s.trim().to_ascii_uppercase().as_str())
}

/// Asks `question` on the terminal (stderr) and reads one answer line from
/// stdin: `true` only for an explicit `y` or `yes`. Callers ask only on an
/// interactive terminal without `--json`; otherwise they require `--yes`.
pub(crate) fn confirm_on_terminal(ctx: &mut Ctx<'_>, question: &str) -> Result<bool> {
    ctx.note(question);
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| Error::io("reading the answer", e))?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// Updates Search for the revisions the write published, then applies retention.
pub(crate) fn after_identity(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    publications: &[vectors::SearchPublication],
) -> bool {
    let refresh = refresh_vectors(ctx, lib, config, publications);
    if let Err(e) = &refresh {
        ctx.note(format!("note: search vectors not updated: {e}"));
    }
    retain_publications(ctx, lib, publications);
    refresh.is_ok()
}

/// No credentials, model loads, index writes or network calls.
fn search_preview(ctx: &Ctx<'_>, config: &Config) -> Result<serde_json::Value> {
    let preview = vectors::search_preview(config, ctx.data_dir())?;
    Ok(serde_json::json!({
        "remote_search_provider": preview.label,
        "search_confirmation": preview.token,
    }))
}

fn after_identity_preview(
    ctx: &Ctx<'_>,
    lib: &Library,
    config: &Config,
    meetings: &[MeetingId],
) -> Result<serde_json::Value> {
    let report = broscribe_pipeline::retention::confirmation(
        lib,
        config,
        ctx.deps.process.as_ref(),
        &RetentionOptions {
            dry_run: true,
            meetings: Some(meetings.to_vec()),
            cache_dir: Some(ctx.paths.cache_dir.clone()),
            ..RetentionOptions::default()
        },
    )?;
    let mut preview = search_preview(ctx, config)?;
    preview["retention"] = retention::preview_value(&report.label, config.retention);
    preview["retention"]["preview_confirmation"] = report.token.into();
    Ok(preview)
}

fn maintenance_preview(
    lib: &Library,
    operation: &str,
    report: serde_json::Value,
    scope: &impl serde::Serialize,
) -> Result<broscribe_core::confirmation::Preview<serde_json::Value>> {
    use broscribe_core::confirmation::{Preview, digest};
    Preview::from_resolved(&report, Clone::clone, |report| {
        digest(&(lib.root(), operation, scope, report))
    })
}

fn preview_value(
    mut preview: broscribe_core::confirmation::Preview<serde_json::Value>,
) -> serde_json::Value {
    preview.label["preview_confirmation"] = preview.token.into();
    preview.label
}

/// Refreshes the exact Search revisions captured by a committed write.
pub(crate) fn refresh_vectors(
    ctx: &Ctx<'_>,
    lib: &Library,
    config: &Config,
    publications: &[vectors::SearchPublication],
) -> Result<()> {
    vectors::refresh_publications_with(lib, publications, config, ctx.data_dir(), || {
        ctx.text_model(config)
    })
}

/// Apply retention to the precise transcripts completed by this operation.
pub(crate) fn retain_publications(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    revisions: &[broscribe_core::publication::TranscriptRevision],
) {
    let report = broscribe_pipeline::retention::apply_publications(
        lib,
        ctx.data_dir(),
        ctx.deps.process.as_ref(),
        revisions,
        &ctx.paths.cache_dir,
    );
    report_retention(ctx, report.as_ref());
}

fn retain_confirmed_publications(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    revisions: &[broscribe_core::publication::TranscriptRevision],
    approval: Option<&broscribe_pipeline::retention::PublicationConfirmation>,
) -> Option<serde_json::Value> {
    let Some(approval) = approval else {
        retain_publications(ctx, lib, revisions);
        return None;
    };
    let report = broscribe_pipeline::retention::apply_confirmed_publications(
        lib,
        ctx.data_dir(),
        ctx.deps.process.as_ref(),
        revisions,
        &ctx.paths.cache_dir,
        approval,
    );
    report_retention(ctx, report.as_ref());
    let report = report.ok()?;
    if let Some(stop) = &report.interruption {
        ctx.note(stop.reason.message(
            stop.changed_target.as_deref(),
            stop.untouched_targets.iter().map(String::as_str),
        ));
    } else if !report.has_deletions() {
        return None;
    }
    let mut value = serde_json::to_value(&report).ok()?;
    value["recordings"] = report.recording_count(RecordingOutcome::Removed).into();
    value["recordings_left_in_place"] =
        report.recording_count(RecordingOutcome::LeftInPlace).into();
    Some(value)
}

fn report_retention(
    ctx: &mut Ctx<'_>,
    report: std::result::Result<&broscribe_pipeline::retention::RetentionReport, &Error>,
) {
    match report {
        Ok(report) => {
            let deleted = report.recording_count(RecordingOutcome::Removed);
            if deleted > 0 {
                ctx.note(format!(
                    "retention: deleted {deleted} recording(s) as configured"
                ));
            }
        }
        Err(e) => ctx.note(format!("note: retention not applied: {e} ({})", e.code())),
    }
}

/// Asks the running agent to re-scan its queue now: `Ok(false)` when no
/// agent is running.
pub(crate) fn kick_agent(ctx: &Ctx<'_>) -> Result<bool> {
    if let Some(library) = &ctx.request_library {
        return crate::mcp::kick_library_agent(ctx.data_dir(), library);
    }
    Ok(daemon::optional_call(ctx.data_dir(), broscribe_ipc::Call::KickQueue)?.is_some())
}

/// Asks the running agent to run the speaker recheck core requested with a
/// naming, correction or forget (`learning` in its outcome): the command
/// itself never waits for it. Without an agent the request stays queued and
/// the next `broscribe queue work` (or the app's worker) runs it; a note
/// says so. Returns whether an agent took the kick.
pub(crate) fn kick_recheck(ctx: &mut Ctx<'_>) -> bool {
    match kick_agent(ctx) {
        Ok(true) => true,
        Ok(false) => {
            ctx.note(format!(
                "note: other speakers are rechecked in the background; no agent is running, \
                 so run `{} queue work` (or open the app) to do it now",
                ctx.cli_hint(None)
            ));
            false
        }
        Err(e) => {
            ctx.note(format!(
                "note: the speaker recheck is queued but the agent could not be notified: {e}"
            ));
            false
        }
    }
}

/// Writes `label: value` lines for every field of a JSON object, nesting
/// objects and arrays with indentation (human output of pipeline reports).
pub(crate) fn write_value(
    out: &mut dyn Write,
    value: &serde_json::Value,
    indent: usize,
) -> std::io::Result<()> {
    use serde_json::Value;
    let pad = "  ".repeat(indent);
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let label = k.replace('_', " ");
                match v {
                    Value::Null => {}
                    Value::Array(a) if a.is_empty() => writeln!(out, "{pad}{label}: none")?,
                    Value::Object(_) | Value::Array(_) => {
                        writeln!(out, "{pad}{label}:")?;
                        write_value(out, v, indent + 1)?;
                    }
                    _ => writeln!(out, "{pad}{label}: {}", scalar(v))?,
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(_) => {
                        writeln!(out, "{pad}-")?;
                        write_value(out, item, indent + 1)?;
                    }
                    _ => writeln!(out, "{pad}- {}", scalar(item))?,
                }
            }
        }
        _ => writeln!(out, "{pad}{}", scalar(value))?,
    }
    Ok(())
}

fn scalar(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => match n.as_f64() {
            Some(f) if n.is_f64() => format!("{f:.3}"),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

/// Updates `config.toml` under its lock when `apply` is `Some` (checking
/// request cancellation first), or reads the current config when `None`.
/// Returns the resulting config and whether this command changed it.
pub(super) fn update_config(
    ctx: &Ctx<'_>,
    apply: Option<impl FnOnce(&mut Config) -> Result<()>>,
) -> Result<(Config, bool)> {
    match apply {
        None => Ok((ctx.config()?, false)),
        Some(apply) => {
            let (saved, before_rev) = Config::update(ctx.data_dir(), |config| {
                ctx.check_request_cancelled()?;
                let before_rev = config.revision();
                apply(config)?;
                Ok(before_rev)
            })?;
            let changed = saved.revision() != before_rev;
            Ok((saved, changed))
        }
    }
}

/// Resolves `reference` to one person profile, or returns `not_found`.
pub(crate) fn require_person(
    lib: &Library,
    reference: &str,
) -> Result<broscribe_core::schema::Person> {
    broscribe_core::ops::find_person(lib, reference)?
        .ok_or_else(|| Error::NotFound(format!("person {}", reference.trim())))
}

/// Resolves `reference` to one person ID, or returns `not_found`.
pub(crate) fn require_person_id(
    lib: &Library,
    reference: &str,
) -> Result<broscribe_core::PersonId> {
    require_person(lib, reference).map(|person| person.id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    fn import_args(args: &[&str]) -> ImportArgs {
        let argv = ["broscribe", "import", "--spec-stdin"].iter().chain(args);
        match crate::cli::Cli::try_parse_from(argv).unwrap().command {
            Command::Import(a) => a,
            other => panic!("{other:?}"),
        }
    }

    /// A spec fills exactly the argv fields of the form it replaces, so the
    /// import sees one request whichever transport carried it.
    #[test]
    fn an_import_spec_fills_exactly_the_fields_it_replaces() {
        let mut a = import_args(&["--handling", "reference", "--enrich"]);
        import_spec(&mut a, ImportSpec::Manifest("relative/batch.json".into())).unwrap();
        assert_eq!(a.manifest.as_deref(), Some("relative/batch.json".as_ref()));
        assert!(a.path.is_none() && a.title.is_none() && a.participants.is_empty());
        assert!(a.enrich && a.handling.is_some());

        let mut a = import_args(&["--lang", "pt-BR", "--date", "2026-11-10"]);
        import_spec(
            &mut a,
            ImportSpec::Recording {
                path: "/synthetic/a.m4a".into(),
                title: Some("Synthetic".into()),
                participants: vec!["Ana <ana@example.invalid>".into()],
                out: None,
            },
        )
        .unwrap();
        assert_eq!(a.path.as_deref(), Some("/synthetic/a.m4a".as_ref()));
        assert_eq!(a.title.as_deref(), Some("Synthetic"));
        assert_eq!(a.participants, ["Ana <ana@example.invalid>"]);
        assert!(a.manifest.is_none());
        assert_eq!(a.lang.as_deref(), Some("pt-BR"));

        // As `--manifest` with `--lang` or `--date` in argv.
        for extra in [["--lang", "en"], ["--date", "2026-11-10"]] {
            let mut a = import_args(&extra);
            let e = import_spec(&mut a, ImportSpec::Manifest("batch.json".into())).unwrap_err();
            assert_eq!(e.code(), "invalid_input");
            assert!(a.manifest.is_none());
        }
    }

    #[test]
    fn r89_windows_powershell_library_quoting_doubles_apostrophes() {
        assert_eq!(
            format_cli_hint(
                Path::new(r"C:\Users\O’Brien Archive\lib"),
                crate::LibrarySource::Flag,
                true,
            ),
            r"broscribe --library 'C:\Users\O’’Brien Archive\lib'"
        );
        assert_eq!(agents::cli_arg_quote("‘’‚‛", true), "'‘‘’’‚‚‛‛'");
        assert_eq!(
            format_cli_hint(
                Path::new(r"C:\Users\O'Brien\backup's library"),
                crate::LibrarySource::Flag,
                true,
            ),
            r"broscribe --library 'C:\Users\O''Brien\backup''s library'"
        );
        assert_eq!(
            format_cli_hint(
                Path::new(r"C:\Users\O'Brien\lib"),
                crate::LibrarySource::Flag,
                true,
            ),
            r"broscribe --library 'C:\Users\O''Brien\lib'"
        );
        assert_eq!(
            format_cli_hint(
                Path::new(r"C:\Users\Alex\BroScribe"),
                crate::LibrarySource::Flag,
                true,
            ),
            r"broscribe --library C:\Users\Alex\BroScribe"
        );
        assert_eq!(
            format_cli_hint(
                Path::new(r"C:\Users\Alex\a,b"),
                crate::LibrarySource::Flag,
                true,
            ),
            r"broscribe --library 'C:\Users\Alex\a,b'"
        );
        assert_eq!(
            format_cli_hint(
                Path::new(r"C:\Users\O'Brien\BroScribe"),
                crate::LibrarySource::Default,
                true,
            ),
            "broscribe"
        );
        assert_eq!(agents::cli_arg_quote("", true), "''");
        assert_eq!(
            agents::cli_arg_quote("/tmp/backup's library", false),
            r"'/tmp/backup'\''s library'"
        );
    }
}
