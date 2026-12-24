//! The last application-level boundary before handing data to a provider.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_core::config::{Config, ProviderConsent};
use broscribe_core::confirmation::Preview;
use broscribe_core::index::{Index, meeting_window_revision};
use broscribe_core::ops::attribution_revision;
use broscribe_core::publication::TranscriptRevision;
pub use broscribe_core::publication::transcript_revision;
use broscribe_core::publication::{PROVIDER_APPROVAL_CHANGED, SEARCH_APPROVAL_CHANGED};
use broscribe_core::queue::{JobId, LeaseHandle, Queue, VECTORS_KIND};
use broscribe_core::schema::{Meeting, Source};
use broscribe_core::{Error, Library, MeetingId, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::llm::registry::{ProviderEntry, ProviderPurpose, ProviderRegistry, ProviderRuntime};

/// IDs of the LLM providers enrichment may use, in order: `only` when
/// given, else the profile's `llm` list, else every enabled provider; each
/// must be an `llm` provider of the registry, enabled with recorded consent.
/// Fails when none is left (nothing is ever sent without consent).
pub fn llm_provider_ids(
    config: &Config,
    registry: &ProviderRegistry,
    only: Option<&str>,
) -> Result<Vec<String>> {
    let usable = |id: &str| {
        registry
            .get(id)
            .is_some_and(|e| e.purpose == ProviderPurpose::Llm)
            && config.provider(id).is_some_and(|p| p.is_consented())
    };
    if let Some(id) = only {
        registry.require(id)?.require_llm()?;
        if !usable(id) {
            return Err(Error::InvalidInput(format!(
                "provider {id} is not enabled; run `broscribe providers enable {id}` and accept its consent text first"
            )));
        }
        return Ok(vec![id.to_owned()]);
    }
    let ids: Vec<String> = if config.profile.llm.is_empty() {
        config.providers.keys().cloned().collect()
    } else {
        config.profile.llm.clone()
    };
    let ids: Vec<String> = ids.into_iter().filter(|id| usable(id)).collect();
    if ids.is_empty() {
        return Err(Error::InvalidInput(
            "no LLM provider is enabled with consent; run `broscribe providers list`, then \
             `broscribe providers enable <id>` and accept its consent text"
                .into(),
        ));
    }
    Ok(ids)
}

/// Display labels and a binding to the ordered set of usable destinations.
pub fn llm_confirmation(
    config: &Config,
    registry: &ProviderRegistry,
    only: Option<&str>,
) -> Result<(Vec<String>, String)> {
    let preview = llm_preview(config, registry, only)?;
    Ok((preview.label, preview.token))
}

/// Fingerprint of who receives a recorded meeting's summary request, in
/// order: each provider's whole registry entry, whose arguments can name a
/// server, and the consent given to it. Only the configured model is left out:
/// another one keeps the approval, even where that server passes requests on.
pub fn recorded_recipients(config: &Config, registry: &ProviderRegistry) -> Result<String> {
    let destinations = llm_destinations(config, registry, None)?;
    let who: Vec<_> = (destinations.iter())
        .map(|(entry, grant, _)| (entry, grant))
        .collect();
    ProviderConsent::fingerprint(&who)
}

/// Whether meetings from `source` may be sent without asking each time: the
/// user switched that on and, for recorded ones, did so for exactly the
/// providers that would receive them now. The one policy check, for queueing,
/// starting and sending alike.
pub fn auto_approved(config: &Config, registry: &ProviderRegistry, source: Source) -> bool {
    match source {
        Source::Import => config.auto_enriches(source),
        Source::Recording => config.recorded_approval().is_some_and(|(_, approved)| {
            recorded_recipients(config, registry).is_ok_and(|now| now == approved)
        }),
    }
}

/// What a job must carry to send anything: the token of
/// [`llm_confirmation`] and, when the setting for recorded meetings queued
/// it, the opt-in it was queued under ([`Config::recorded_opt_in`]).
pub fn job_confirmation(
    config: &Config,
    registry: &ProviderRegistry,
    only: Option<&str>,
    auto: AutoApproval<'_>,
) -> Result<String> {
    let (_, token) = llm_confirmation(config, registry, only)?;
    match auto {
        AutoApproval::Summary(Source::Recording) | AutoApproval::Template(Source::Recording, _) => {
            (config.recorded_opt_in())
                .filter(|_| auto_approved(config, registry, Source::Recording))
                .map(|opt_in| token + &opt_in)
                .ok_or_else(|| denied("recorded meetings are not summarized automatically"))
        }
        _ => Ok(token),
    }
}

type LlmDestination<'a> = (&'a ProviderEntry, ProviderConsent, Option<&'a str>);

/// The providers of [`llm_provider_ids`], each with its grant and model.
fn llm_destinations<'a>(
    config: &'a Config,
    registry: &'a ProviderRegistry,
    only: Option<&str>,
) -> Result<Vec<LlmDestination<'a>>> {
    let mut destinations = Vec::new();
    for id in llm_provider_ids(config, registry, only)? {
        let entry = registry.require(&id)?;
        let Some(grant) = ProviderConsent::capture(
            config,
            &id,
            entry.runtime == ProviderRuntime::OpenaiCompatibleHttp,
        ) else {
            continue;
        };
        let model = config
            .provider(&id)
            .and_then(|provider| provider.model.as_deref());
        destinations.push((entry, grant, model));
    }
    if destinations.is_empty() {
        return Err(Error::ConsentRequired(
            "no LLM destination is configured with consent".into(),
        ));
    }
    Ok(destinations)
}

pub fn llm_preview(
    config: &Config,
    registry: &ProviderRegistry,
    only: Option<&str>,
) -> Result<Preview<Vec<String>>> {
    Preview::from_resolved(
        &llm_destinations(config, registry, only)?,
        |destinations| {
            destinations
                .iter()
                .map(|(entry, grant, _)| {
                    // Nobody receives anything unnamed.
                    let name = match entry.name.trim() {
                        "" => &entry.id,
                        name => name,
                    };
                    match grant.origin() {
                        Some(origin) => format!("{name} ({origin})"),
                        None => name.to_owned(),
                    }
                })
                .collect()
        },
        ProviderConsent::fingerprint,
    )
}

/// How the request selected its provider.
#[derive(Clone, Copy)]
pub enum Selection {
    Search,
    LlmProfile,
    Explicit,
}

/// The destination and model configuration used to build a transport.
#[derive(Debug)]
pub struct OutboundProvider {
    data_dir: PathBuf,
    entry: ProviderEntry,
    grant: ProviderConsent,
    configured_model: Option<String>,
    search: Option<String>,
    llm: Option<Vec<String>>,
    requested_model: Option<String>,
}

impl OutboundProvider {
    pub fn capture(
        data_dir: &Path,
        config: &Config,
        entry: &ProviderEntry,
        selection: Selection,
        requested_model: Option<&str>,
    ) -> Result<Self> {
        let grant = ProviderConsent::capture(
            config,
            &entry.id,
            entry.runtime == ProviderRuntime::OpenaiCompatibleHttp,
        )
        .ok_or_else(|| denied("provider has no consented destination"))?;
        Ok(Self {
            data_dir: data_dir.to_owned(),
            entry: entry.clone(),
            grant,
            configured_model: config.provider(&entry.id).and_then(|p| p.model.clone()),
            search: matches!(selection, Selection::Search)
                .then(|| config.profile.text_embedding.trim().to_owned()),
            llm: matches!(selection, Selection::LlmProfile).then(|| config.profile.llm.clone()),
            requested_model: requested_model.map(str::to_owned),
        })
    }

    fn check(
        &self,
        model: Option<&str>,
        auto: AutoApproval<'_>,
        job: Option<JobApproval<'_>>,
    ) -> Result<()> {
        let registry = ProviderRegistry::load(&self.data_dir)?;
        let (current, _) = Config::load_effective(&self.data_dir)?;
        if !self.grant.matches(&current) || registry.get(&self.entry.id) != Some(&self.entry) {
            return Err(denied("provider consent or destination changed"));
        }
        if current
            .provider(&self.entry.id)
            .and_then(|p| p.model.as_ref())
            != self.configured_model.as_ref()
            || self.requested_model.as_deref() != model
            || self
                .search
                .as_deref()
                .is_some_and(|id| id != current.profile.text_embedding.trim())
            || self
                .llm
                .as_ref()
                .is_some_and(|ids| ids != &current.profile.llm)
        {
            return Err(denied("provider or requested model changed"));
        }
        if let Some(job) = job {
            let only = job.input["provider"].as_str();
            let requested = job.input["model"].as_str();
            if only.is_some_and(|id| id != self.entry.id)
                || requested.is_some_and(|requested| Some(requested) != model)
                || job.input["provider_confirmation"]
                    .as_str()
                    .is_some_and(|expected| {
                        !job_confirmation(&current, &registry, only, auto)
                            .is_ok_and(|confirmation| confirmation == expected)
                    })
            {
                return Err(denied(
                    "the generation job's provider or model approval changed",
                ));
            }
        }
        let approved = match auto {
            AutoApproval::Manual => true,
            AutoApproval::Summary(source) => auto_approved(&current, &registry, source),
            AutoApproval::Template(source, id) => {
                auto_approved(&current, &registry, source)
                    && current.templates.auto.iter().any(|a| a == id)
            }
        };
        if !approved {
            return Err(denied("automatic generation approval changed"));
        }
        Ok(())
    }
}

/// Whether the user asked for a run, or a setting for meetings from this
/// [`Source`] did.
#[derive(Clone, Copy)]
pub enum AutoApproval<'a> {
    Manual,
    Summary(Source),
    Template(Source, &'a str),
}

/// The approved input of a leased job, read again after waiting for the
/// library and queue locks. The job's progress and heartbeat are independent.
#[derive(Clone, Copy)]
pub struct JobApproval<'a> {
    pub lease: &'a LeaseHandle,
    pub input: &'a Value,
}

/// Approval for sending meeting windows to Search.
#[derive(Clone, Copy)]
pub enum SearchApproval<'a> {
    /// An explicit index rebuild accepted the selected destination.
    RebuildBound(&'a str),
    Bound(&'a str),
    LocalOnly,
}

/// The revision of Search work scoped to one meeting.
#[derive(Clone, Copy)]
pub enum SearchRevision<'a> {
    Publication(&'a TranscriptRevision),
    Windows(&'a MeetingId, &'a str),
}

/// The source of a request's text. A direct request supplies its own text
/// (a search query or a synthetic provider test).
pub enum RequestScope<'a> {
    Direct,
    Dictation {
        cancelled: Option<&'a AtomicBool>,
    },
    Windows {
        library: &'a Library,
        revisions: &'a HashMap<MeetingId, Option<String>>,
        job: Option<JobApproval<'a>>,
        publication: Option<SearchRevision<'a>>,
        approval: SearchApproval<'a>,
        cancelled: Option<&'a AtomicBool>,
    },
    Transcript {
        library: &'a Library,
        snapshot: &'a Meeting,
        job: Option<JobApproval<'a>>,
        auto: AutoApproval<'a>,
        cancelled: Option<&'a AtomicBool>,
    },
    Translation {
        library: &'a Library,
        snapshot: &'a Meeting,
        source_fingerprint: &'a str,
        job: Option<JobApproval<'a>>,
        cancelled: Option<&'a AtomicBool>,
    },
}

fn denied(message: &str) -> Error {
    Error::ConsentRequired(message.into())
}

pub(crate) fn missing_scope() -> Error {
    denied("provider requests require a text source and approval")
}

fn check_job(tx: &broscribe_core::WriteTx<'_>, job: &Option<JobApproval<'_>>) -> Result<()> {
    if let Some(job) = job {
        let current = job.lease.read_in(tx)?;
        if current.state != broscribe_core::queue::JobState::Running || current.input != *job.input
        {
            return Err(denied("the job's approval changed"));
        }
    }
    Ok(())
}

impl RequestScope<'_> {
    pub(crate) fn cancellation(&self) -> Option<&AtomicBool> {
        match self {
            Self::Transcript { cancelled, .. }
            | Self::Translation { cancelled, .. }
            | Self::Windows { cancelled, .. }
            | Self::Dictation { cancelled } => *cancelled,
            Self::Direct => None,
        }
    }

    pub(crate) fn check_cancelled(&self) -> Result<()> {
        let state = match self {
            Self::Transcript {
                cancelled: Some(flag),
                ..
            }
            | Self::Translation {
                cancelled: Some(flag),
                ..
            } => Some((*flag, "generation was interrupted; nothing was saved")),
            Self::Windows {
                cancelled: Some(flag),
                ..
            } => Some((
                *flag,
                "search indexing was interrupted; completed batches were kept",
            )),
            Self::Dictation {
                cancelled: Some(flag),
            } => Some((*flag, "dictation was interrupted")),
            Self::Direct
            | Self::Transcript { .. }
            | Self::Translation { .. }
            | Self::Windows { .. }
            | Self::Dictation { .. } => None,
        };
        if let Some((flag, message)) = state
            && flag.load(Ordering::SeqCst)
        {
            return Err(Error::Service {
                code: "interrupted",
                message: message.into(),
            });
        }
        Ok(())
    }
}

pub fn transcript_changed(snapshot: &Meeting, current: &Meeting) -> bool {
    meeting_window_revision(current) != meeting_window_revision(snapshot)
        || attribution_revision(current) != attribution_revision(snapshot)
        || current.notes != snapshot.notes
        || current.bookmarks != snapshot.bookmarks
        || current.grouping_revision() != snapshot.grouping_revision()
        || current.languages != snapshot.languages
        || current.known_start_and_offset() != snapshot.known_start_and_offset()
}

/// One gate for every provider dispatch. Wait on source/approval locks
/// first. Read the provider config last, then hand the prepared request
/// directly to the transport. No lock is held for inference or the reply.
pub(crate) fn dispatch<T>(
    provider: Option<&OutboundProvider>,
    model: Option<&str>,
    scope: &RequestScope<'_>,
    send: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let check_destination = |auto, job| {
        scope.check_cancelled()?;
        if let Some(provider) = provider {
            provider.check(model, auto, job)?;
        }
        Ok(())
    };
    let search_gate_error = |error| match error {
        Error::ConsentRequired(_) => denied(SEARCH_APPROVAL_CHANGED),
        error => error,
    };
    match scope {
        RequestScope::Direct | RequestScope::Dictation { .. } => {
            check_destination(AutoApproval::Manual, None)?
        }
        RequestScope::Windows {
            library,
            revisions,
            job,
            publication,
            approval,
            cancelled: _,
        } => {
            scope.check_cancelled()?;
            let checked = library.write(|tx| {
                check_job(tx, job)?;
                let mut verified_publication_id = None;
                if let Some(publication) = publication {
                    let (id, approved) = match publication {
                        SearchRevision::Publication(revision) => {
                            revision.require_current(tx)?;
                            verified_publication_id = Some(revision.meeting());
                            (revision.meeting(), revision.windows())
                        }
                        SearchRevision::Windows(id, revision) => (*id, *revision),
                    };
                    if revisions.len() != 1
                        || revisions.get(id).and_then(|revision| revision.as_deref())
                            != Some(approved)
                    {
                        return Err(denied(
                            "the Search window revision differs from the approved publication",
                        ));
                    }
                }
                let index = Index::open_unmigrated(tx.root())?;
                // Local inference (`provider.is_none()`) sends nothing off-machine
                // and checks `index.window_revision` here and again before storing;
                // remote providers (`provider_dispatch` always supplies `Some`)
                // re-verify canonical `meeting.json` through `WriteTx` (cached once
                // per transaction, refusing symlinks and conflicting homes).
                for (id, revision) in *revisions {
                    if provider.is_some() && verified_publication_id != Some(id) {
                        let current = tx.load_meeting_without_words(id)?;
                        if revision.as_deref() != Some(&meeting_window_revision(&current)) {
                            return Err(denied("the Search window revision changed"));
                        }
                    }
                    if index.window_revision(id)? != *revision {
                        return Err(denied("the Search window revision changed"));
                    }
                }
                if let Some(provider) = provider {
                    if let SearchApproval::Bound(expected) = approval
                        && job.is_none()
                        && let Some(queue) = Queue::open_existing(tx.root())?
                    {
                        for id in revisions.keys() {
                            match queue.get(&JobId::for_key(VECTORS_KIND, id.as_str())) {
                                Ok(current)
                                    if current.input["search_confirmation"]
                                        .as_str()
                                        .is_some_and(|approved| approved != *expected) =>
                                {
                                    return Err(denied(
                                        "the current Search job has a narrower approval",
                                    ));
                                }
                                Ok(_) | Err(Error::NotFound(_)) => {}
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    match approval {
                        SearchApproval::RebuildBound(expected)
                            if provider
                                .grant
                                .search_fingerprint(provider.configured_model.as_deref())?
                                == *expected => {}
                        SearchApproval::Bound(expected)
                            if job.is_none_or(|job| {
                                job.input["search_confirmation"].as_str() == Some(*expected)
                                    && job.input["search_model"]
                                        .as_str()
                                        .is_none_or(|model| model == provider.entry.id)
                            }) && provider
                                .grant
                                .search_fingerprint(provider.configured_model.as_deref())?
                                == *expected => {}
                        _ => {
                            return Err(denied(
                                "the Search destination is not approved for this revision",
                            ));
                        }
                    }
                }
                check_destination(AutoApproval::Manual, None)
            });
            checked.map_err(search_gate_error)?;
        }
        RequestScope::Transcript {
            library,
            snapshot,
            job,
            auto,
            ..
        } => {
            let checked = library.write(|tx| {
                check_job(tx, job)?;
                let current = tx.load_meeting(&snapshot.id)?;
                if transcript_changed(snapshot, &current) || current.segments != snapshot.segments {
                    return Err(broscribe_core::publication::stale_transcript());
                }
                if let Some(job) = job {
                    if let Some(revision) = job.input.get("publication_revision") {
                        let revision = TranscriptRevision::deserialize(revision)
                            .map_err(|_| broscribe_core::publication::stale_transcript())?;
                        if !revision.matches(snapshot)? {
                            return Err(broscribe_core::publication::stale_transcript());
                        }
                    } else if provider.is_some()
                        && job.input["transcript_revision"].as_str()
                            != Some(&transcript_revision(snapshot)?)
                    {
                        return Err(broscribe_core::publication::stale_transcript());
                    }
                }
                check_destination(*auto, *job)
            });
            checked.map_err(|error| match error {
                Error::ConsentRequired(_) => denied(PROVIDER_APPROVAL_CHANGED),
                error => error,
            })?;
        }
        RequestScope::Translation {
            library,
            snapshot,
            source_fingerprint,
            job,
            ..
        } => {
            let checked = library.write(|tx| {
                check_job(tx, job)?;
                let current = tx.load_meeting_without_words(&snapshot.id)?;
                if broscribe_core::translation::source_fingerprint(&current) != *source_fingerprint
                {
                    return Err(broscribe_core::publication::stale_translation());
                }
                check_destination(AutoApproval::Manual, *job)
            });
            checked.map_err(|error| match error {
                Error::ConsentRequired(_) => denied(PROVIDER_APPROVAL_CHANGED),
                error => error,
            })?;
        }
    }
    scope.check_cancelled()?;
    send()
}

pub(crate) fn provider_dispatch<T>(
    provider: Option<&OutboundProvider>,
    model: Option<&str>,
    scope: Option<&RequestScope<'_>>,
    send: impl FnOnce() -> Result<T>,
) -> Result<T> {
    // Unit tests of response parsing and command containment use unbound
    // loopback servers or synthetic executables.
    if cfg!(test) && provider.is_none() && scope.is_none() {
        return dispatch(None, model, &RequestScope::Direct, send);
    }
    let provider = provider.ok_or_else(missing_scope)?;
    dispatch(
        Some(provider),
        model,
        scope.ok_or_else(missing_scope)?,
        send,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::schema::now;

    #[test]
    fn an_automatic_send_needs_the_setting_for_its_source() {
        use broscribe_core::config::{AutoEnrich, ProviderConfig};
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.providers.insert(
            "openai-http".into(),
            ProviderConfig {
                enabled: true,
                consented_at: Some(now()),
                model: Some("synthetic-model".into()),
                base_url: Some("http://127.0.0.1:9/v1".into()),
            },
        );
        config.templates.auto = vec!["bant".into()];
        config.save(dir.path()).unwrap();
        let registry = ProviderRegistry::builtin().unwrap();
        let entry = registry.require("openai-http").unwrap();
        let provider =
            OutboundProvider::capture(dir.path(), &config, entry, Selection::LlmProfile, None)
                .unwrap();
        for (imports, recorded) in [(true, false), (false, true), (false, false)] {
            config.auto_enrich = if imports {
                AutoEnrich::New
            } else {
                AutoEnrich::Off
            };
            let to = recorded_recipients(&config, &registry).unwrap();
            config.approve_recorded(recorded.then_some(&to));
            config.save(dir.path()).unwrap();
            for (source, on) in [(Source::Import, imports), (Source::Recording, recorded)] {
                let sends = |auto| provider.check(None, auto, None).is_ok();
                assert_eq!(sends(AutoApproval::Summary(source)), on);
                assert_eq!(sends(AutoApproval::Template(source, "bant")), on);
                assert!(!sends(AutoApproval::Template(source, "other")));
                assert!(sends(AutoApproval::Manual));
            }
        }
        // On, but for someone else.
        config.approve_recorded(Some(&"0".repeat(64)));
        config.save(dir.path()).unwrap();
        for auto in [
            AutoApproval::Summary(Source::Recording),
            AutoApproval::Template(Source::Recording, "bant"),
        ] {
            assert!(provider.check(None, auto, None).is_err());
        }
        // Someone else is another server, argument or consent, not a model.
        let to = recorded_recipients(&config, &registry).unwrap();
        config.approve_recorded(Some(&to));
        type Change = fn(&mut ProviderConfig, &mut ProviderEntry);
        let changes: [(Change, bool); 4] = [
            (|p, _| p.model = Some("another-model".into()), true),
            (
                |p, _| p.base_url = Some("http://127.0.0.1:8/v1".into()),
                false,
            ),
            (
                |p, _| p.consented_at = Some("2026-01-05T00:00:00Z".parse().unwrap()),
                false,
            ),
            (|_, e| e.trailing_args.push("--server=b".into()), false),
        ];
        for (n, (change, on)) in changes.into_iter().enumerate() {
            let (mut config, mut registry) = (config.clone(), registry.clone());
            let entry = (registry.providers.iter_mut()).find(|e| e.id == "openai-http");
            change(
                config.providers.get_mut("openai-http").unwrap(),
                entry.unwrap(),
            );
            let approved = auto_approved(&config, &registry, Source::Recording);
            assert_eq!(approved, on, "change {n}");
        }
    }

    #[test]
    fn changed_transcript_and_search_approval_have_distinct_refusals() {
        let tmp = tempfile::tempdir().unwrap();
        let library = Library::open(tmp.path()).unwrap();
        let mut meeting = Meeting::new(MeetingId::random(), Source::Import, now());
        library
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let snapshot = meeting.clone();
        let old_windows = meeting_window_revision(&meeting);
        meeting.notes.push(broscribe_core::schema::Note {
            at_s: 0.0,
            text: "Synthetic revision.".into(),
        });
        library.write(|tx| tx.save_meeting(&meeting)).unwrap();

        let error = dispatch(
            None,
            None,
            &RequestScope::Transcript {
                library: &library,
                snapshot: &snapshot,
                job: None,
                auto: AutoApproval::Manual,
                cancelled: None,
            },
            || -> Result<()> { panic!("stale transcript reached transport") },
        )
        .unwrap_err();
        assert_eq!(error.code(), broscribe_core::publication::STALE_TRANSCRIPT);
        assert_eq!(
            error.to_string(),
            "The transcript changed. Summarise again."
        );

        let revisions = HashMap::from([(meeting.id.clone(), Some(old_windows))]);
        let revision = TranscriptRevision::capture(&snapshot).unwrap();
        let error = dispatch(
            None,
            None,
            &RequestScope::Windows {
                library: &library,
                revisions: &revisions,
                job: None,
                publication: Some(SearchRevision::Publication(&revision)),
                approval: SearchApproval::LocalOnly,
                cancelled: None,
            },
            || -> Result<()> { panic!("stale Search approval reached transport") },
        )
        .unwrap_err();
        assert!(
            matches!(error, Error::ConsentRequired(message) if message == SEARCH_APPROVAL_CHANGED)
        );
    }

    #[test]
    fn translation_scope_ignores_metadata_edits_and_refuses_segment_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let library = Library::open(tmp.path()).unwrap();
        let mut meeting = Meeting::new(MeetingId::random(), Source::Import, now());
        meeting.segments.push(broscribe_core::schema::Segment {
            id: 0,
            track: "mic".into(),
            speaker: None,
            start: 0.0,
            end: 2.0,
            text: "Original line".into(),
            original_text: None,
            words: vec![broscribe_core::schema::Word {
                text: "Original".into(),
                start: 0.0,
                end: 1.0,
            }],
            speech_overlap: Vec::new(),
        });
        library
            .write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
        let snapshot = meeting.clone();
        let fingerprint = broscribe_core::translation::source_fingerprint(&snapshot);
        meeting.notes.push(broscribe_core::schema::Note {
            at_s: 0.5,
            text: "Synthetic note.".into(),
        });
        meeting.bookmarks.push(broscribe_core::schema::Bookmark {
            at_s: 1.0,
            label: Some("Synthetic bookmark".into()),
        });
        meeting.title = Some("Renamed meeting".into());
        library.write(|tx| tx.save_meeting(&meeting)).unwrap();

        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        let allowed = dispatch(
            None,
            None,
            &RequestScope::Translation {
                library: &library,
                snapshot: &snapshot,
                source_fingerprint: &fingerprint,
                job: None,
                cancelled: None,
            },
            || Ok("sent"),
        )
        .unwrap();
        assert_eq!(allowed, "sent");
        #[cfg(debug_assertions)]
        assert_eq!(broscribe_core::library::transcript_reads(), (1, 0));

        meeting.segments[0].text = "Changed line".into();
        library.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let error = dispatch(
            None,
            None,
            &RequestScope::Translation {
                library: &library,
                snapshot: &snapshot,
                source_fingerprint: &fingerprint,
                job: None,
                cancelled: None,
            },
            || -> Result<()> { panic!("stale translation reached transport") },
        )
        .unwrap_err();
        assert_eq!(error.code(), broscribe_core::publication::STALE_TRANSCRIPT);
        assert_eq!(
            error.to_string(),
            broscribe_core::publication::TRANSLATION_TRANSCRIPT_CHANGED
        );
    }

    #[test]
    fn windows_scope_local_skips_disk_scan_and_remote_refuses_symlinks_and_conflicts() {
        use broscribe_core::config::ProviderConfig;

        let tmp = tempfile::tempdir().unwrap();
        let lib_dir = tmp.path().join("library");
        let data_dir = tmp.path().join("data");
        let library = Library::open(&lib_dir).unwrap();

        let make_meeting = |text: &str| {
            let mut m = Meeting::new(MeetingId::random(), Source::Import, now());
            m.segments.push(broscribe_core::schema::Segment {
                id: 0,
                track: "mic".into(),
                speaker: None,
                start: 0.0,
                end: 2.0,
                text: text.into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            });
            m
        };
        let mut m1 = make_meeting("First synthetic meeting.");
        let m2 = make_meeting("Second synthetic meeting.");
        let m3 = make_meeting("Third synthetic meeting.");
        library
            .write(|tx| {
                for m in [&m1, &m2, &m3] {
                    tx.create_meeting_dir(m)?;
                    tx.save_meeting(m)?;
                }
                Index::rebuild(tx)?;
                Ok(())
            })
            .unwrap();
        let rev1 = meeting_window_revision(&m1);
        let rev2 = meeting_window_revision(&m2);
        let revisions = HashMap::from([(m1.id.clone(), Some(rev1))]);

        // Local inference: skips folder walk and meeting.json re-parse.
        #[cfg(debug_assertions)]
        broscribe_core::library::reset_read_counters();
        dispatch(
            None,
            None,
            &RequestScope::Windows {
                library: &library,
                revisions: &revisions,
                job: None,
                publication: None,
                approval: SearchApproval::LocalOnly,
                cancelled: None,
            },
            || Ok(()),
        )
        .unwrap();
        #[cfg(debug_assertions)]
        {
            assert_eq!(broscribe_core::library::scan_meeting_folders_count(), 0);
            assert_eq!(broscribe_core::library::meeting_reads(), 0);
        }

        // Remote provider: verifies canonical meeting.json authoritatively.
        let mut config = Config::default();
        config.profile.text_embedding = "openai-embeddings".into();
        let pc: ProviderConfig = serde_json::from_value(serde_json::json!({
            "enabled": true,
            "consented_at": now(),
            "model": "synthetic-embed",
            "base_url": "http://127.0.0.1:9/v1",
        }))
        .unwrap();
        config.providers.insert("openai-embeddings".into(), pc);
        config.save(&data_dir).unwrap();
        let registry = ProviderRegistry::builtin().unwrap();
        let entry = registry.require("openai-embeddings").unwrap();
        let provider = OutboundProvider::capture(
            &data_dir,
            &config,
            entry,
            Selection::Search,
            Some("synthetic-embed"),
        )
        .unwrap();
        let approval_fp = provider
            .grant
            .search_fingerprint(Some("synthetic-embed"))
            .unwrap();

        dispatch(
            Some(&provider),
            Some("synthetic-embed"),
            &RequestScope::Windows {
                library: &library,
                revisions: &revisions,
                job: None,
                publication: None,
                approval: SearchApproval::RebuildBound(&approval_fp),
                cancelled: None,
            },
            || Ok(()),
        )
        .unwrap();

        // Unindexed on-disk transcript change must refuse remote send.
        m1.segments[0].text = "Edited on disk only.".into();
        library.write(|tx| tx.save_meeting(&m1)).unwrap();
        let err = dispatch(
            Some(&provider),
            Some("synthetic-embed"),
            &RequestScope::Windows {
                library: &library,
                revisions: &revisions,
                job: None,
                publication: None,
                approval: SearchApproval::RebuildBound(&approval_fp),
                cancelled: None,
            },
            || -> Result<()> { panic!("stale meeting reached remote provider") },
        )
        .unwrap_err();
        assert!(
            matches!(err, Error::ConsentRequired(message) if message == SEARCH_APPROVAL_CHANGED)
        );

        // Conflicting duplicate folder with the same meeting ID must refuse remote send.
        let m2_dir = library.meeting_dir(&m2.id).unwrap();
        let conflict_dir = m2_dir.parent().unwrap().join(format!(
            "0000-conflict-{}",
            m2_dir.file_name().unwrap().to_str().unwrap()
        ));
        std::fs::create_dir(&conflict_dir).unwrap();
        std::fs::copy(
            m2_dir.join("meeting.json"),
            conflict_dir.join("meeting.json"),
        )
        .unwrap();
        let rev2_map = HashMap::from([(m2.id.clone(), Some(rev2))]);
        let err = dispatch(
            Some(&provider),
            Some("synthetic-embed"),
            &RequestScope::Windows {
                library: &library,
                revisions: &rev2_map,
                job: None,
                publication: None,
                approval: SearchApproval::RebuildBound(&approval_fp),
                cancelled: None,
            },
            || -> Result<()> { panic!("conflicting meeting folder reached remote provider") },
        )
        .unwrap_err();
        assert_eq!(err.code(), "invalid_input");

        // Moving a meeting folder out and replacing it with a symlink must refuse remote send.
        #[cfg(unix)]
        {
            let rev3 = meeting_window_revision(&m3);
            let m3_dir = library.meeting_dir(&m3.id).unwrap();
            let external = tmp.path().join("external-copy");
            std::fs::rename(&m3_dir, &external).unwrap();
            std::os::unix::fs::symlink(&external, &m3_dir).unwrap();
            let rev3_map = HashMap::from([(m3.id.clone(), Some(rev3))]);
            let err = dispatch(
                Some(&provider),
                Some("synthetic-embed"),
                &RequestScope::Windows {
                    library: &library,
                    revisions: &rev3_map,
                    job: None,
                    publication: None,
                    approval: SearchApproval::RebuildBound(&approval_fp),
                    cancelled: None,
                },
                || -> Result<()> { panic!("symlinked meeting folder reached remote provider") },
            )
            .unwrap_err();
            assert_eq!(err.code(), "not_found");
        }
    }
}
