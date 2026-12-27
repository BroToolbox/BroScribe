//! `models list | pull | use | remove | doctor` (design §8.3).

use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_core::config::{Config, Profile, ProviderConfig};
use broscribe_core::{Error, Library, Result};
use broscribe_models::llm::{ProviderPurpose, ProviderRegistry};
use broscribe_models::preflight::synthetic_fixture;
use broscribe_models::text_embedding::RTEN_RUNTIME;
use broscribe_models::{
    Health, ModelEntry, ModelMigration, ModelStore, PullOptions, PullOutcome, Registry, Role,
    SherpaProvider, SpeakerEmbedder, pull,
};
use broscribe_pipeline::reprocess::SpeechProfile;
use serde_json::{Value, json};

use crate::cli::ModelsCmd;
use crate::{Ctx, to_value};

/// What the first Ctrl-C does to `models pull`.
pub(super) const PULL_STOP_NOTICE: &str = "Stopping the download before its next read: what it staged is \
     removed and an earlier install is kept; press Ctrl-C again to quit now.";

/// The public EOF switch ignores input. On the desktop control pipe only
/// an explicit byte cancels; losing the parent preserves resumable sources.
pub(super) fn watch_pull_stdin(cancel: Arc<AtomicBool>, pause: Option<Arc<AtomicBool>>) {
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin().lock();
        let mut buf = [0u8; 256];
        let signal = loop {
            match stdin.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) | Err(_) => break pause.unwrap_or(cancel),
                Ok(_) if pause.is_some() => break cancel,
                Ok(_) => {}
            }
        };
        signal.store(true, Ordering::SeqCst);
    });
}

/// Whether `entry` lists this operating system (no list: any).
fn supports_this_platform(entry: &ModelEntry) -> bool {
    entry.platforms.is_empty() || entry.platforms.iter().any(|p| p == std::env::consts::OS)
}

fn error_value(e: &Error) -> Value {
    json!({ "code": e.code(), "message": e.to_string() })
}

/// `models doctor --live`: validates `profile`'s models (the registry's
/// declared dependencies, live model included), checks each runs on this
/// platform and is installed, then loads its VAD and live model and runs
/// them over the synthetic fixture ([`SherpaProvider::live_check`]).
/// Nothing is downloaded and no microphone or recording is used; a model
/// that is missing, unsupported or fails to load or run makes `ok` false
/// with the reason, never a pass.
fn live_doctor(
    ctx: &mut Ctx<'_>,
    registry: &Registry,
    store: &ModelStore,
    data_dir: &Path,
    name: &str,
    profile: &Profile,
) -> Result<Value> {
    let needed = match profile_models(registry, profile) {
        Ok(needed) => needed,
        Err(e) => {
            return Ok(json!({
                "profile": name,
                "ok": false,
                "stage": "profile",
                "error": error_value(&e),
            }));
        }
    };
    let mut preflight = Vec::with_capacity(needed.len());
    let mut ready = true;
    let mut live_ready = true;
    for (entry, roles) in &needed {
        let supported = supports_this_platform(entry);
        let health = store.doctor(entry, false)?;
        let usable = supported && health == Health::Installed;
        ready &= usable;
        if roles.iter().any(|r| matches!(r, Role::Vad | Role::Live)) {
            live_ready &= usable;
        }
        preflight.push(json!({
            "id": entry.id,
            "roles": roles.iter().map(|r| role_name(*r)).collect::<Vec<_>>(),
            "platform_supported": supported,
            "state": health_str(&health),
        }));
    }
    let mut value = json!({ "profile": name, "preflight": preflight });
    if !live_ready {
        value["ok"] = json!(false);
        value["stage"] = json!("preflight");
        value["error"] = error_value(&Error::ModelMissing(
            "the VAD or live model is not installed for this platform; run `broscribe models pull <id>`".into(),
        ));
        return Ok(value);
    }
    ctx.note("Running the live models over the synthetic fixture…");
    let provider = SherpaProvider::new(registry.clone(), data_dir);
    match provider.live_check(profile, &synthetic_fixture()) {
        Ok(check) => {
            value["ok"] = json!(ready);
            value["check"] = to_value(&check)?;
            if !ready {
                value["stage"] = json!("preflight");
                value["error"] = error_value(&Error::ModelMissing(
                    "another model of the profile is not installed for this platform".into(),
                ));
            }
        }
        Err(e) => {
            value["ok"] = json!(false);
            value["stage"] = json!("live_check");
            value["error"] = error_value(&e);
        }
    }
    Ok(value)
}

/// Roles a profile assigns, with the active model ID (the settings `models
/// use` changes).
fn profile_roles(config: &Config) -> [(Role, &str); 4] {
    let p = &config.profile;
    [
        (Role::Vad, p.vad.as_str()),
        (Role::Asr, p.asr.as_str()),
        (Role::Diarization, p.diarization.as_str()),
        (Role::SpeakerEmbedding, p.speaker_embedding.as_str()),
    ]
}

/// Every model `profile` needs ([`Registry::profile_models`]: VAD, ASR, the
/// live-preview model, diarization and speaker embedding, validated for
/// their roles, each once), with the roles it fills there. The live model
/// is the ASR model or the one it declares; an invalid profile is an error,
/// never replaced by another or an installed model.
pub(crate) fn profile_models<'r>(
    registry: &'r Registry,
    profile: &Profile,
) -> Result<Vec<(&'r ModelEntry, Vec<Role>)>> {
    let live = registry.live_model(profile)?.id.as_str();
    let slots = [
        (Role::Vad, profile.vad.as_str()),
        (Role::Asr, profile.asr.as_str()),
        (Role::Live, live),
        (Role::Diarization, profile.diarization.as_str()),
        (Role::SpeakerEmbedding, profile.speaker_embedding.as_str()),
    ];
    Ok(registry
        .profile_models(profile)?
        .into_iter()
        .map(|entry| {
            let roles = slots
                .iter()
                .filter(|(_, id)| *id == entry.id)
                .map(|(role, _)| *role)
                .collect();
            (entry, roles)
        })
        .collect())
}

/// `roles` as their names joined with `/` (`asr/live`).
pub(crate) fn role_names(roles: &[Role]) -> String {
    roles
        .iter()
        .map(|r| role_name(*r))
        .collect::<Vec<_>>()
        .join("/")
}

pub(crate) fn role_name(role: Role) -> String {
    match to_value(&role) {
        Ok(Value::String(s)) => s,
        _ => format!("{role:?}"),
    }
}

fn parse_role(s: &str) -> Result<Role> {
    serde_json::from_value(json!(s.trim().replace('-', "_"))).map_err(|_| {
        Error::InvalidInput(format!(
            "unknown role {s:?} (expected vad, asr, diarization, speaker_embedding or text_embedding)"
        ))
    })
}

pub(crate) fn health_str(h: &Health) -> String {
    match h {
        Health::Installed => "installed".into(),
        Health::Missing => "missing".into(),
        Health::Corrupt { reason } => format!("corrupt: {reason}"),
    }
}

fn mib(bytes: u64) -> String {
    format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
}

/// The roles `entry` fills for `config`: its settings, plus `live` when it
/// is the profile's live-preview model (`live`: the valid one, if any).
fn active_roles(config: &Config, live: Option<&str>, entry: &ModelEntry) -> Vec<String> {
    let mut roles: Vec<String> = profile_roles(config)
        .iter()
        .filter(|(_, id)| *id == entry.id)
        .map(|(r, _)| role_name(*r))
        .collect();
    if entry.id == config.profile.text_embedding && entry.has_role(Role::TextEmbedding) {
        roles.push(role_name(Role::TextEmbedding));
    }
    if live == Some(entry.id.as_str()) {
        roles.push(role_name(Role::Live));
    }
    roles
}

fn write_migration_notes(
    out: &mut dyn std::io::Write,
    registry: &Registry,
    store: &ModelStore,
    migrations: &[ModelMigration],
) -> std::io::Result<()> {
    for m in migrations {
        let role = m.role.as_str();
        let mut actions = Vec::new();
        let installed = registry.get(&m.to).map_or_else(
            || store.is_installed(&m.to),
            |e| store.is_entry_installed(e),
        );
        if !installed {
            actions.push(format!("run `broscribe models pull {}`", m.to));
        }
        let save_hint = if role == "speaker_embedding" {
            format!(
                "run `broscribe models use {role} {}` to save and re-embed saved voices",
                m.to
            )
        } else {
            format!("run `broscribe models use {role} {}` to save", m.to)
        };
        actions.push(save_hint);
        writeln!(
            out,
            "migrated {role}: {} -> {} ({})",
            m.from,
            m.to,
            actions.join("; ")
        )?;
    }
    Ok(())
}

fn check_model_removable(config: &Config, registry: &Registry, id: &str) -> Result<()> {
    let mut effective = config.profile.clone();
    registry.migrate_profile(&mut effective);
    // Keep protecting a configured dependency even if a user registry edit
    // made the live profile invalid. Win32 also aliases trailing periods.
    let live = registry
        .get(&effective.asr)
        .filter(|asr| !asr.has_role(Role::Live))
        .and_then(|asr| asr.live_model.as_deref());
    let matches = |active: &str| {
        active == id || (std::env::consts::OS == "windows" && active.trim_end_matches('.') == id)
    };
    if [
        effective.vad.as_str(),
        effective.asr.as_str(),
        effective.diarization.as_str(),
        effective.speaker_embedding.as_str(),
        effective.text_embedding.as_str(),
    ]
    .into_iter()
    .any(matches)
        || live.is_some_and(matches)
        || config.dictation.asr_model.as_deref().is_some_and(matches)
    {
        return Err(Error::Service {
            code: "model_in_use",
            message: format!("Model {id} is in use. Switch to another model before deleting it."),
        });
    }
    Ok(())
}

/// Whether any speaker centroid or person voiceprint of the library was
/// computed with a model other than `model`. A file that cannot be read may
/// hold one: the pass runs and reports it.
fn has_other_embeddings(lib: &Library, model: &str) -> Result<bool> {
    // The meetings a re-embedding covers.
    let Ok(homes) = lib.meeting_homes(Library::load_meeting_without_segments_at) else {
        return Ok(true);
    };
    for home in homes {
        let Ok((_, m)) = home else {
            return Ok(true);
        };
        if m.speakers
            .iter()
            .filter_map(|s| s.centroid.as_ref())
            .any(|c| c.model != model)
        {
            return Ok(true);
        }
    }
    let (people, skipped) = lib.list_people_with_skipped()?;
    if !skipped.is_empty() {
        return Ok(true);
    }
    for p in people {
        let Ok(prints) = lib.load_voiceprints(&p.id) else {
            return Ok(true);
        };
        if prints.embeddings.iter().any(|v| v.model != model) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The embedder to re-embed the library with after `profile.speaker_embedding`
/// was set (in `config`, not saved yet) from `previous`: when the setting
/// changes, or any centroid or voiceprint is of another model (an interrupted
/// switch, or files written by an older config). Loaded before anything is
/// saved, so a missing model leaves the config untouched. `None`: nothing to do.
pub(super) fn speaker_switch_embedder(
    ctx: &Ctx<'_>,
    config: &Config,
    previous: &str,
) -> Result<Option<Box<dyn SpeakerEmbedder + Send>>> {
    let id = config.profile.speaker_embedding.as_str();
    let stale = previous != id
        || match Library::open_existing(ctx.library_path(config).0) {
            Ok(lib) => has_other_embeddings(&lib, id)?,
            Err(Error::NotFound(_)) => false,
            Err(e) => return Err(e),
        };
    if !stale {
        return Ok(None);
    }
    ctx.deps.models.load_embedder(id).map(Some)
}

/// Re-embeds every centroid and voiceprint of the library with `embedder`
/// (the model `config` now names). Idempotent.
pub(super) fn reembed_library(
    ctx: &mut Ctx<'_>,
    config: &Config,
    embedder: &dyn SpeakerEmbedder,
) -> Result<broscribe_pipeline::ReembedReport> {
    let lib = ctx.create_library(config)?;
    reembed_in(ctx, &lib, config, embedder)
}

/// [`reembed_library`] on an opened library.
fn reembed_in(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    embedder: &dyn SpeakerEmbedder,
) -> Result<broscribe_pipeline::ReembedReport> {
    ctx.note(format!(
        "Re-embedding the library with {}…",
        config.profile.speaker_embedding
    ));
    broscribe_pipeline::reembed(lib, &ctx.deps.decoder, embedder)
}

#[derive(Clone, Copy)]
struct UseOptions<'a> {
    allow_unverified_license: bool,
    require_installed: bool,
    expect_search: Option<&'a str>,
}

impl UseOptions<'_> {
    fn check_install(self, store: &ModelStore, entry: &ModelEntry) -> Result<()> {
        if self.require_installed && store.doctor(entry, false)? != Health::Installed {
            return Err(Error::Service {
                code: "model_missing",
                message: format!("Download {} before switching to it.", entry.id),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local! {
    static AFTER_SEARCH_SELECTION_SAVE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::Cell::new(None) };
}

/// `models use text_embedding <id>`: `off`, a registry text-embedding model of
/// the `rten` runtime, or a text-embedding provider, checked as
/// `broscribe_pipeline::vectors::text_model` checks them. Nothing is loaded
/// or sent; a provider is used only once enabled with consent.
fn use_text_embedding(
    ctx: &mut Ctx<'_>,
    config: &Config,
    registry: &Registry,
    store: &ModelStore,
    data_dir: &Path,
    id: &str,
    options: UseOptions<'_>,
) -> Result<()> {
    use broscribe_pipeline::vectors::{
        TEXT_EMBEDDING_OFF, admit_search, is_text_embedding_off, search_confirmation,
    };

    if id.trim().eq_ignore_ascii_case(TEXT_EMBEDDING_OFF) {
        let mut selected = config.clone();
        selected.profile.text_embedding.clear();
        let direct = search_confirmation(&selected, data_dir)?;
        let expected = options.expect_search.unwrap_or(&direct);
        let (_, previous) = Config::update(data_dir, |c| {
            ctx.check_request_cancelled()?;
            let previous = std::mem::take(&mut c.profile.text_embedding);
            admit_search(c, data_dir, Some(expected))?;
            Ok(previous)
        })?;
        let was_off = is_text_embedding_off(&previous);
        let changed = !was_off;
        let previous_label = if was_off {
            TEXT_EMBEDDING_OFF
        } else {
            previous.as_str()
        };
        let value = json!({
            "role": role_name(Role::TextEmbedding),
            "id": TEXT_EMBEDDING_OFF,
            "previous": previous_label,
            "changed": changed,
            "kind": "off",
            "refresh_queued": 0,
        });
        return ctx.emit(value, |out| {
            if changed {
                writeln!(out, "text_embedding is now off (was {previous_label}).")
            } else {
                writeln!(out, "text_embedding is already off.")
            }
        });
    }
    let local = registry.get(id);
    let installed = if let Some(entry) = local {
        if !entry.has_role(Role::TextEmbedding) {
            return Err(Error::InvalidInput(format!(
                "model {id} is not a text-embedding model"
            )));
        }
        if entry.runtime != RTEN_RUNTIME {
            return Err(Error::Unsupported(format!(
                "text-embedding runtime {} (model {id})",
                entry.runtime
            )));
        }
        entry.check_license(options.allow_unverified_license)?;
        Some(options.require_installed || store.doctor(entry, false)? == Health::Installed)
    } else {
        let providers = ProviderRegistry::load(data_dir)?;
        let Some(entry) = providers.get(id) else {
            return Err(Error::InvalidInput(format!(
                "text_embedding {id} is neither a registry model nor a provider"
            )));
        };
        if broscribe_core::config::is_retired_model("text_embedding", id) {
            return Err(Error::InvalidInput(format!(
                "provider {id} conflicts with a retired built-in text_embedding model ID; rename the provider in models.toml"
            )));
        }
        if entry.purpose != ProviderPurpose::TextEmbedding {
            return Err(Error::InvalidInput(format!(
                "provider {id} is not a text-embedding provider"
            )));
        }
        None
    };

    // A caller that displayed a choice supplies the grant it showed. A
    // direct CLI selection pins the grant from this command's initial read.
    let mut selected = config.clone();
    selected.profile.text_embedding = id.to_owned();
    let direct = search_confirmation(&selected, data_dir)?;
    let expected = options.expect_search.unwrap_or(&direct);
    let (selected, previous) = Config::update(data_dir, |c| {
        ctx.check_request_cancelled()?;
        if let Some(entry) = local {
            options.check_install(store, entry)?;
        }
        let previous = std::mem::replace(&mut c.profile.text_embedding, id.to_owned());
        admit_search(c, data_dir, Some(expected))?;
        Ok(previous)
    })?;
    #[cfg(test)]
    if let Some(after_save) = AFTER_SEARCH_SELECTION_SAVE.take() {
        after_save();
    }
    let changed = previous != id;
    let previous_label = if is_text_embedding_off(&previous) {
        TEXT_EMBEDDING_OFF
    } else {
        previous.as_str()
    };
    let enabled = installed.is_none().then(|| {
        selected
            .provider(id)
            .is_some_and(ProviderConfig::is_consented)
    });
    // Refresh each meeting off the CLI/UI thread. A missing local model is
    // also selectable through the CLI, so it can be downloaded first later.
    let refresh_queued = match (installed, enabled) {
        (Some(true), _) | (_, Some(true)) => match ctx.library_existing(config) {
            Ok(library) => library.write_admitted(
                || {
                    // A new choice is saved: a cancelled request still queues
                    // the refresh Search needs. The same one saved nothing.
                    if !changed {
                        ctx.check_request_cancelled()?;
                    }
                    let current = ctx.config()?;
                    if current.profile.text_embedding != id {
                        return Err(broscribe_core::confirmation::changed());
                    }
                    admit_search(&current, data_dir, Some(expected))
                },
                |tx, confirmed| {
                    let meetings = library.list_meeting_ids()?;
                    for meeting in &meetings {
                        broscribe_core::queue::request_role_vectors(tx, meeting, &confirmed, id)?;
                    }
                    Ok(meetings.len())
                },
            )?,
            Err(Error::NotFound(_)) => 0,
            Err(error) => return Err(error),
        },
        _ => 0,
    };
    let mut value = json!({
        "role": role_name(Role::TextEmbedding),
        "id": id,
        "previous": previous_label,
        "changed": changed,
        "kind": if installed.is_some() { "model" } else { "provider" },
        "refresh_queued": refresh_queued,
    });
    if let Some(installed) = installed {
        value["installed"] = json!(installed);
    }
    if let Some(enabled) = enabled {
        value["enabled"] = json!(enabled);
    }
    ctx.emit(value, |out| {
        if changed {
            writeln!(out, "text_embedding is now {id} (was {previous_label}).")?;
        } else {
            writeln!(out, "text_embedding is already {id}.")?;
        }
        if installed == Some(false) {
            writeln!(out, "Not installed yet: run `broscribe models pull {id}`.")?;
        }
        if enabled == Some(false) {
            writeln!(
                out,
                "Semantic search uses it only after `broscribe providers enable {id}`."
            )?;
        }
        Ok(())
    })
}

/// The profile setting of `role`, for the roles `models use` sets there.
fn role_slot(config: &mut Config, role: Role) -> Result<&mut String> {
    let p = &mut config.profile;
    match role {
        Role::Vad => Ok(&mut p.vad),
        Role::Asr => Ok(&mut p.asr),
        Role::Diarization => Ok(&mut p.diarization),
        Role::SpeakerEmbedding => Ok(&mut p.speaker_embedding),
        other => Err(Error::Unsupported(format!(
            "the {} role is not used in this version",
            role_name(other)
        ))),
    }
}

pub(super) fn models(ctx: &mut Ctx<'_>, action: ModelsCmd) -> Result<()> {
    let data_dir = ctx.data_dir().to_path_buf();
    let mut config = ctx.raw_config()?;
    let registry = Registry::load(&data_dir)?;
    let store = ModelStore::new(&data_dir);
    match action {
        ModelsCmd::List => {
            let migrations = registry.migrate_profile(&mut config.profile);
            // The models the active profile needs, live preview included
            // (what setup installs); an invalid profile is reported, never
            // replaced by a guessed list.
            let needed = profile_models(&registry, &config.profile);
            let live = registry
                .live_model(&config.profile)
                .ok()
                .map(|e| e.id.as_str());
            let mut rows = Vec::new();
            for e in &registry.models {
                let health = store.doctor(e, false)?;
                let (resume_bytes, partial_bytes) = store.resume_bytes(e);
                rows.push(json!({
                    "id": e.id,
                    "display_name": e.display_name,
                    "roles": e.roles,
                    "runtime": e.runtime,
                    "runtime_label": e.runtime_label,
                    "accuracy": e.accuracy,
                    "speed": e.speed,
                    "language_scores": e.language_scores,
                    "score_proxy_note": e.score_proxy_note,
                    "is_built_in": e.is_built_in(),
                    "live_model": e.live_model,
                    "license": e.license,
                    "license_verified": e.license_verified,
                    "bytes": e.total_bytes(),
                    "resume_bytes": resume_bytes,
                    "partial_bytes": partial_bytes,
                    "disk_bytes": store.disk_bytes(e).ok(),
                    "download_hosts": e.files.iter().filter_map(|file| {
                        let (_, rest) = file.url.split_once("://")?;
                        let host = rest.split(['/', '?', '#']).next()?;
                        (!host.is_empty() && !host.contains('@')).then_some(host)
                    }).collect::<std::collections::BTreeSet<_>>(),
                    "platforms": e.platforms,
                    "platform_supported": supports_this_platform(e),
                    "languages": e.languages,
                    "language_choices": e.takes_language().then(|| e.recognised_languages()),
                    "state": health_str(&health),
                    "has_model_files": store.has_model_files(e),
                    "active_for": active_roles(&config, live, e),
                    "accepts_hotwords": e.accepts_hotwords,
                }));
            }
            let (orphaned_models, orphaned_error) = match store.orphaned_models(&registry) {
                Ok(orphans) => (orphans, None),
                Err(e) => (Vec::new(), Some(e.to_string())),
            };
            // Profiles: the speech-model choices of setup step 3; `languages`
            // are the ASR model's registry languages (`*`: any).
            let profiles: Vec<Value> = registry
                .profiles
                .iter()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "description": p.description,
                        "asr": p.asr,
                        "languages": registry.get(&p.asr).map(|m| m.languages.clone()).unwrap_or_default(),
                        "active": p.is_active(&config.profile),
                        "speech_profile_fingerprint": SpeechProfile::from(&p.apply(&config.profile)).fingerprint(),
                    })
                })
                .collect();
            let active = SpeechProfile::from(&config.profile);
            let mut value = json!({
                "models": rows,
                "models_dir": store.root().display().to_string(),
                "orphaned_models": orphaned_models,
                "migrations": migrations,
                "profiles": profiles,
                "search": super::search_preview(ctx, &config).ok(),
                "active_speech_profile": {
                    "asr": active.asr,
                    "speech_profile_fingerprint": active.fingerprint(),
                },
            });
            if let Some(e) = &orphaned_error {
                value["orphaned_models_error"] = json!(e);
            }
            let needed = match needed {
                Ok(needed) => {
                    let ids: Vec<&str> = needed.iter().map(|(e, _)| e.id.as_str()).collect();
                    value["profile_models"] = json!(ids);
                    Ok(ids.join(", "))
                }
                Err(e) => {
                    value["profile_models_error"] = json!(e.to_string());
                    Err(e.to_string())
                }
            };
            ctx.emit(value, |out| {
                for (e, row) in registry.models.iter().zip(&rows) {
                    let roles: Vec<String> = e.roles.iter().map(|r| role_name(*r)).collect();
                    let active = active_roles(&config, live, e);
                    let active = if active.is_empty() {
                        String::new()
                    } else {
                        format!("  active: {}", active.join(", "))
                    };
                    let verify = if e.license_verified { "" } else { " (verify)" };
                    writeln!(
                        out,
                        "{}  [{}]  {}{verify}  {}  {}{active}",
                        e.id,
                        roles.join(", "),
                        e.license,
                        mib(e.total_bytes()),
                        row["state"].as_str().unwrap_or("")
                    )?;
                }
                for orphan in &orphaned_models {
                    let size = orphan
                        .disk_bytes
                        .map(mib)
                        .unwrap_or_else(|| "unknown size".into());
                    writeln!(
                        out,
                        "orphaned {}  {size}  (no longer in registry; remove with `broscribe models remove {} --yes`)",
                        orphan.id, orphan.id
                    )?;
                }
                if let Some(e) = &orphaned_error {
                    writeln!(out, "orphaned models: {e}")?;
                }
                write_migration_notes(out, &registry, &store, &migrations)?;
                for p in &registry.profiles {
                    let active = if p.is_active(&config.profile) {
                        "  active"
                    } else {
                        ""
                    };
                    writeln!(out, "profile {}  {}{active}", p.id, p.description)?;
                }
                match &needed {
                    Ok(ids) => writeln!(out, "active profile needs: {ids}")?,
                    Err(e) => writeln!(out, "active profile: {e}")?,
                }
                Ok(())
            })
        }
        ModelsCmd::Pull {
            id,
            allow_unverified_license,
            expect_license,
            force,
            cancel_on_stdin_eof,
            pause_on_stdin_eof,
        } => {
            let entry = registry.require(&id)?;
            if !supports_this_platform(entry) {
                return Err(Error::Unsupported(format!(
                    "{id} does not run on this system"
                )));
            }
            entry.check_license(allow_unverified_license)?;
            if expect_license.is_some_and(|accepted| accepted != entry.license) {
                return Err(Error::Service {
                    code: "models_changed",
                    message: format!("the licence of {id} is another one now; review it first"),
                });
            }
            super::setup::model_space(&data_dir, [entry], force)?.require_disk()?;
            let mut opts = PullOptions::from_env(allow_unverified_license);
            opts.force = force;
            // `from_env` carries the pull's finite default deadline. The
            // cancel flag is checked while waiting for the model's lock,
            // before every read and before the install; a read already
            // blocked ends at the deadline or the per-read timeout. Explicit
            // cancellation drops checkpoints and keeps the earlier install.
            let cancel = match &ctx.request_cancel {
                Some(cancel) => Arc::clone(cancel),
                None => {
                    let cancel = Arc::new(AtomicBool::new(false));
                    if cancel_on_stdin_eof || pause_on_stdin_eof {
                        opts.pause = pause_on_stdin_eof.then(|| Arc::new(AtomicBool::new(false)));
                        watch_pull_stdin(Arc::clone(&cancel), opts.pause.clone());
                    }
                    // A desktop child can receive the OS session-end signal
                    // before its parent closes the pipe. Only the byte cancels.
                    let (signal, notice) = match &opts.pause {
                        Some(pause) => (pause, "Pausing the download at the next read."),
                        None => (&cancel, PULL_STOP_NOTICE),
                    };
                    super::enrich::watch_interrupts(
                        Arc::clone(signal),
                        notice,
                        ctx.background_notes(),
                    );
                    cancel
                }
            };
            let stopped = ctx.stop_check(&cancel);
            opts.cancel = Some(Arc::clone(&stopped));
            let progress_updates = ctx.request_progress.clone();
            let err = &mut *ctx.err;
            let mut last_pct = u64::MAX;
            let mut progress = |done: u64, total: u64| {
                let pct = (done * 100).checked_div(total).unwrap_or(100);
                if pct / 5 != last_pct / 5 || last_pct == u64::MAX {
                    last_pct = pct;
                    if let Some(updates) = &progress_updates {
                        updates.send_replace(Some((pct as f64 / 100.0, 1.0)));
                    }
                    let _ = writeln!(err, "{id}: {pct}% of {}", mib(total));
                }
            };
            let outcome = match pull(entry, &data_dir, &opts, &mut progress, &ctx.deps.execution) {
                Ok(outcome) => outcome,
                Err(_) if stopped() => {
                    let kept = if store.is_entry_installed(entry) {
                        "; the earlier install is kept"
                    } else {
                        ""
                    };
                    return Err(Error::Service {
                        code: "cancelled",
                        message: format!(
                            "the download of {id} was cancelled: nothing new was installed{kept}"
                        ),
                    });
                }
                Err(e) => return Err(e),
            };
            let state = match outcome {
                PullOutcome::AlreadyInstalled => "already_installed",
                PullOutcome::Installed => "installed",
            };
            ctx.emit(json!({ "id": id, "outcome": state }), |out| match outcome {
                PullOutcome::AlreadyInstalled => writeln!(out, "{id} is already installed."),
                PullOutcome::Installed => writeln!(out, "Installed {id}."),
            })
        }
        ModelsCmd::Use {
            role,
            id,
            allow_unverified_license,
            require_installed,
            expect_search,
            preselect_asr_from,
            preselect_languages,
        } => {
            let options = UseOptions {
                allow_unverified_license,
                require_installed,
                expect_search: expect_search.as_deref(),
            };
            let role = parse_role(&role)?;
            if preselect_asr_from.is_some() && role != Role::Asr {
                return Err(Error::InvalidInput(
                    "--preselect-asr-from requires asr".into(),
                ));
            }
            if role == Role::TextEmbedding {
                return use_text_embedding(
                    ctx, &config, &registry, &store, &data_dir, &id, options,
                );
            }
            if expect_search.is_some() {
                return Err(Error::InvalidInput(
                    "--expect-search requires text_embedding".into(),
                ));
            }
            let entry = registry.require_as(&id, role)?;
            entry.check_license(allow_unverified_license && preselect_asr_from.is_none())?;
            let mut next = config.clone();
            let slot = role_slot(&mut next, role)?;
            let mut previous = std::mem::replace(slot, id.clone());
            // The new embedder loads, and the install state is read, before
            // anything is saved: once the role is saved the command reports
            // it.
            let embedder = if role == Role::SpeakerEmbedding {
                speaker_switch_embedder(ctx, &next, &previous)?
            } else {
                None
            };
            let installed = require_installed || store.doctor(entry, false)? == Health::Installed;
            // The live preview runs the profile's declared live model, the
            // ASR model itself or the one it names: resolved before anything
            // is saved (a profile without a valid one is refused, never
            // saved to restart a preview that cannot load) and reported with
            // its preflight state.
            let live = if role == Role::Asr {
                let live = registry.live_model(&next.profile)?;
                if preselect_asr_from.is_some() || ctx.request_library.is_some() {
                    live.check_license(false)?;
                }
                if preselect_asr_from.is_some()
                    && let Some(unsupported) = [entry, live]
                        .into_iter()
                        .find(|m| !supports_this_platform(m))
                {
                    return Err(Error::InvalidInput(format!(
                        "model {} is unavailable on this platform",
                        unsupported.id
                    )));
                }
                Some((
                    live.id.as_str(),
                    store.doctor(live, false)? == Health::Installed,
                    supports_this_platform(live),
                ))
            } else {
                None
            };
            // Only a library that exists is re-embedded; none is created.
            let library = if embedder.is_some() {
                match ctx.library_existing(&config) {
                    Ok(lib) => Some(lib),
                    Err(Error::NotFound(_)) => None,
                    Err(e) => return Err(e),
                }
            } else {
                None
            };
            let speech_role = matches!(
                role,
                Role::Vad | Role::Asr | Role::Diarization | Role::SpeakerEmbedding
            );
            let reconcile_models_step = speech_role
                && config
                    .setup
                    .completed_steps
                    .iter()
                    .any(|step| step == "models");
            if role == Role::Asr
                || previous != id
                || library.is_some()
                || require_installed
                || reconcile_models_step
            {
                // Only this role, under the data directory's config lock:
                // settings another process saved meanwhile survive. Config
                // only: re-embedding below takes the library's own locks.
                let (saved, applied) = Config::update(&data_dir, |c| {
                    ctx.check_request_cancelled()?;
                    if let Some(expected) = &preselect_asr_from {
                        if !c.setup.allows_asr_preselection()
                            || c.effective_profile(&data_dir).asr != *expected
                            || c.effective_preferred_languages() != preselect_languages
                            // An overlay can redefine a checked model without changing its ID.
                            || Registry::load(&data_dir)? != registry
                        {
                            return Ok(false);
                        }
                    } else if role == Role::Asr {
                        c.setup.asr_chosen = true;
                    }
                    options.check_install(&store, entry)?;
                    // Report what this write replaced, even if another writer
                    // changed the selection after preflight.
                    previous = std::mem::replace(role_slot(c, role)?, id.clone());
                    if speech_role && c.setup.completed_steps.iter().any(|step| step == "models") {
                        c.setup.completed_steps.retain(|step| step != "models");
                        let effective = c.effective_profile(&data_dir);
                        let all_installed =
                            profile_models(&registry, &effective).is_ok_and(|needed| {
                                needed.iter().all(|(model, _)| {
                                    matches!(store.doctor(model, false), Ok(Health::Installed))
                                })
                            });
                        if all_installed {
                            c.setup.completed_steps.push("models".into());
                        }
                    }
                    Ok(true)
                })?;
                config = saved.into_effective(&data_dir);
                if !applied {
                    // A successful no-op lets the app refresh the newer choice.
                    return ctx.emit(
                        json!({
                            "role": "asr", "id": config.profile.asr, "changed": false,
                            "skipped": "selection_changed",
                        }),
                        |out| writeln!(out, "Kept the current speech model."),
                    );
                }
            }
            let changed = previous != id;
            if changed && role == Role::Asr && config.dictation.asr_model.is_none() {
                super::dictate::unload_for_model_change(&data_dir).map_err(|e| Error::Service {
                    code: e.code(),
                    message: format!(
                        "asr is now {id}, but unloading the dictation worker failed ({e}). \
                         Run `broscribe dictate unload` to retry."
                    ),
                })?;
            }
            let reembed = embedder
                .zip(library)
                .map(|(e, lib)| reembed_in(ctx, &lib, &config, e.as_ref()))
                .transpose()
                .map_err(|e| Error::Service {
                    code: e.code(),
                    message: format!(
                        "{} is now {id}, but re-embedding the library failed ({e}); run \
                         `broscribe models use {} {id}` again to finish it",
                        role_name(role),
                        role_name(role)
                    ),
                })?;
            let thresholds = config
                .thresholds(&config.profile.speaker_embedding)
                .is_some_and(|t| t.auto_name.is_some() || t.suggest.is_some());
            let mut value = json!({
                "role": role_name(role),
                "id": id,
                "previous": previous,
                "changed": changed,
                "installed": installed,
            });
            if role == Role::SpeakerEmbedding {
                value["thresholds_calibrated"] = json!(thresholds);
            }
            if let Some(r) = &reembed {
                value["reembed"] = to_value(r)?;
            }
            if let Some((live_id, live_installed, supported)) = live {
                value["live_model"] = json!({
                    "id": live_id,
                    "installed": live_installed,
                    "platform_supported": supported,
                });
            }
            ctx.emit(value.clone(), |out| {
                if changed {
                    writeln!(out, "{} is now {id} (was {previous}).", role_name(role))?;
                } else {
                    writeln!(out, "{} is already {id}.", role_name(role))?;
                }
                if !installed {
                    writeln!(out, "Not installed yet: run `broscribe models pull {id}`.")?;
                }
                if let Some((live_id, live_installed, supported)) = live {
                    if !supported {
                        writeln!(
                            out,
                            "The live preview needs {live_id}, which does not run on this platform: it stays unavailable."
                        )?;
                    } else if !live_installed && live_id != id {
                        writeln!(
                            out,
                            "The live preview needs {live_id}, not installed yet: run `broscribe models pull {live_id}`."
                        )?;
                    }
                }
                if let Some(r) = value.get("reembed") {
                    writeln!(out, "Re-embedding:")?;
                    super::write_value(out, r, 1)?;
                }
                if role == Role::SpeakerEmbedding && !thresholds {
                    writeln!(
                        out,
                        "No naming thresholds for {id}: speakers are only suggested until you run `broscribe identity calibrate`."
                    )?;
                }
                Ok(())
            })
        }
        ModelsCmd::Remove { id, yes } => {
            if !yes {
                return Err(Error::InvalidInput(
                    "confirm model removal with --yes".into(),
                ));
            }
            if registry.get(&id).is_some_and(ModelEntry::is_built_in) {
                return Err(Error::InvalidInput(format!(
                    "Model {id} is built into BroScribe and cannot be removed."
                )));
            }
            let orphan = registry.get(&id).is_none();
            if orphan && !store.is_recognised_orphan(&registry, &id) {
                return Err(registry.require(&id).unwrap_err());
            }
            check_model_removable(&config, &registry, &id)?;
            let lock = store.lock_for_id_removal(&id)?;
            if lock.is_some()
                && (orphan || registry.get(&id).is_some_and(|e| e.has_role(Role::Asr)))
            {
                super::dictate::unload_before_model_removal(&data_dir)?;
            }
            let (_, removed) = Config::update(&data_dir, |current| {
                check_model_removable(current, &registry, &id)?;
                if orphan && lock.is_some() && !store.is_recognised_orphan(&registry, &id) {
                    return Err(registry.require(&id).unwrap_err());
                }
                match &lock {
                    Some(_) if orphan => store.remove_orphan_files(&id),
                    Some(_) => store.remove_id_files(&id),
                    None => Ok(false),
                }
            })?;
            let mut value = json!({ "id": id, "removed": removed });
            if orphan {
                value["orphan"] = json!(true);
            }
            ctx.emit(value, |out| {
                if removed {
                    if orphan {
                        writeln!(out, "Deleted the orphaned model files for {id}.")
                    } else {
                        writeln!(out, "Deleted the downloaded files for {id}.")
                    }
                } else {
                    writeln!(out, "{id} has no downloaded files.")
                }
            })
        }
        ModelsCmd::Doctor { live, profile } => {
            let migrations = registry.migrate_profile(&mut config.profile);
            // An invalid profile (no valid live model, a model of the wrong
            // role) is a failure of its own.
            let invalid = profile_models(&registry, &config.profile)
                .err()
                .map(|e| e.to_string());
            let live_id = registry
                .live_model(&config.profile)
                .ok()
                .map(|e| e.id.as_str());
            let mut rows = Vec::new();
            let mut ok = invalid.is_none();
            for e in &registry.models {
                let active = active_roles(&config, live_id, e);
                let installed = store.is_entry_installed(e);
                if active.is_empty() && !installed {
                    continue;
                }
                if installed && !e.is_built_in() {
                    ctx.note(format!("Verifying {}…", e.id));
                }
                let health = store.doctor(e, true)?;
                if !active.is_empty() && health != Health::Installed {
                    ok = false;
                }
                rows.push(json!({
                    "id": e.id,
                    "active_for": active,
                    "state": health_str(&health),
                    "license_verified": e.license_verified,
                }));
            }
            let live = if live {
                // `--profile`: a registry profile applied over the active
                // settings; an unknown one is an error, never replaced.
                let (name, target) = match profile.as_deref() {
                    Some(p) => (p.to_owned(), registry.profile(p)?.apply(&config.profile)),
                    None => ("active".to_owned(), config.profile.clone()),
                };
                Some(live_doctor(
                    ctx, &registry, &store, &data_dir, &name, &target,
                )?)
            } else {
                None
            };
            if let Some(l) = &live {
                ok &= l["ok"] == json!(true);
            }
            let mut value = json!({ "ok": ok, "models": rows, "migrations": migrations });
            if let Some(e) = &invalid {
                value["profile_models_error"] = json!(e);
            }
            if let Some(l) = &live {
                value["live"] = l.clone();
            }
            ctx.emit(value, |out| {
                if let Some(e) = &invalid {
                    writeln!(out, "active profile: {e}")?;
                }
                for r in &rows {
                    let active: Vec<&str> = r["active_for"]
                        .as_array()
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    let active = if active.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", active.join(", "))
                    };
                    writeln!(
                        out,
                        "{}{active}: {}",
                        r["id"].as_str().unwrap_or(""),
                        r["state"].as_str().unwrap_or("")
                    )?;
                }
                write_migration_notes(out, &registry, &store, &migrations)?;
                if let Some(l) = &live {
                    write_live(out, l)?;
                }
                if ok {
                    writeln!(out, "All active models are installed and verified.")
                } else {
                    writeln!(
                        out,
                        "Some active models are missing, corrupt or failed the live check."
                    )
                }
            })
        }
    }
}

/// Human lines of a [`live_doctor`] result.
fn write_live(out: &mut dyn std::io::Write, live: &Value) -> std::io::Result<()> {
    let text = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    writeln!(out, "Live check of profile {}:", text(&live["profile"]))?;
    for m in live["preflight"].as_array().into_iter().flatten() {
        let roles: Vec<&str> = m["roles"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let platform = if m["platform_supported"] == json!(true) {
            ""
        } else {
            ", not available on this platform"
        };
        writeln!(
            out,
            "  {} ({}): {}{platform}",
            text(&m["id"]),
            roles.join(", "),
            text(&m["state"])
        )?;
    }
    if let Some(check) = live.get("check") {
        writeln!(
            out,
            "  {} and {} ran over {:.1} s of synthetic audio: loaded in {} ms, ran in {} ms",
            text(&check["vad"]),
            text(&check["live_model"]),
            check["fixture_s"].as_f64().unwrap_or_default(),
            check["load_ms"],
            check["run_ms"]
        )?;
    }
    if let Some(e) = live.get("error") {
        writeln!(out, "  failed: {}", text(&e["message"]))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use broscribe_platform::fakes::{FakePaths, FakeProcessProbe};

    fn resolve_paths(
        paths: &dyn broscribe_platform::AppPaths,
    ) -> broscribe_core::Result<broscribe_platform::ResolvedPaths> {
        broscribe_platform::paths::resolve_paths_from(paths, |_| None)
    }

    use super::*;
    use crate::Deps;

    #[test]
    fn unknown_role_suggests_only_selectable_models_use_roles() {
        let error = parse_role("unknown").unwrap_err();
        assert_eq!(error.code(), "invalid_input");
        let message = error.to_string();
        assert!(message.contains("text_embedding"), "{message}");
        assert!(!message.contains("ocr"), "{message}");
    }

    fn deps(root: &Path) -> Deps {
        Deps {
            paths: Box::new(FakePaths::new(root.join("root"))),
            process: Box::new(FakeProcessProbe::new(1)),
            ..Deps::fake(root)
        }
    }

    fn live(root: &Path, registry: &Registry, profile: &Profile) -> Value {
        let deps = deps(root);
        let data = root.join("data");
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let paths = resolve_paths(deps.paths.as_ref()).unwrap();
        Ctx::scoped(&deps, true, None, paths, None, &mut out, &mut err, |ctx| {
            let store = ModelStore::new(&data);
            live_doctor(ctx, registry, &store, &data, "active", profile).unwrap()
        })
    }

    /// A file that cannot be read may hold voices of the previous model, so
    /// choosing the same model again runs the pass, which names the file.
    #[test]
    fn an_unreadable_file_keeps_the_voice_switch_due() {
        for file in [
            "people/p-00000a/person.md",
            "people/p-00000a/voiceprints.json",
            "2026/12/example-00000a/meeting.json",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let lib = Library::open(tmp.path()).unwrap();
            let id = broscribe_core::PersonId::parse("p-00000a").unwrap();
            let person = broscribe_core::schema::Person::new(id, "Ana Example");
            lib.write(|tx| tx.save_person(&person)).unwrap();
            assert!(!has_other_embeddings(&lib, "new").unwrap());
            let file = tmp.path().join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "---\nnot: [valid\n").unwrap();
            assert!(has_other_embeddings(&lib, "new").unwrap(), "{file:?}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let folder = file.parent().unwrap();
                let mode = |mode| {
                    let mode = std::fs::Permissions::from_mode(mode);
                    std::fs::set_permissions(folder, mode).unwrap();
                };
                mode(0o000);
                let due = has_other_embeddings(&lib, "new");
                mode(0o700);
                assert!(due.unwrap(), "{folder:?}");
            }
        }
    }

    #[test]
    fn live_doctor_without_installed_models_fails_in_preflight_and_downloads_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry::builtin().unwrap();
        let profile = Config::default().profile;
        let v = live(tmp.path(), &registry, &profile);
        assert_eq!(v["ok"], json!(false), "{v}");
        assert_eq!(v["stage"], json!("preflight"));
        assert_eq!(v["error"]["code"], json!("model_missing"));
        assert!(v.get("check").is_none());
        // Every model the profile needs is listed with its roles, from the
        // registry's own dependencies (the live model included).
        let ids: Vec<&str> = v["preflight"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_str().unwrap())
            .collect();
        let expected: Vec<&str> = registry
            .profile_models(&profile)
            .unwrap()
            .iter()
            .map(|e| e.id.as_str())
            .collect();
        assert_eq!(ids, expected);
        let live_id = registry.live_model(&profile).unwrap().id.clone();
        assert!(v["preflight"].as_array().unwrap().iter().any(|m| {
            m["id"] == json!(live_id)
                && m["roles"].as_array().unwrap().contains(&json!("live"))
                && m["state"] == json!("missing")
        }));
        assert!(!tmp.path().join("data/models").join(&live_id).exists());
    }

    #[test]
    fn live_doctor_reports_an_invalid_profile_without_loading() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry::builtin().unwrap();
        let profile = Profile {
            asr: "not-a-model".into(),
            ..Config::default().profile
        };
        let v = live(tmp.path(), &registry, &profile);
        assert_eq!(v["ok"], json!(false));
        assert_eq!(v["stage"], json!("profile"));
        assert!(v.get("preflight").is_none() && v.get("check").is_none());
    }

    /// `models use <role> <id>` as the CLI runs it, with `--library` on a
    /// path that does not exist; its JSON output.
    fn use_model(root: &Path, role: &str, id: &str) -> Value {
        select_model(root, role, id, None).unwrap()
    }

    fn select_model(root: &Path, role: &str, id: &str, from: Option<&str>) -> Result<Value> {
        let deps = deps(root);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let paths = resolve_paths(deps.paths.as_ref()).unwrap();
        Ctx::scoped(
            &deps,
            true,
            Some(root.join("typo")),
            paths,
            None,
            &mut out,
            &mut err,
            |ctx| {
                models(
                    ctx,
                    ModelsCmd::Use {
                        role: role.into(),
                        id: id.into(),
                        allow_unverified_license: true,
                        require_installed: false,
                        expect_search: None,
                        preselect_asr_from: from.map(str::to_owned),
                        preselect_languages: from.map(|_| vec!["en".into()]).unwrap_or_default(),
                    },
                )
            },
        )?;
        Ok(serde_json::from_slice(&out).unwrap())
    }

    #[test]
    fn search_selection_that_gets_the_library_second_cannot_replace_the_latest_jobs() {
        use broscribe_core::config::ProviderConfig;
        use broscribe_core::queue::{Queue, VECTORS_KIND};
        use broscribe_core::schema::{Meeting, Source, now};
        use broscribe_core::{Library, MeetingId};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let paths = resolve_paths(deps(root).paths.as_ref()).unwrap();
        let data = paths.data_dir;
        let library = Library::open(paths.default_library_dir).unwrap();
        let id = MeetingId::random();
        library
            .write(|tx| {
                let meeting = Meeting::new(id.clone(), Source::Import, now());
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let a = "openai-embeddings";
        let b = "other-embeddings";
        Config::update(&data, |config| {
            for id in [a, b] {
                config.providers.insert(
                    id.into(),
                    ProviderConfig {
                        enabled: true,
                        consented_at: Some(now()),
                        model: Some("synthetic".into()),
                        base_url: Some("https://search.example.test/v1".into()),
                        ..Default::default()
                    },
                );
            }
            Ok(())
        })
        .unwrap();
        std::fs::write(
            data.join("models.toml"),
            r#"
[[provider]]
id = "other-embeddings"
name = "Synthetic embeddings API"
vendor = "Synthetic"
runtime = "openai-compatible-http"
purpose = "text_embedding"
endpoint = "embeddings"
"#,
        )
        .unwrap();

        // A has saved config but has yet to ask for the library lock.
        // Let B run the full selection command and acquire the writer first.
        let nested_root = root.to_path_buf();
        AFTER_SEARCH_SELECTION_SAVE.set(Some(Box::new(move || {
            let chosen = select_search_model(&nested_root, b, Arc::default()).unwrap();
            assert_eq!(chosen["refresh_queued"], 1, "{chosen}");
        })));
        let refused = select_search_model(root, a, Arc::default()).unwrap_err();
        assert_eq!(refused.code(), "preview_changed");
        let selected = Config::load(&data).unwrap();
        assert_eq!(selected.profile.text_embedding, b);
        let jobs = Queue::open(library.root())
            .unwrap()
            .list(VECTORS_KIND)
            .unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].input["search_model"], b);
        assert_eq!(
            jobs[0].input["search_confirmation"],
            broscribe_pipeline::vectors::search_confirmation(&selected, &data).unwrap(),
        );

        // Cancelled before the save: nothing changes. After it: the saved
        // choice still gets its Search refresh, unless it was the same one.
        let cancel = Arc::new(AtomicBool::new(true));
        let refused = select_search_model(root, a, Arc::clone(&cancel)).unwrap_err();
        assert_eq!(refused.code(), "cancelled");
        assert_eq!(Config::load(&data).unwrap(), selected);
        let select_cancelled_late = || {
            cancel.store(false, Ordering::SeqCst);
            let late = Arc::clone(&cancel);
            AFTER_SEARCH_SELECTION_SAVE
                .set(Some(Box::new(move || late.store(true, Ordering::SeqCst))));
            select_search_model(root, a, Arc::clone(&cancel))
        };
        let chosen = select_cancelled_late().unwrap();
        assert_eq!(chosen["refresh_queued"], 1, "{chosen}");
        assert_eq!(select_cancelled_late().unwrap_err().code(), "cancelled");
    }

    fn select_search_model(root: &Path, id: &str, cancel: Arc<AtomicBool>) -> Result<Value> {
        let deps = deps(root);
        let paths = resolve_paths(deps.paths.as_ref()).unwrap();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        Ctx::scoped(&deps, true, None, paths, None, &mut out, &mut err, |ctx| {
            ctx.request_cancel = Some(cancel);
            let mut selected = ctx.config()?;
            selected.profile.text_embedding = id.to_owned();
            let shown = broscribe_pipeline::vectors::search_preview(&selected, ctx.data_dir())?;
            assert!(shown.label.is_some());
            models(
                ctx,
                ModelsCmd::Use {
                    role: "text_embedding".into(),
                    id: id.into(),
                    allow_unverified_license: false,
                    require_installed: true,
                    expect_search: Some(shown.token),
                    preselect_asr_from: None,
                    preselect_languages: Vec::new(),
                },
            )
        })?;
        Ok(serde_json::from_slice(&out).unwrap())
    }

    /// Choosing an ASR model that runs its live preview on another model
    /// reports that dependency and its install state, so an upgraded
    /// multilingual install learns what the preview still needs.
    #[test]
    fn models_use_asr_reports_its_uninstalled_live_dependency() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = Registry::builtin().unwrap();
        let asr = "whisper-large-v3-turbo";
        let next = Profile {
            asr: asr.into(),
            ..Config::default().profile
        };
        let live_id = registry.live_model(&next).unwrap().id.clone();
        assert_ne!(live_id, asr);
        let v = use_model(tmp.path(), "asr", asr);
        assert_eq!(v["changed"], json!(true), "{v}");
        assert_eq!(v["live_model"]["id"], json!(live_id), "{v}");
        assert_eq!(v["live_model"]["installed"], json!(false), "{v}");
        assert!(v["live_model"]["platform_supported"].is_boolean(), "{v}");
    }

    /// `models use` only edits the config: a wrong `--library` stays absent,
    /// for a config-only role and for a speaker-model switch alike.
    #[test]
    fn models_use_never_creates_a_library_on_a_wrong_path() {
        let tmp = tempfile::tempdir().unwrap();
        let v = use_model(tmp.path(), "asr", "whisper-large-v3-turbo");
        assert_eq!(v["changed"], json!(true), "{v}");
        let v = use_model(tmp.path(), "speaker_embedding", "wespeaker-resnet34-lm");
        assert_eq!(v["changed"], json!(true), "{v}");
        assert!(v.get("reembed").is_none(), "{v}");
        assert!(!tmp.path().join("typo").exists());
        let data = resolve_paths(&FakePaths::new(tmp.path().join("root")))
            .unwrap()
            .data_dir;
        let saved = Config::load(&data).unwrap().profile;
        assert_eq!(
            (saved.asr.as_str(), saved.speaker_embedding.as_str()),
            ("whisper-large-v3-turbo", "wespeaker-resnet34-lm")
        );
    }

    #[test]
    fn queued_recommendation_respects_new_languages_a_newer_model_and_an_explicit_default() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let data = resolve_paths(deps(root).paths.as_ref()).unwrap().data_dir;
        let default = Profile::default().asr;
        let whisper = "whisper-large-v3-turbo";
        let recommend = || select_model(root, "asr", whisper, Some(&default)).unwrap();
        let (edited, ()) =
            Config::update(&data, |c| c.set_preferred_languages(["en", "ja"])).unwrap();
        assert_eq!(recommend()["skipped"], "selection_changed");
        assert_eq!(Config::load(&data).unwrap(), edited);
        Config::update(&data, |c| c.set_preferred_languages(["en"])).unwrap();
        assert_eq!(recommend()["changed"], true);
        let automatic = Config::load(&data).unwrap();
        assert_eq!(automatic.profile.asr, whisper);
        assert!(!automatic.setup.asr_chosen);
        assert_eq!(recommend()["skipped"], "selection_changed");
        use_model(root, "asr", &default);
        let explicit = Config::load(&data).unwrap();
        assert!(explicit.setup.asr_chosen);
        assert_eq!(recommend()["skipped"], "selection_changed");
        assert_eq!(Config::load(&data).unwrap(), explicit);
    }

    #[test]
    fn automatic_selection_requires_a_verified_and_supported_live_model() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let data = resolve_paths(deps(root).paths.as_ref()).unwrap().data_dir;
        std::fs::create_dir_all(&data).unwrap();
        let models = r#"[[model]]
id = "test-asr"
roles = ["asr"]
runtime = "onnx"
license = "Apache-2.0"
license_verified = true
live_model = "test-live"
[[model]]
id = "test-live"
roles = ["live"]
runtime = "onnx"
license = "Apache-2.0"
"#;
        let before = Config::load(&data).unwrap();
        for (settings, reason) in [
            ("license_verified = false", "licence of test-live"),
            (
                "license_verified = true\nplatforms = ['another-os']",
                "test-live is unavailable",
            ),
        ] {
            std::fs::write(data.join("models.toml"), format!("{models}{settings}\n")).unwrap();
            let err = select_model(root, "asr", "test-asr", Some(&before.profile.asr)).unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
            assert_eq!(Config::load(&data).unwrap(), before);
        }
    }

    #[test]
    fn models_use_reconciles_setup_models_completion_atomically() {
        let tmp = tempfile::tempdir().unwrap();
        let data = resolve_paths(&FakePaths::new(tmp.path().join("root")))
            .unwrap()
            .data_dir;
        std::fs::create_dir_all(&data).unwrap();

        // Install a tiny custom speech profile (VAD + two ASR models + diarizer + speaker)
        // in `models.toml` with matching `.verified` markers for the installed set.
        let payload = b"ok";
        let sha = broscribe_core::schema::sha256_hex(payload);
        let write_entry = |id: &str, roles: &str, extra: &str| {
            format!(
                "[[model]]\nid = \"{id}\"\nname = \"{id}\"\nroles = [{roles}]\n\
                 runtime = \"onnx\"\nlicense = \"Apache-2.0\"\nlicense_verified = true\n{extra}\
                 [[model.files]]\nurl = \"https://example.invalid/{id}.bin\"\n\
                 sha256 = \"{sha}\"\nbytes = {}\n",
                payload.len()
            )
        };
        let toml = [
            write_entry("test-vad", "\"vad\"", ""),
            write_entry("test-asr-a", "\"asr\", \"live\"", ""),
            write_entry("test-asr-b", "\"asr\", \"live\"", ""),
            write_entry("test-asr-missing", "\"asr\", \"live\"", ""),
            write_entry("test-diar", "\"diarization\"", ""),
            write_entry("test-spk", "\"speaker_embedding\"", ""),
        ]
        .concat();
        std::fs::write(data.join("models.toml"), toml).unwrap();

        let install = |id: &str| {
            let dir = data.join("models").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            let file = format!("{id}.bin");
            std::fs::write(dir.join(&file), payload).unwrap();
            let marker = json!({
                "id": id,
                "sources": [{ "file": file, "sha256": sha }],
                "files": [{ "path": file, "sha256": sha, "bytes": payload.len() }],
            });
            std::fs::write(dir.join(".verified"), marker.to_string()).unwrap();
        };
        for id in [
            "test-vad",
            "test-asr-a",
            "test-asr-b",
            "test-diar",
            "test-spk",
        ] {
            install(id);
        }

        // Start with installed profile A and `"models"` absent: switching to installed B
        // must NOT add `"models"`.
        Config::update(&data, |c| {
            c.profile.vad = "test-vad".into();
            c.profile.asr = "test-asr-a".into();
            c.profile.diarization = "test-diar".into();
            c.profile.speaker_embedding = "test-spk".into();
            c.setup.completed_steps.clear();
            Ok(())
        })
        .unwrap();
        use_model(tmp.path(), "asr", "test-asr-b");
        let saved = Config::load(&data).unwrap();
        assert_eq!(saved.profile.asr, "test-asr-b");
        assert!(!saved.setup.completed_steps.iter().any(|s| s == "models"));

        // With `"models"` marked complete, switching to another fully installed speech
        // profile keeps `"models"` complete.
        Config::update(&data, |c| {
            c.setup.completed_steps.push("models".into());
            Ok(())
        })
        .unwrap();
        use_model(tmp.path(), "asr", "test-asr-a");
        let saved = Config::load(&data).unwrap();
        assert_eq!(saved.profile.asr, "test-asr-a");
        assert!(saved.setup.completed_steps.iter().any(|s| s == "models"));

        // Switching to an uninstalled ASR atomically removes `"models"`.
        use_model(tmp.path(), "asr", "test-asr-missing");
        let saved = Config::load(&data).unwrap();
        assert_eq!(saved.profile.asr, "test-asr-missing");
        assert!(!saved.setup.completed_steps.iter().any(|s| s == "models"));

        // Even when another speech role is invalid (not in registry), repairing ASR
        // never aborts `models use` and clears `"models"`.
        Config::update(&data, |c| {
            c.profile.diarization = "nonexistent-diar".into();
            c.setup.completed_steps.push("models".into());
            Ok(())
        })
        .unwrap();
        use_model(tmp.path(), "asr", "test-asr-b");
        let saved = Config::load(&data).unwrap();
        assert_eq!(saved.profile.asr, "test-asr-b");
        assert!(!saved.setup.completed_steps.iter().any(|s| s == "models"));
    }
}
