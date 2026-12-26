//! Account maintenance never holds a library lock and never starts sign-in.
//! EventKit calendars are read only here, in the helper that owns their macOS permission.
use crate::{
    Daemon,
    daemon::{Shared, lock},
};
use broscribe_core::calendar::{AccountAuthority, AccountRef, GoogleCalendarStamp};
use broscribe_integrations::{
    AccountState, AccountStatus, CalendarCache, IntegrationId, IntegrationStatus, Integrations,
    IntegrationsConfig, PublicError, SyncRow, upcoming::CalendarCacheSource,
};
use broscribe_ipc::{IpcError, NoticeKind, NotificationRequest, SystemCalendarAction};
use broscribe_platform::{BrowserLauncher, CalendarProvider, SecretStore, SystemCalendar};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
};

/// A healthy Google or Microsoft account: a meeting booked or moved today must still remind.
const REMOTE_SYNC_EVERY: chrono::TimeDelta = chrono::TimeDelta::minutes(15);
/// Minor skew tolerance before a persisted future `last_sync` counts as a clock rollback.
const FUTURE_CLOCK_SKEW: chrono::TimeDelta = chrono::TimeDelta::seconds(5);

/// Maintenance seam; production delegates expiry/daily refresh policy to the
/// integration service. Tests provide a local fake, never remote accounts.
pub trait IntegrationMaintenance: Send + Sync {
    fn reload(&self) -> Result<(), IpcError>;
    fn keep_alive(&self) -> Result<Vec<NotificationRequest>, IpcError>;
    /// Every report row is a [`SyncRow`]: counts and sanitized failures only.
    fn sync(&self, integration: Option<&str>, force: bool) -> Result<Vec<SyncRow>, IpcError>;
    /// An explicit native-calendar action of one provider; only `Connect` may ask macOS
    /// for that provider's permission.
    fn native_calendar(
        &self,
        provider: CalendarProvider,
        action: SystemCalendarAction,
    ) -> Result<IntegrationStatus, IpcError>;
    /// The live generation of one provider's opt-in while macOS grants it, checked by
    /// every consumer of that provider's snapshot events. Never requests permission.
    fn native_generation(&self, provider: CalendarProvider) -> Result<Option<u64>, IpcError>;
    /// The generation under which a native provider's cached calendar may enter a
    /// recording snapshot: that provider's live authority. Google answers only
    /// [`Self::google_authority`]; Microsoft only [`Self::remote_authority`].
    fn calendar_generation(&self, id: IntegrationId) -> Result<Option<u64>, IpcError>;
    /// Google's live account and calendar-selection generations, only while signed in with
    /// the configured client (never a legacy, unknown or other client's cache). Read-only.
    fn google_authority(&self) -> Result<Option<GoogleCalendarStamp>, IpcError>;
    fn remote_authority(&self, account: &AccountRef) -> Result<Option<AccountAuthority>, IpcError>;
    fn remote_calendar_events(&self) -> Result<CalendarRead, IpcError>;
    fn list_accounts(&self) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError>;
    /// Read-only calendar-authority account listing: avoids credential-bearing locks and
    /// propagates authoritative settings failures for stored active accounts.
    fn calendar_accounts(&self) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError>;
}

/// The authorized events from a read. A failed source can hide a recording
/// restriction, even when the remaining sources can still be displayed.
#[derive(Default)]
pub struct CalendarRead {
    pub cache: CalendarCache,
    pub incomplete: bool,
    /// Every event ID of each meeting [`cached_calendars`] joined, the listed one first.
    pub copies: Vec<Vec<String>>,
    pub series: broscribe_integrations::upcoming::CalendarSeries,
}

impl CalendarRead {
    /// Every event ID of the meeting `id` names, the one it is listed under first.
    pub(crate) fn ids(&self, id: &str) -> Vec<String> {
        let mut copies = self.copies.iter();
        copies
            .find(|ids| ids.iter().any(|copy| copy == id))
            .cloned()
            .unwrap_or_else(|| vec![id.to_owned()])
    }
}

/// Account I/O boundary: tests drive the real maintenance scheduler without
/// credentials, provider HTTP or wall-clock delays.
trait AccountService: Send + Sync {
    fn keep_alive(&self, id: IntegrationId) -> broscribe_integrations::Result<()>;
    fn state(
        &self,
        id: IntegrationId,
    ) -> broscribe_integrations::Result<broscribe_integrations::AccountState>;
    /// Reads one provider-wide calendar; the events its published copy holds.
    fn sync_calendar(
        &self,
        id: IntegrationId,
        from: chrono::DateTime<chrono::Utc>,
        to: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure>;
    fn native_calendar(
        &self,
        provider: CalendarProvider,
        action: SystemCalendarAction,
    ) -> broscribe_integrations::Result<IntegrationStatus>;
    fn native_generation(
        &self,
        provider: CalendarProvider,
    ) -> broscribe_integrations::Result<Option<u64>>;
    fn calendar_generation(&self, id: IntegrationId)
    -> broscribe_integrations::Result<Option<u64>>;
    fn google_authority(&self) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>>;
    fn list_accounts(
        &self,
    ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>;
    fn calendar_accounts(
        &self,
    ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>;
    fn keep_account_alive(&self, account: &AccountRef) -> broscribe_integrations::Result<()>;
    fn sync_account(
        &self,
        account: &AccountRef,
        from: chrono::DateTime<chrono::Utc>,
        to: chrono::DateTime<chrono::Utc>,
    ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync>;
    fn account_authority(
        &self,
        account: &AccountRef,
    ) -> broscribe_integrations::Result<Option<AccountAuthority>>;
    fn cached_account_calendar(
        &self,
        account: &AccountRef,
    ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache>;
}
impl AccountService for Integrations {
    fn keep_alive(&self, id: IntegrationId) -> broscribe_integrations::Result<()> {
        Integrations::keep_alive(self, id)
    }
    fn state(
        &self,
        id: IntegrationId,
    ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
        self.account_state(id)
    }
    fn sync_calendar(
        &self,
        id: IntegrationId,
        from: chrono::DateTime<chrono::Utc>,
        to: chrono::DateTime<chrono::Utc>,
    ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure> {
        Integrations::sync_calendar_fenced(self, id, from, to).map(|cache| cache.events.len())
    }
    fn native_calendar(
        &self,
        provider: CalendarProvider,
        action: SystemCalendarAction,
    ) -> broscribe_integrations::Result<IntegrationStatus> {
        let id = IntegrationId::of_provider(provider);
        match action {
            SystemCalendarAction::Status => self.status(id),
            SystemCalendarAction::Connect => self.connect_system_calendar(provider),
            SystemCalendarAction::Configure { calendar_ids } => {
                self.configure_native_calendars(provider, &calendar_ids)
            }
            SystemCalendarAction::Disconnect => {
                self.logout(id)?;
                self.status(id)
            }
        }
    }
    fn native_generation(
        &self,
        provider: CalendarProvider,
    ) -> broscribe_integrations::Result<Option<u64>> {
        Integrations::native_generation(self, provider)
    }
    fn calendar_generation(
        &self,
        id: IntegrationId,
    ) -> broscribe_integrations::Result<Option<u64>> {
        Integrations::calendar_generation(self, id)
    }
    fn google_authority(&self) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
        Integrations::google_authority(self)
    }
    fn list_accounts(
        &self,
    ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>> {
        Integrations::list_accounts(self, None)
    }
    fn calendar_accounts(
        &self,
    ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>> {
        Integrations::calendar_accounts(self, None)
    }
    fn keep_account_alive(&self, account: &AccountRef) -> broscribe_integrations::Result<()> {
        Integrations::keep_account_alive(self, account)
    }
    fn sync_account(
        &self,
        account: &AccountRef,
        from: chrono::DateTime<chrono::Utc>,
        to: chrono::DateTime<chrono::Utc>,
    ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync> {
        Integrations::sync_account(self, account, from, to)
    }
    fn account_authority(
        &self,
        account: &AccountRef,
    ) -> broscribe_integrations::Result<Option<AccountAuthority>> {
        Integrations::account_authority(self, account)
    }
    fn cached_account_calendar(
        &self,
        account: &AccountRef,
    ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache> {
        Integrations::cached_account_calendar(self, account)
    }
}

/// A sync keeps the retry state of the configuration it started with. An
/// in-flight denial that finishes after reload cannot delay the new service.
struct LoadedService {
    service: Arc<dyn AccountService>,
    sync_failures: Mutex<std::collections::HashMap<SyncContext, SyncFailure>>,
}

pub struct AccountMaintenance {
    data_dir: PathBuf,
    secrets: Arc<dyn SecretStore>,
    browser: Arc<dyn BrowserLauncher>,
    loaded: Mutex<Option<Arc<LoadedService>>>,
    /// Per-context sync serialization shared across service reloads so an older periodic
    /// read cannot publish over a newer manual refresh.
    sync_locks: Mutex<std::collections::HashMap<SyncContext, Arc<Mutex<()>>>>,
    /// Cached configuration-free service used for native calendars when
    /// `config.toml` failed to load, avoiding rebuilding it every 30 s.
    fallback_service: Mutex<Option<Arc<dyn AccountService>>>,
    notifications: Arc<Mutex<Vec<NotificationRequest>>>,
    now: Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>,
    /// The helper's system-calendar authority; `None` reports `helper_required`.
    system_calendar: Option<Arc<dyn SystemCalendar>>,
    /// The platform TLS strategy; `None` retains the constructor's public-root
    /// transport. Production entry points inject their native trust store.
    trust_store: Option<Arc<dyn broscribe_platform::TrustStore>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum SyncContext {
    Provider(IntegrationId),
    Account(AccountRef),
}

fn provider_contexts() -> impl Iterator<Item = IntegrationId> {
    IntegrationId::ALL
        .into_iter()
        .filter(|id| id.is_native_calendar() || *id == IntegrationId::Google)
}

/// A failing account is retried after 2, 4, 8 … minutes, at most hourly, rather than on
/// every one-minute maintenance tick; a forced (user) sync ignores it. Only affirmative
/// permanent denials / auth blocks (`Forbidden`, `insufficient_grant`, `Denied` routes with
/// no non-denial route error, `ReauthRequired`, `ConditionalAccessBlocked`) stay out of the
/// hourly retry loop and instead wait 24 hours (`daily_only`).
/// Either cooldown belongs to one sign-in and selection: a new generation, selection
/// generation or configuration reload starts afresh.
#[derive(Clone, Copy)]
struct SyncFailure {
    generation: u64,
    selection_generation: u64,
    last_sync_attempt: chrono::DateTime<chrono::Utc>,
    failures: u32,
    daily_only: bool,
}
impl SyncFailure {
    fn retry_at(self) -> chrono::DateTime<chrono::Utc> {
        if self.daily_only {
            return self.last_sync_attempt + chrono::Duration::days(1);
        }
        let minutes = 1i64 << self.failures.min(6);
        self.last_sync_attempt + chrono::Duration::minutes(minutes.min(60))
    }
}

#[derive(Clone, Copy)]
enum SyncDisposition {
    Clear,
    Exponential {
        generation: u64,
        selection_generation: u64,
    },
    DailyWait {
        generation: u64,
        selection_generation: u64,
    },
}

/// Only affirmative permanent-denial / auth-blocked sync errors wait 24 hours. Every other
/// failure (`account_identity_unavailable`, `transient`, `timeout`, `library_busy`, `io`,
/// `invalid_provider_response`, etc.) keeps exponential backoff.
fn is_permanent_denial_sync_error(error: &broscribe_integrations::IntegrationError) -> bool {
    matches!(
        error,
        broscribe_integrations::IntegrationError::Forbidden(_)
            | broscribe_integrations::IntegrationError::ReauthRequired(_)
            | broscribe_integrations::IntegrationError::ConditionalAccessBlocked
    ) || error.code() == "insufficient_grant"
}

/// Whether one Microsoft route outcome is affirmatively a permanent denial or auth block.
fn is_permanent_denial_target_outcome(
    outcome: &broscribe_integrations::CalendarTargetOutcome,
) -> bool {
    match outcome {
        broscribe_integrations::CalendarTargetOutcome::Denied { .. } => true,
        broscribe_integrations::CalendarTargetOutcome::Error { code } => matches!(
            code.as_str(),
            "forbidden" | "insufficient_grant" | "reauth_required" | "conditional_access_blocked"
        ),
        broscribe_integrations::CalendarTargetOutcome::Available { .. } => false,
    }
}

fn sign_in_notice(request: broscribe_integrations::ReauthNotification) -> NotificationRequest {
    NotificationRequest {
        notice: Some(NoticeKind::SignIn {
            provider: request.integration.provider_name().into(),
            account: request.account.is_some(),
        }),
        body: request.message,
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Sign-In Required",
            "Sign-in required",
        ),
        id: match &request.account {
            Some(account) => format!(
                "integration-reauth-{}-{}",
                request.integration.as_str(),
                account.account_id.as_str()
            ),
            None => format!("integration-reauth-{}", request.integration.as_str()),
        },
        actions: vec![broscribe_ipc::NotificationButton {
            id: "open".into(),
            label: "Sign in".into(),
        }],
        meeting_id: None,
    }
}

impl AccountMaintenance {
    pub fn new(
        data_dir: PathBuf,
        secrets: Arc<dyn SecretStore>,
        browser: Arc<dyn BrowserLauncher>,
    ) -> Self {
        Self {
            data_dir,
            secrets,
            browser,
            loaded: Mutex::new(None),
            sync_locks: Mutex::new(std::collections::HashMap::new()),
            fallback_service: Mutex::new(None),
            notifications: Arc::new(Mutex::new(Vec::new())),
            now: Arc::new(chrono::Utc::now),
            system_calendar: None,
            trust_store: None,
        }
    }

    /// Injects the helper's macOS calendar authority (the only process that has it).
    pub fn with_system_calendar(mut self, calendar: Arc<dyn SystemCalendar>) -> Self {
        self.system_calendar = Some(calendar);
        self
    }

    /// Injects the platform TLS strategy. An unavailable probe refuses provider
    /// traffic before connecting, without affecting reload, local calendars,
    /// status, sign-out or removal. Later native verification failures never
    /// substitute another root set.
    pub fn with_trust_store(mut self, store: Arc<dyn broscribe_platform::TrustStore>) -> Self {
        self.trust_store = Some(store);
        self
    }

    fn integrations(&self, config: IntegrationsConfig) -> Result<Integrations, IpcError> {
        let events = self.notifications.clone();
        let service = Integrations::new(
            &self.data_dir,
            config,
            self.secrets.clone(),
            self.browser.clone(),
            Arc::new(move |request| {
                lock(&events).push(sign_in_notice(request));
            }),
        )
        .map_err(public_error)?;
        let service = match &self.trust_store {
            Some(store) => service.with_shared_trust_store(store.clone()),
            None => service,
        };
        let service = match &self.system_calendar {
            Some(calendar) => service.with_system_calendar(calendar.clone()),
            None => service,
        };
        Ok(service)
    }

    fn install(&self, service: Arc<dyn AccountService>) {
        *lock(&self.loaded) = Some(Arc::new(LoadedService {
            service,
            sync_failures: Mutex::default(),
        }));
    }

    fn service(&self) -> Option<Arc<dyn AccountService>> {
        lock(&self.loaded)
            .as_ref()
            .map(|loaded| loaded.service.clone())
    }

    fn sync_lock(&self, context: &SyncContext) -> Arc<Mutex<()>> {
        let mut locks = lock(&self.sync_locks);
        Arc::clone(
            locks
                .entry(context.clone())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    /// Native calendars need no `config.toml` settings: when no configuration is loaded (for
    /// example a broken file), a configuration-free service still serves them, so disconnect
    /// always works.
    fn native_service(&self) -> Result<Arc<dyn AccountService>, IpcError> {
        if let Some(service) = self.service() {
            return Ok(service);
        }
        if let Some(service) = lock(&self.fallback_service).clone() {
            return Ok(service);
        }
        let service: Arc<dyn AccountService> =
            Arc::new(self.integrations(IntegrationsConfig::default())?);
        let mut fallback = lock(&self.fallback_service);
        Ok(fallback.get_or_insert(service).clone())
    }
}
impl IntegrationMaintenance for AccountMaintenance {
    fn reload(&self) -> Result<(), IpcError> {
        // One malformed `[integration.<name>]` table disables only that
        // integration; the others and the native calendars keep working.
        // The document's own parse error may quote setting values: only its code travels.
        let (config, invalid) = IntegrationsConfig::load_isolated(&self.data_dir).map_err(|e| {
            IpcError::new(e.code(), "integration configuration could not be loaded")
        })?;
        if !invalid.is_empty() {
            // Table names only: the messages may quote setting values.
            tracing::warn!(
                tables = ?invalid.keys().collect::<Vec<_>>(),
                "invalid integration settings ignored"
            );
        }
        let service = self.integrations(config)?;
        self.install(Arc::new(service));
        Ok(())
    }
    fn keep_alive(&self) -> Result<Vec<NotificationRequest>, IpcError> {
        let service = self.service().ok_or_else(|| {
            IpcError::new(
                "not_configured",
                "integration maintenance has not been loaded",
            )
        })?;
        for id in provider_contexts() {
            // One account failing never prevents the others from refreshing.
            if let Err(error) = service.keep_alive(id) {
                tracing::warn!(code = error.code(), "integration maintenance failed");
            }
        }
        let accounts = service.list_accounts().unwrap_or_else(|error| {
            tracing::warn!(
                code = error.code(),
                "account registry maintenance unavailable"
            );
            Vec::new()
        });
        for account in accounts {
            if account.access_error.as_deref() == Some("conditional_access_blocked") {
                continue;
            }
            if let Err(error) = service.keep_account_alive(&account.account) {
                tracing::warn!(code = error.code(), "account maintenance failed");
            }
        }
        Ok(std::mem::take(&mut *lock(&self.notifications)))
    }

    fn sync(&self, integration: Option<&str>, force: bool) -> Result<Vec<SyncRow>, IpcError> {
        let loaded = lock(&self.loaded).clone().ok_or_else(|| {
            IpcError::new(
                "not_configured",
                "integration maintenance has not been loaded",
            )
        })?;
        let service = &loaded.service;
        let selected = integration
            .map(IntegrationId::parse)
            .transpose()
            .map_err(public_error)?;
        let report_requested = force || selected.is_some();
        let mut results = Vec::new();
        let mut contexts: Vec<(SyncContext, IntegrationId)> = provider_contexts()
            .filter(|id| selected.is_none_or(|selected| selected == *id))
            .map(|id| (SyncContext::Provider(id), id))
            .collect();
        let (accounts, listed_accounts) = match service.list_accounts() {
            Ok(accounts) => (accounts, true),
            Err(error) if selected == Some(IntegrationId::MicrosoftGraph) => {
                return Err(public_error(error));
            }
            Err(error) => {
                tracing::warn!(code = error.code(), "account registry sync unavailable");
                (Vec::new(), false)
            }
        };
        if selected.is_none() && listed_accounts {
            let live_accounts: std::collections::HashSet<&AccountRef> =
                accounts.iter().map(|a| &a.account).collect();
            lock(&loaded.sync_failures).retain(|ctx, _| match ctx {
                SyncContext::Provider(_) => true,
                SyncContext::Account(account) => live_accounts.contains(account),
            });
            lock(&self.sync_locks).retain(|ctx, guard| match ctx {
                SyncContext::Provider(_) => true,
                SyncContext::Account(account) => {
                    live_accounts.contains(account) || Arc::strong_count(guard) > 1
                }
            });
        }
        for account in accounts {
            let id = broscribe_integrations::integration_id(account.account.integration);
            if selected.is_some_and(|selected| selected != id) {
                continue;
            }
            contexts.push((SyncContext::Account(account.account), id));
        }
        let mut requested_provider_error = None;
        for (context, id) in contexts {
            // Serialize read through publication and retry accounting per SyncContext across
            // reloads, never holding state/registry/credential locks before acquiring this.
            let context_lock = self.sync_lock(&context);
            let _sync_guard = lock(&context_lock);
            let now = (self.now)();
            let (from, to) = (
                now - chrono::Duration::days(1),
                now + chrono::Duration::days(30),
            );
            let (generation, selection_generation, last_sync, unavailable) = match &context {
                SyncContext::Provider(id) => {
                    let state = match service.state(*id) {
                        Ok(state) => state,
                        // One account failing never prevents the others from syncing.
                        Err(error) if selected.is_none() => {
                            tracing::warn!(code = error.code(), "reading integration state failed");
                            continue;
                        }
                        Err(error) => return Err(public_error(error)),
                    };
                    if state.status != broscribe_integrations::AccountStatus::Active {
                        // Background maintenance skips an inactive source. A request naming it gets
                        // the service's own direct answer (`signed_out`, `reauth_required`), given
                        // from durable state before any credential or provider use, as without the
                        // agent; it never reads as an empty success.
                        if selected.is_some() {
                            let events = service
                                .sync_calendar(*id, from, to)
                                .map_err(|failure| public_error(failure.error))?;
                            results.push(SyncRow::provider(*id, events));
                        }
                        continue;
                    }
                    // Nothing to read, and the service already recorded that; selecting a calendar
                    // clears that mark.
                    let idle = *id == IntegrationId::Google
                        && state.native_calendar_ids.is_empty()
                        && state.capabilities.calendar
                            == broscribe_integrations::Capability::NotRequested;
                    if idle && !report_requested {
                        continue;
                    }
                    (
                        state.generation,
                        state.selection_generation,
                        state.last_sync,
                        None,
                    )
                }
                SyncContext::Account(account) => {
                    let fresh = match service.list_accounts() {
                        Ok(accounts) => accounts.into_iter().find(|a| &a.account == account),
                        Err(error) if selected == Some(IntegrationId::MicrosoftGraph) => {
                            return Err(public_error(error));
                        }
                        Err(error) => {
                            tracing::warn!(
                                code = error.code(),
                                "account registry sync unavailable"
                            );
                            continue;
                        }
                    };
                    match fresh {
                        None => {
                            if !report_requested {
                                continue;
                            }
                            // Account removed while queued: let sync_account report account_not_found.
                            (0, 0, None, None)
                        }
                        Some(account) => {
                            let unavailable = if account.access_error.as_deref()
                                == Some("conditional_access_blocked")
                            {
                                Some("conditional_access_blocked")
                            } else if account.status
                                != broscribe_integrations::AccountStatus::Active
                            {
                                Some("reauth_required")
                            } else {
                                None
                            };
                            // Nothing to read, so nothing to save; selecting a calendar clears `last_sync`.
                            let idle = account.selected_calendars.is_empty()
                                && account.last_sync.is_some();
                            if (unavailable.is_some() || idle) && !report_requested {
                                continue;
                            }
                            (
                                account.generation,
                                account.selection_generation,
                                account.last_sync,
                                unavailable,
                            )
                        }
                    }
                }
            };
            if let Some(code) = unavailable {
                if let SyncContext::Account(account) = context {
                    let message = if code == "conditional_access_blocked" {
                        "Microsoft Conditional Access blocked this account; ask your organisation's administrator to inspect the sign-in logs."
                    } else {
                        "Reconnect this Microsoft account explicitly to restore access."
                    };
                    results.push(SyncRow::AccountFailed {
                        account,
                        error: PublicError {
                            code: code.to_owned(),
                            message: message.to_owned(),
                        },
                    });
                }
                continue;
            }
            // System calendars are local and cheap to read: every pass reads them, and
            // their `last_sync` may be older than the last read.
            let stale = id.is_native_calendar()
                || last_sync.is_none_or(|at| {
                    let elapsed = now - at;
                    !(-FUTURE_CLOCK_SKEW..REMOTE_SYNC_EVERY).contains(&elapsed)
                });
            let (needs_retry, backing_off) = {
                let mut failures = lock(&loaded.sync_failures);
                if failures.get(&context).is_some_and(|failure| {
                    failure.generation != generation
                        || failure.selection_generation != selection_generation
                }) {
                    failures.remove(&context);
                }
                if let Some(failure) = failures.get_mut(&context)
                    && failure.last_sync_attempt > now
                {
                    // Wall clock rolled back: clamp so backoff/denial wait stays bounded
                    // while valid denial cooldowns are preserved.
                    failure.last_sync_attempt = now;
                }
                let failure = failures.get(&context);
                (
                    failure.is_some_and(|failure| !failure.daily_only),
                    failure.is_some_and(|failure| now < failure.retry_at()),
                )
            };
            if force || ((stale || needs_retry) && !backing_off) {
                let result = match &context {
                    SyncContext::Provider(id) => service
                        .sync_calendar(*id, from, to)
                        .map(|events| (SyncRow::provider(*id, events), SyncDisposition::Clear)),
                    SyncContext::Account(account) => service
                        .sync_account(account, from, to)
                        .map(|outcome| {
                            use broscribe_integrations::{
                                AccountSyncOutcome, CalendarTargetOutcome,
                            };
                            for target in &outcome.targets {
                                if let CalendarTargetOutcome::Denied { code }
                                | CalendarTargetOutcome::Error { code } = &target.outcome
                                {
                                    tracing::warn!(
                                        code = code.as_str(),
                                        "selected calendar read incomplete"
                                    );
                                }
                            }
                            let disposition = if matches!(
                                outcome.outcome,
                                AccountSyncOutcome::Available | AccountSyncOutcome::NoSelection
                            ) {
                                SyncDisposition::Clear
                            } else {
                                let mut saw_failure = false;
                                let mut all_failures_permanent = true;
                                for target in &outcome.targets {
                                    if !matches!(
                                        target.outcome,
                                        CalendarTargetOutcome::Available { .. }
                                    ) {
                                        saw_failure = true;
                                        if !is_permanent_denial_target_outcome(&target.outcome) {
                                            all_failures_permanent = false;
                                            break;
                                        }
                                    }
                                }
                                if all_failures_permanent
                                    && (saw_failure
                                        || outcome.outcome == AccountSyncOutcome::Denied)
                                {
                                    SyncDisposition::DailyWait {
                                        generation: outcome.generation,
                                        selection_generation: outcome.selection_generation,
                                    }
                                } else {
                                    SyncDisposition::Exponential {
                                        generation: outcome.generation,
                                        selection_generation: outcome.selection_generation,
                                    }
                                }
                            };
                            (SyncRow::Account(outcome), disposition)
                        })
                        .map_err(broscribe_integrations::CalendarSyncFailure::from),
                };
                let disposition = match result {
                    Ok((row, disposition)) => {
                        if report_requested {
                            results.push(row);
                        }
                        disposition
                    }
                    Err(failure) => {
                        let error = failure.error;
                        if report_requested {
                            results.push(match &context {
                                SyncContext::Account(account) => {
                                    SyncRow::account_failed(account.clone(), &error)
                                }
                                SyncContext::Provider(id) => SyncRow::provider_failed(*id, &error),
                            });
                        }
                        tracing::warn!(code = error.code(), "calendar sync failed");
                        let disposition = if matches!(
                            error,
                            broscribe_integrations::IntegrationError::Superseded(_)
                        ) {
                            SyncDisposition::Clear
                        } else if !id.is_native_calendar() && is_permanent_denial_sync_error(&error)
                        {
                            // A Google account-wide denial bumps `selection_generation` inside its
                            // denial transaction. Use the stamp committed by that transaction
                            // directly (never a later mutable state read) so a concurrent
                            // reselection always invalidates the old selection's denial cooldown.
                            let (gen_val, sel_gen) = failure
                                .denial_stamp
                                .map(|stamp| (stamp.generation, stamp.selection_generation))
                                .unwrap_or((generation, selection_generation));
                            SyncDisposition::DailyWait {
                                generation: gen_val,
                                selection_generation: sel_gen,
                            }
                        } else {
                            SyncDisposition::Exponential {
                                generation,
                                selection_generation,
                            }
                        };
                        if selected.is_some() && id != IntegrationId::MicrosoftGraph {
                            requested_provider_error = Some(public_error(error));
                        }
                        disposition
                    }
                };
                match disposition {
                    SyncDisposition::Clear => {
                        lock(&loaded.sync_failures).remove(&context);
                    }
                    SyncDisposition::Exponential {
                        generation,
                        selection_generation,
                    } => {
                        let mut failures = lock(&loaded.sync_failures);
                        match failures.get_mut(&context) {
                            Some(failure)
                                if !failure.daily_only
                                    && failure.generation == generation
                                    && failure.selection_generation == selection_generation =>
                            {
                                failure.last_sync_attempt = now;
                                failure.failures = failure.failures.saturating_add(1);
                            }
                            _ => {
                                failures.insert(
                                    context,
                                    SyncFailure {
                                        generation,
                                        selection_generation,
                                        last_sync_attempt: now,
                                        failures: 1,
                                        daily_only: false,
                                    },
                                );
                            }
                        }
                    }
                    SyncDisposition::DailyWait {
                        generation,
                        selection_generation,
                    } => {
                        lock(&loaded.sync_failures).insert(
                            context,
                            SyncFailure {
                                generation,
                                selection_generation,
                                last_sync_attempt: now,
                                failures: 1,
                                daily_only: true,
                            },
                        );
                    }
                }
            }
        }
        requested_provider_error.map_or(Ok(results), Err)
    }

    fn native_calendar(
        &self,
        provider: CalendarProvider,
        action: SystemCalendarAction,
    ) -> Result<IntegrationStatus, IpcError> {
        self.native_service()?
            .native_calendar(provider, action)
            .map_err(public_error)
    }

    fn native_generation(&self, provider: CalendarProvider) -> Result<Option<u64>, IpcError> {
        self.native_service()?
            .native_generation(provider)
            .map_err(public_error)
    }

    fn calendar_generation(&self, id: IntegrationId) -> Result<Option<u64>, IpcError> {
        // The service itself refuses Google (`google_stamp_required`) and Microsoft
        // (`account_required`): their authority is never a single scalar.
        self.native_service()?
            .calendar_generation(id)
            .map_err(public_error)
    }
    fn google_authority(&self) -> Result<Option<GoogleCalendarStamp>, IpcError> {
        // Without a loaded configuration the configured client is unknown: nothing remote
        // is published.
        let Some(service) = self.service() else {
            return Ok(None);
        };
        service.google_authority().map_err(public_error)
    }
    fn remote_authority(&self, account: &AccountRef) -> Result<Option<AccountAuthority>, IpcError> {
        let Some(service) = self.service() else {
            return Ok(None);
        };
        let authority = service.account_authority(account).map_err(public_error)?;
        if authority
            .as_ref()
            .is_some_and(|live| live.account != *account)
        {
            return Err(IpcError::new(
                "calendar_provenance_unverified",
                "calendar authority belongs to another account",
            ));
        }
        Ok(authority)
    }
    fn list_accounts(&self) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
        let Some(service) = self.service() else {
            return Ok(Vec::new());
        };
        service.list_accounts().map_err(public_error)
    }

    fn calendar_accounts(&self) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
        let Some(service) = self.service() else {
            return Ok(Vec::new());
        };
        service.calendar_accounts().map_err(public_error)
    }

    /// Each active account's cached events, as `cached_account_calendar` publishes them:
    /// filtered by the account's live authority and fenced by a second authority read after
    /// the file read, so one pass reads each account's authority exactly where it is
    /// checked. Generation, selection and route are rechecked again before publication.
    fn remote_calendar_events(&self) -> Result<CalendarRead, IpcError> {
        let Some(service) = self.service() else {
            return Ok(CalendarRead {
                incomplete: true,
                ..Default::default()
            });
        };
        let mut read = CalendarRead::default();
        let accounts = match service.calendar_accounts() {
            Ok(accounts) => accounts,
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    "account calendar authority unavailable"
                );
                read.incomplete = true;
                return Ok(read);
            }
        };
        for account in accounts {
            if account.status != broscribe_integrations::AccountStatus::Active
                || account.access_error.as_deref() == Some("conditional_access_blocked")
            {
                continue;
            }
            match service.cached_account_calendar(&account.account) {
                Ok(cache) => read.cache.events.extend(cache.events),
                Err(error) => {
                    tracing::warn!(code = error.code(), "account calendar snapshot unavailable");
                    read.incomplete = true;
                }
            }
        }
        Ok(read)
    }
}

/// The failure's stable code and sanitized message ([`PublicError`]): never raw provider
/// text, tokens or local paths.
fn public_error(error: broscribe_integrations::IntegrationError) -> IpcError {
    let PublicError { code, message } = error.public();
    IpcError::new(code, message)
}

impl Daemon {
    pub fn set_integrations(&self, maintenance: Arc<dyn IntegrationMaintenance>) {
        *lock(&self.shared.integrations) = Some(maintenance);
    }
}

pub(crate) async fn run(shared: Arc<Shared>) {
    loop {
        let s = shared.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let service = lock(&s.integrations).clone();
            let result = service
                .map(|service| {
                    // A failed sync never stops token refreshes.
                    if let Err(error) = service.sync(None, false) {
                        tracing::warn!(code = error.code, "calendar sync failed");
                    }
                    service.keep_alive()
                })
                .transpose();
            s.reconcile_integration_prompts();
            match result {
                Ok(Some(notifications)) => {
                    for notification in notifications {
                        s.notify(notification);
                    }
                    Ok(())
                }
                Ok(None) => Ok(()),
                Err(error) => Err(error),
            }
        })
        .await;
        // The live calendar authority query stays off the async runtime and
        // only matters while a recording session is active.
        if shared.is_recording() {
            let s = shared.clone();
            match tokio::task::spawn_blocking(move || snapshot_calendar(&s)).await {
                Ok(Err(error)) => {
                    tracing::warn!(code = error.code, "caching recording calendar prior")
                }
                Err(error) => tracing::warn!(%error, "caching recording calendar prior"),
                Ok(Ok(())) => {}
            }
        }
        if let Ok(Err(error)) = outcome {
            tracing::warn!(code = error.code, "integration maintenance failed");
        }
        tokio::select! {
            () = shared.shutdown.wait() => return,
            () = shared.integration_kick.notified() => {},
            // Background keep-alive sends at most one quiet daily refresh; API calls refresh within 5 minutes of expiry.
            () = tokio::time::sleep(shared.cfg.integrations_every) => {},
        }
    }
}

/// Snapshot cached, signed-in accounts into the durable session. No network;
/// worker jobs consume this private copy even after a helper restart. A read that
/// outlives its recording, or ends after a newer one, is dropped. Blocking.
pub(crate) fn snapshot_calendar(shared: &Shared) -> Result<(), IpcError> {
    let Some((session_id, read)) = lock(&shared.session).as_mut().map(|a| {
        a.calendar_reads += 1;
        (a.handle.session_id().to_owned(), a.calendar_reads)
    }) else {
        return Ok(());
    };
    // Asked before taking the session lock: a slow permission check never holds capture.
    let service = lock(&shared.integrations).clone();
    let live = service.as_deref().map(live_calendars).unwrap_or_default();
    let remote = service
        .map(|service| service.remote_calendar_events())
        .transpose()
        .unwrap_or_else(|error| {
            tracing::warn!(code = error.code, "remote calendar snapshot unavailable");
            None
        })
        .unwrap_or_default();
    let invitees = crate::daemon::config_or_default_shared(&shared.cfg.data_dir)
        .calendar
        .invitees_for_suggestions();
    let mut session = lock(&shared.session);
    let Some(active) = session
        .as_mut()
        .filter(|a| a.handle.session_id() == session_id && a.calendar_applied < read)
    else {
        return Ok(());
    };
    active.calendar_applied = read;
    let now = chrono::Utc::now();
    let write_result = write_session_calendar(
        &shared.cfg.data_dir,
        &shared.cfg.journal_root().join(&session_id),
        now,
        &live,
        remote.cache.events,
        &mut active.calendar_mark,
    );
    let start = active.started_at.with_timezone(&chrono::Utc);
    let matched =
        write_result.map(|cache| matching_event(cache, start, now, active.app.as_deref()));
    let event = matched.as_ref().ok().and_then(Option::as_ref);
    let title = event
        .and_then(|event| event.title.as_deref())
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .map(str::to_owned);
    let mut publish = active.calendar_title != title;
    active.calendar_title = title;
    // Invitees off: clear the live expected roster even if the journal copy
    // failed to write, while still attempting the snapshot for titles/hotwords.
    if !invitees {
        if !active.expected_roster.is_empty() {
            active.expected_roster.clear();
            publish = true;
        }
    } else if matched.is_ok() {
        let expected = event.map(expected_roster).unwrap_or_default();
        if active.expected_roster != expected {
            active.expected_roster = expected;
            publish = true;
        }
    }
    drop(session);
    if publish {
        shared.publish_state();
    }
    matched.map(|_| ())
}

/// The one calendar event a recording running from `start` to `now` matches.
/// Only the overlap looks ahead, to the first 15 minutes: so far it favours a
/// meeting that is just ending over the one about to start.
fn matching_event(
    mut cache: broscribe_integrations::CalendarCache,
    start: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
    app: Option<&str>,
) -> Option<broscribe_integrations::CalendarEvent> {
    let quarter = chrono::TimeDelta::minutes(15);
    cache.events.retain(|event| event.start <= now + quarter);
    let events = cache
        .match_recording(start, now.max(start + quarter), None, app)
        .ok()??;
    events.first().map(|event| (*event).clone())
}

/// The invitees of the event a recording matches, as the recording window
/// lists them: expected names, never confirmations.
fn expected_roster(
    event: &broscribe_integrations::CalendarEvent,
) -> Vec<broscribe_readers::RosterMember> {
    event
        .attendees
        .iter()
        .filter_map(|attendee| {
            let email = attendee
                .email
                .as_deref()
                .map(str::trim)
                .filter(|e| !e.is_empty());
            let name = attendee
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .or(email)?;
            Some(broscribe_readers::RosterMember {
                name: name.to_owned(),
                email: email.map(str::to_owned),
                is_self: attendee.is_self,
            })
        })
        .collect()
}

/// The authorities under which the provider-wide calendar caches may enter a session
/// snapshot. Native providers carry their scalar opt-in generation; Google carries its
/// account AND calendar-selection generations, never one standing in for the other.
#[derive(Debug, Default, PartialEq, Eq)]
struct LiveCalendars {
    native: BTreeMap<IntegrationId, u64>,
    google: Option<GoogleCalendarStamp>,
    incomplete: bool,
}

/// Each provider's publishable authority; one the maintenance cannot vouch for (no live
/// native authority, signed out, or not signed in with the configured client) is absent
/// and its events are left out. Providers are asked independently: one failing never
/// removes another's events.
fn live_calendars(service: &dyn IntegrationMaintenance) -> LiveCalendars {
    let mut incomplete = false;
    let unavailable = |integration: IntegrationId, error: &IpcError, incomplete: &mut bool| {
        *incomplete = true;
        tracing::warn!(
            code = error.code,
            integration = integration.as_str(),
            "calendar authority unavailable; leaving its events out"
        )
    };
    let native = provider_contexts()
        .filter(|id| id.is_native_calendar())
        .filter_map(|id| {
            service
                .calendar_generation(id)
                .inspect_err(|error| unavailable(id, error, &mut incomplete))
                .ok()
                .flatten()
                .map(|generation| (id, generation))
        })
        .collect();
    let google = service
        .google_authority()
        .inspect_err(|error| unavailable(IntegrationId::Google, error, &mut incomplete))
        .ok()
        .flatten();
    LiveCalendars {
        native,
        google,
        incomplete,
    }
}

/// Merges the publishable accounts' calendar caches into `<session>/calendar.json`. Every
/// provider enters only under its own live authority and only while its `state.json` is
/// still at that authority: a native provider at its generation, Google at both its account
/// and calendar-selection generations. Its events must also carry that provider and stamp
/// (native `account_generation`, Google `google`), so legacy scalar-stamped, unstamped,
/// older-account or older-selection priors fail closed. A disconnect, revocation, client
/// change, reselection or unknown authority leaves that provider out instead of trusting
/// `state.json`, without touching the others.
fn write_session_calendar(
    data_dir: &std::path::Path,
    session_dir: &std::path::Path,
    now: chrono::DateTime<chrono::Utc>,
    live: &LiveCalendars,
    remote: Vec<broscribe_integrations::CalendarEvent>,
    expected: &mut Option<broscribe_core::ledger::Mark>,
) -> Result<broscribe_integrations::CalendarCache, IpcError> {
    let (providers, _) = cached_provider_calendars(data_dir, live);
    let mut cache = CalendarCache { events: remote };
    cache.events.extend(providers.cache.events);
    cache.prune(now);
    // Every pass recomputes the admitted events from the live authorities above; only a
    // changed result is written (each write syncs the file and its directory).
    let path = session_dir.join("calendar.json");
    let bytes = broscribe_core::fsutil::json_bytes(&path, &cache).map_err(IpcError::from)?;
    let next = broscribe_core::ledger::full_bytes_mark(&bytes);
    if expected.as_ref() == Some(&next) && next.matches_file(&path).unwrap_or(false) {
        return Ok(cache);
    }
    // Attendee names and e-mails: never readable by other users (mode 0600).
    broscribe_core::fsutil::create_dir_durable(session_dir).map_err(IpcError::from)?;
    let mark =
        broscribe_core::cleanup::write_journal_metadata_checked(&path, &cache, expected.as_ref())
            .map_err(IpcError::from)?;
    *expected = Some(mark);
    Ok(cache)
}

/// The helper reads only the existing calendar caches and checks their current
/// authority. No sync, network request, or new permission request. The agenda, saved
/// choices, detection and reminders all read here, so a meeting in two sources is one
/// meeting for each of them.
pub(crate) fn cached_calendars(
    shared: &Shared,
    include_sources: bool,
) -> Result<(CalendarRead, Vec<CalendarCacheSource>), IpcError> {
    let Some(service) = lock(&shared.integrations).clone() else {
        return Ok(Default::default());
    };
    let live = live_calendars(service.as_ref());
    let (mut read, mut sources) = cached_provider_calendars(&shared.cfg.data_dir, &live);
    let mut remote = service.remote_calendar_events()?;
    if include_sources {
        let mut authorities = BTreeMap::new();
        match service.calendar_accounts() {
            Ok(accounts) => {
                for account in accounts {
                    let authority = match service.remote_authority(&account.account) {
                        Ok(authority) => authority,
                        Err(error) => {
                            tracing::warn!(
                                code = error.code,
                                "account calendar authority unavailable"
                            );
                            remote.incomplete = true;
                            continue;
                        }
                    };
                    if let Some(authority) = authority {
                        if authority.generation == account.generation
                            && authority.selection_generation == account.selection_generation
                        {
                            // Account last_sync includes unsuccessful attempts. Report the oldest
                            // successful route read only when every selected route has a timestamp.
                            let last_synced_at = account
                                .selected_calendars
                                .iter()
                                .map(|target| {
                                    account
                                        .route_reads
                                        .iter()
                                        .find(|read| &read.target == target)?
                                        .last_success
                                })
                                .collect::<Option<Vec<_>>>()
                                .and_then(|times| times.into_iter().min());
                            authorities.insert(account.account.clone(), authority);
                            sources.push(CalendarCacheSource {
                                integration: broscribe_integrations::integration_id(
                                    account.account.integration,
                                ),
                                account: Some(account.account),
                                calendar_status: account.calendar,
                                last_synced_at,
                            });
                        } else if !authority.selected_calendars.is_empty() {
                            remote.incomplete = true;
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(code = error.code, "account calendar authority unavailable");
                remote.incomplete = true;
            }
        }
        // Events and freshness must describe the same authorization. A change
        // between the two reads leaves that account's earlier copy out and marks the
        // read incomplete whenever a still-readable route's selection advanced.
        remote.cache.events.retain(|event| {
            event.remote.as_ref().is_some_and(|stamp| {
                authorities.get(&stamp.account).is_some_and(|authority| {
                    if authority.generation == stamp.generation
                        && stamp.selection_generation < authority.selection_generation
                        && !authority.selected_calendars.is_empty()
                    {
                        remote.incomplete = true;
                        return false;
                    }
                    authority.generation == stamp.generation
                        && authority.selection_generation == stamp.selection_generation
                        && authority.selected_calendars.contains(&stamp.target)
                })
            })
        });
    }
    read.cache.events.extend(remote.cache.events);
    read.incomplete |= remote.incomplete;
    (read.copies, read.series) = read.cache.join_sources();
    Ok((read, sources))
}

fn cached_provider_calendars(
    data_dir: &std::path::Path,
    live: &LiveCalendars,
) -> (CalendarRead, Vec<CalendarCacheSource>) {
    let mut read = CalendarRead {
        incomplete: live.incomplete,
        ..Default::default()
    };
    let mut sources = Vec::new();
    for id in provider_contexts() {
        let google = id == IntegrationId::Google;
        let (generation, selection_generation) = if google {
            let Some(stamp) = live.google else {
                continue;
            };
            (stamp.generation, Some(stamp.selection_generation))
        } else {
            let Some(generation) = live.native.get(&id).copied() else {
                continue;
            };
            (generation, None)
        };
        let dir = broscribe_integrations::account_dir(data_dir, id);
        let (state, account) = match read_provider_calendar(&dir, generation, selection_generation)
        {
            Ok(ProviderCalendarRead::Ready(state, account)) => (state, account),
            Ok(ProviderCalendarRead::Absent) => continue,
            Ok(ProviderCalendarRead::ChangedMidRead) => {
                read.incomplete = true;
                continue;
            }
            Err(error) => {
                tracing::warn!(
                    code = error.code(),
                    integration = id.as_str(),
                    "provider calendar snapshot unavailable"
                );
                read.incomplete = true;
                continue;
            }
        };
        sources.push(CalendarCacheSource {
            integration: id,
            account: None,
            calendar_status: state.capabilities.calendar,
            last_synced_at: state
                .last_sync
                .filter(|_| account.is_some() && !state.native_calendar_ids.is_empty()),
        });
        if google && !state.native_calendar_ids.is_empty() {
            // Between an early Google calendar-withdrawal save and the rewritten cache
            // (or after a failed cache rename / copy removal), still-selected calendars
            // have no current copy; mark incomplete so sibling Don't record choices stay guarded.
            let pending_rewrite = state.last_sync.is_none()
                && matches!(
                    state.capabilities.calendar,
                    broscribe_integrations::Capability::Available
                        | broscribe_integrations::Capability::Error
                );
            let stale_copy = live.google.is_some_and(|live_stamp| {
                account.as_ref().is_some_and(|cache| {
                    cache.events.iter().any(|event| {
                        event.integration == id
                            && event.google.is_some_and(|stamp| {
                                stamp.generation == live_stamp.generation
                                    && stamp.selection_generation < live_stamp.selection_generation
                            })
                    })
                })
            });
            if pending_rewrite || stale_copy {
                read.incomplete = true;
            }
        }
        if let Some(account) = account {
            read.cache
                .events
                .extend(account.events.into_iter().filter(|event| {
                    event.integration == id
                        && if google {
                            event.google == live.google
                        } else {
                            event.account_generation == Some(generation)
                        }
                }));
        }
    }
    (read, sources)
}

enum ProviderCalendarRead {
    Absent,
    ChangedMidRead,
    Ready(Box<AccountState>, Option<CalendarCache>),
}

fn read_provider_calendar(
    dir: &std::path::Path,
    generation: u64,
    selection_generation: Option<u64>,
) -> broscribe_core::Result<ProviderCalendarRead> {
    read_provider_calendar_with(dir, generation, selection_generation, || {})
}

fn read_provider_calendar_with(
    dir: &std::path::Path,
    generation: u64,
    selection_generation: Option<u64>,
    before_cache: impl FnOnce(),
) -> broscribe_core::Result<ProviderCalendarRead> {
    use broscribe_core::{Error, fsutil::read_json};

    let authorized = |state: &AccountState| {
        state.status == AccountStatus::Active
            && state.generation == generation
            && selection_generation.is_none_or(|selection| state.selection_generation == selection)
    };
    let mismatch = |state: &AccountState| {
        if state.status == AccountStatus::Active && !state.native_calendar_ids.is_empty() {
            ProviderCalendarRead::ChangedMidRead
        } else {
            ProviderCalendarRead::Absent
        }
    };
    let state_path = dir.join("state.json");
    let state = match read_json(&state_path) {
        Ok(state) => state,
        Err(Error::NotFound(_)) => return Ok(ProviderCalendarRead::Absent),
        Err(error) => return Err(error),
    };
    if !authorized(&state) {
        return Ok(mismatch(&state));
    }
    before_cache();
    let cache = match read_json(&dir.join("calendar.json")) {
        Ok(cache) => Some(cache),
        Err(Error::NotFound(_)) => None,
        Err(error) => return Err(error),
    };
    // A sign-out, selection change (including withdrawal + mixed-cache removal), or
    // disappearing state file may happen between the first state check and reading/missing
    // `calendar.json`: always recheck and propagate any second-read error (including NotFound)
    // so an unverifiable active source marks `incomplete = true` rather than `Absent`.
    let after: AccountState = read_json(&state_path)?;
    if !authorized(&after) {
        return Ok(mismatch(&after));
    }
    Ok(ProviderCalendarRead::Ready(Box::new(state), cache))
}

#[cfg(test)]
mod tests {
    use super::*;
    // These fixtures model only the provider-wide Google/native contexts.
    macro_rules! no_remote_accounts {
        () => {
            fn list_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>> {
                Ok(Vec::new())
            }
            fn calendar_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>> {
                Ok(Vec::new())
            }
            fn keep_account_alive(&self, _: &AccountRef) -> broscribe_integrations::Result<()> {
                panic!("no remote accounts in this fixture")
            }
            fn sync_account(
                &self,
                _: &AccountRef,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync> {
                panic!("no remote accounts in this fixture")
            }
            fn account_authority(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<Option<AccountAuthority>> {
                panic!("no remote accounts in this fixture")
            }
            fn cached_account_calendar(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache> {
                panic!("no remote accounts in this fixture")
            }
        };
    }
    macro_rules! no_native_calendar {
        () => {
            fn native_calendar(
                &self,
                _: CalendarProvider,
                _: SystemCalendarAction,
            ) -> broscribe_integrations::Result<IntegrationStatus> {
                no_system_calendar()
            }
            fn native_generation(
                &self,
                _: CalendarProvider,
            ) -> broscribe_integrations::Result<Option<u64>> {
                no_system_calendar()
            }
            fn calendar_generation(
                &self,
                _: IntegrationId,
            ) -> broscribe_integrations::Result<Option<u64>> {
                no_system_calendar()
            }
        };
    }
    fn no_system_calendar<T>() -> broscribe_integrations::Result<T> {
        Err(broscribe_integrations::IntegrationError::Service(
            "synthetic accounts have no system calendar".into(),
        ))
    }
    #[test]
    fn reloads_configuration_with_fake_credentials_and_no_sign_in() {
        let tmp = tempfile::tempdir().unwrap();
        let secrets = Arc::new(broscribe_platform::fakes::FakeSecretStore::default());
        let browser = Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default());
        let service =
            AccountMaintenance::new(tmp.path().to_path_buf(), secrets.clone(), browser.clone());
        std::fs::write(
            tmp.path().join("config.toml"),
            "[integration.google]\nclient_id=\"synthetic-client\"\n",
        )
        .unwrap();
        service.reload().unwrap();
        assert!(service.keep_alive().unwrap().is_empty());
        assert!(browser.opened.lock().unwrap().is_empty());
        assert!(secrets.secrets.lock().unwrap().is_empty());
        // IN10: a malformed `[integration.google]` table disables Google only;
        // reload succeeds, so the other integrations and native calendars stay
        // served instead of the whole service going away.
        std::fs::write(
            tmp.path().join("config.toml"),
            "[integration.google]\nclient_id=123\n[integration.microsoft-graph]\nclient_id=\"synthetic-client\"\n",
        )
        .unwrap();
        service.reload().unwrap();
        assert!(service.service().is_some());
        assert!(service.keep_alive().unwrap().is_empty());
        assert!(browser.opened.lock().unwrap().is_empty());
        // A document that is not TOML at all still fails the reload.
        std::fs::write(tmp.path().join("config.toml"), "[integration.google\n").unwrap();
        assert!(service.reload().is_err());
    }

    struct FakeAccounts {
        google: Mutex<broscribe_integrations::AccountState>,
        syncs: std::sync::atomic::AtomicUsize,
        keeps: std::sync::atomic::AtomicUsize,
        /// The service's live Google pair, or a transient failure answering it.
        google_authority: Mutex<Option<GoogleCalendarStamp>>,
        google_authority_fails: std::sync::atomic::AtomicBool,
    }
    impl AccountService for FakeAccounts {
        no_remote_accounts!();
        fn keep_alive(&self, id: IntegrationId) -> broscribe_integrations::Result<()> {
            if id == IntegrationId::Google {
                self.keeps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(())
        }
        fn state(
            &self,
            id: IntegrationId,
        ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
            Ok(if id == IntegrationId::Google {
                lock(&self.google).clone()
            } else {
                Default::default()
            })
        }
        fn sync_calendar(
            &self,
            id: IntegrationId,
            from: chrono::DateTime<chrono::Utc>,
            to: chrono::DateTime<chrono::Utc>,
        ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure> {
            assert_eq!(id, IntegrationId::Google);
            assert_eq!(to - from, chrono::Duration::days(31));
            lock(&self.google).last_sync = Some(from + chrono::Duration::days(1));
            self.syncs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(0)
        }
        fn native_calendar(
            &self,
            _: CalendarProvider,
            _: SystemCalendarAction,
        ) -> broscribe_integrations::Result<IntegrationStatus> {
            no_system_calendar()
        }
        fn native_generation(
            &self,
            _: CalendarProvider,
        ) -> broscribe_integrations::Result<Option<u64>> {
            no_system_calendar()
        }
        fn calendar_generation(
            &self,
            id: IntegrationId,
        ) -> broscribe_integrations::Result<Option<u64>> {
            assert!(
                id.is_native_calendar(),
                "Google authority is never asked as a scalar generation"
            );
            Ok(None)
        }
        fn google_authority(&self) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
            if self
                .google_authority_fails
                .load(std::sync::atomic::Ordering::SeqCst)
            {
                return Err(broscribe_integrations::IntegrationError::Transient(
                    "synthetic busy account lock".into(),
                ));
            }
            Ok(*lock(&self.google_authority))
        }
    }
    struct Engine;
    impl broscribe_ipc::CaptureEngine for Engine {
        fn start(
            &self,
            _: broscribe_ipc::SessionConfig,
            _: broscribe_ipc::CaptureOutputs,
        ) -> broscribe_core::Result<Box<dyn broscribe_ipc::SessionHandle>> {
            Err(broscribe_core::Error::Unsupported(
                "synthetic scheduler has no capture devices".into(),
            ))
        }
        fn recover_orphans(
            &self,
            _: &std::path::Path,
            _: &std::path::Path,
        ) -> broscribe_core::Result<broscribe_ipc::OrphanRecovery> {
            Ok(broscribe_ipc::OrphanRecovery::default())
        }
    }

    #[tokio::test]
    async fn record_calendar_scheduler_syncs_every_quarter_hour_but_not_signed_out_accounts() {
        use std::sync::atomic::Ordering;
        let tmp = tempfile::tempdir().unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-14T12:00:00Z")
            .unwrap()
            .to_utc();
        let clock = Arc::new(Mutex::new(now));
        let accounts = Arc::new(FakeAccounts {
            google: Mutex::new(broscribe_integrations::AccountState {
                status: broscribe_integrations::AccountStatus::Active,
                ..Default::default()
            }),
            syncs: Default::default(),
            keeps: Default::default(),
            google_authority: Default::default(),
            google_authority_fails: Default::default(),
        });
        let mut maintenance = AccountMaintenance::new(
            tmp.path().join("data"),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(accounts.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });
        let maintenance = Arc::new(maintenance);
        let mut cfg = crate::DaemonConfig::new(
            tmp.path().join("library"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            crate::WorkerCommand::new("/bin/false"),
        );
        cfg.integrations_every = std::time::Duration::from_millis(10);
        let daemon = Daemon::new(
            cfg,
            Arc::new(Engine),
            Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                std::process::id(),
            )),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        daemon.set_integrations(maintenance.clone());
        let task = tokio::spawn(run(daemon.shared.clone()));
        let await_polls = |target| {
            let accounts = accounts.clone();
            async move {
                tokio::time::timeout(std::time::Duration::from_secs(2), async {
                    while accounts.keeps.load(Ordering::SeqCst) < target {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                })
                .await
                .unwrap();
            }
        };
        await_polls(2).await;
        assert_eq!(accounts.syncs.load(Ordering::SeqCst), 1);
        *lock(&clock) = now + chrono::Duration::minutes(14);
        await_polls(accounts.keeps.load(Ordering::SeqCst) + 2).await;
        assert_eq!(accounts.syncs.load(Ordering::SeqCst), 1);
        *lock(&clock) = now + chrono::Duration::minutes(15);
        await_polls(accounts.keeps.load(Ordering::SeqCst) + 2).await;
        assert_eq!(accounts.syncs.load(Ordering::SeqCst), 2);
        lock(&accounts.google).status = broscribe_integrations::AccountStatus::SignedOut;
        *lock(&clock) = now + chrono::Duration::days(3);
        await_polls(accounts.keeps.load(Ordering::SeqCst) + 2).await;
        assert_eq!(accounts.syncs.load(Ordering::SeqCst), 2);
        daemon.trigger_shutdown();
        task.await.unwrap();
        lock(&accounts.google).status = broscribe_integrations::AccountStatus::Active;
        maintenance.sync(Some("google"), true).unwrap();
        assert_eq!(accounts.syncs.load(Ordering::SeqCst), 3);
    }

    /// A Google account without a selected calendar is left alone by the minute pass, not
    /// by a request, and is read by the first pass after a calendar is selected.
    #[test]
    fn google_without_a_selected_calendar_is_not_synced_every_minute() {
        use broscribe_integrations::{AccountStatus, Capabilities, Capability};
        let accounts = Arc::new(FakeAccounts {
            google: Mutex::new(broscribe_integrations::AccountState {
                status: AccountStatus::Active,
                capabilities: Capabilities {
                    calendar: Capability::NotRequested,
                    ..Default::default()
                },
                ..Default::default()
            }),
            syncs: Default::default(),
            keeps: Default::default(),
            google_authority: Default::default(),
            google_authority_fails: Default::default(),
        });
        let tmp = tempfile::tempdir().unwrap();
        let maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(accounts.clone());
        let syncs = |force| {
            maintenance.sync(None, force).unwrap();
            accounts.syncs.load(std::sync::atomic::Ordering::SeqCst)
        };
        assert_eq!(syncs(false), 0);
        assert_eq!(syncs(true), 1);
        // What `configure_google_calendars` saves for a new selection.
        {
            let mut google = lock(&accounts.google);
            google.native_calendar_ids = vec!["synthetic-work".into()];
            google.capabilities.calendar = Capability::Unknown;
            google.last_sync = None;
        }
        assert_eq!(syncs(false), 2);
    }

    /// A recording snapshot's Google authority is the service's live account and
    /// calendar-selection pair through `google_authority`, never a scalar generation;
    /// without a loaded configuration or with an unavailable answer only Google is left out.
    #[test]
    fn record_snapshot_authority_asks_google_for_its_live_pair_only() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts = Arc::new(FakeAccounts {
            google: Mutex::new(broscribe_integrations::AccountState {
                status: broscribe_integrations::AccountStatus::Active,
                ..Default::default()
            }),
            syncs: Default::default(),
            keeps: Default::default(),
            google_authority: Default::default(),
            google_authority_fails: Default::default(),
        });
        let maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        assert_eq!(maintenance.google_authority().unwrap(), None);
        assert_eq!(live_calendars(&maintenance).google, None);
        maintenance.install(accounts.clone());
        assert_eq!(live_calendars(&maintenance), LiveCalendars::default());
        let live = GoogleCalendarStamp {
            generation: 4,
            selection_generation: 9,
        };
        *lock(&accounts.google_authority) = Some(live);
        assert_eq!(maintenance.google_authority().unwrap(), Some(live));
        assert_eq!(
            live_calendars(&maintenance),
            LiveCalendars {
                native: BTreeMap::new(),
                google: Some(live),
                incomplete: false,
            }
        );
        accounts
            .google_authority_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(
            maintenance.google_authority().unwrap_err().code,
            "transient"
        );
        assert_eq!(
            live_calendars(&maintenance),
            LiveCalendars {
                incomplete: true,
                ..Default::default()
            }
        );
        // A configuration-free service never answers Google with a scalar generation.
        *lock(&maintenance.loaded) = None;
        assert_eq!(
            maintenance
                .calendar_generation(IntegrationId::Google)
                .unwrap_err()
                .code,
            "google_stamp_required"
        );
    }

    struct FailingAccounts(
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicU64,
        std::sync::atomic::AtomicU64,
    );
    impl AccountService for FailingAccounts {
        no_remote_accounts!();
        fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
            Ok(())
        }
        fn state(
            &self,
            id: IntegrationId,
        ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
            Ok(broscribe_integrations::AccountState {
                status: if id == IntegrationId::Google {
                    broscribe_integrations::AccountStatus::Active
                } else {
                    broscribe_integrations::AccountStatus::SignedOut
                },
                generation: self.1.load(std::sync::atomic::Ordering::SeqCst),
                selection_generation: self.2.load(std::sync::atomic::Ordering::SeqCst),
                ..Default::default()
            })
        }
        fn sync_calendar(
            &self,
            _: IntegrationId,
            _: chrono::DateTime<chrono::Utc>,
            _: chrono::DateTime<chrono::Utc>,
        ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(
                broscribe_integrations::IntegrationError::Transient("synthetic outage".into())
                    .into(),
            )
        }
        no_native_calendar!();
        fn google_authority(&self) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
            panic!("sync maintenance never asks for the Google snapshot authority")
        }
    }

    #[test]
    fn record_calendar_sync_failures_back_off_exponentially_up_to_an_hour() {
        use std::sync::atomic::Ordering;
        let tmp = tempfile::tempdir().unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-11-14T12:00:00Z")
            .unwrap()
            .to_utc();
        let clock = Arc::new(Mutex::new(start));
        let accounts = Arc::new(FailingAccounts(
            Default::default(),
            Default::default(),
            Default::default(),
        ));
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(accounts.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });
        let at = |minutes: i64| {
            *lock(&clock) = start + chrono::Duration::minutes(minutes);
            maintenance.sync(None, false).unwrap();
            accounts.0.load(Ordering::SeqCst)
        };
        assert_eq!(at(0), 1);
        assert_eq!(at(1), 1, "one minute later is still backing off");
        assert_eq!(at(2), 2);
        assert_eq!(at(5), 2);
        assert_eq!(at(6), 3);
        // 8, 16, 32, then capped at 60 minutes between attempts.
        assert_eq!(at(14), 4);
        assert_eq!(at(30), 5);
        assert_eq!(at(62), 6);
        assert_eq!(at(121), 6);
        assert_eq!(at(122), 7);
        assert_eq!(at(181), 7);
        assert_eq!(at(182), 8);
        // A user-requested sync is never held back.
        assert!(maintenance.sync(Some("google"), true).is_err());
        assert_eq!(accounts.0.load(Ordering::SeqCst), 9);
    }

    #[test]
    fn record_calendar_sync_backoff_resets_on_re_sign_in_and_reload() {
        use std::sync::atomic::Ordering;
        let tmp = tempfile::tempdir().unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-11-14T12:00:00Z")
            .unwrap()
            .to_utc();
        let clock = Arc::new(Mutex::new(start));
        let accounts = Arc::new(FailingAccounts(
            Default::default(),
            1.into(),
            Default::default(),
        ));
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(accounts.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });
        let at = |minutes: i64| {
            *lock(&clock) = start + chrono::Duration::minutes(minutes);
            maintenance.sync(None, false).unwrap();
            accounts.0.load(Ordering::SeqCst)
        };
        assert_eq!(at(0), 1);
        assert_eq!(at(1), 1, "the first sign-in is backing off");
        // Signing in again (a new generation) retries at the next tick.
        accounts.1.store(2, Ordering::SeqCst);
        assert_eq!(at(1), 2);
        assert_eq!(at(2), 2, "the new sign-in's own failure backs off");
        // Reselecting Google calendars (a new selection fence under the same sign-in)
        // retries at the next tick too, then backs off on its own failure.
        accounts.2.store(1, Ordering::SeqCst);
        assert_eq!(at(2), 3);
        assert_eq!(at(3), 3, "the new selection's own failure backs off");
        // Reloading the configuration forgets every backoff.
        maintenance.reload().unwrap();
        let reloaded = lock(&maintenance.loaded).clone().unwrap();
        assert!(lock(&reloaded.sync_failures).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn record_session_calendar_snapshot_and_journal_are_private() {
        use broscribe_integrations::{AccountState, AccountStatus, CalendarCache, CalendarEvent};
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let now = chrono::Utc::now();
        let account = broscribe_integrations::account_dir(&data, IntegrationId::Google);
        std::fs::create_dir_all(&account).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &account.join("state.json"),
            &AccountState {
                status: AccountStatus::Active,
                generation: 2,
                selection_generation: 5,
                ..Default::default()
            },
        )
        .unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &account.join("calendar.json"),
            &CalendarCache {
                events: vec![CalendarEvent {
                    id: "synthetic".into(),
                    integration: IntegrationId::Google,
                    title: Some("Synthetic planning".into()),
                    start: now,
                    end: now + chrono::Duration::hours(1),
                    join_links: Vec::new(),
                    app: None,
                    attendees: vec![broscribe_integrations::Attendee {
                        name: Some("Casey Example".into()),
                        email: Some("casey@example.invalid".into()),
                        is_self: false,
                    }],
                    account_generation: None,
                    google: Some(GoogleCalendarStamp {
                        generation: 2,
                        selection_generation: 5,
                    }),
                    remote: None,
                    ical_uid: None,
                    series_id: None,
                    occurrence_id: None,
                }],
            },
        )
        .unwrap();
        let root = data.join("journal");
        // An older journal root left world-readable is tightened.
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let journal = broscribe_capture::journal::JournalWriter::create(
            &root,
            "synthetic-session",
            Default::default(),
            2.0,
            std::process::id(),
        )
        .unwrap();
        let live = LiveCalendars {
            native: BTreeMap::new(),
            google: Some(GoogleCalendarStamp {
                generation: 2,
                selection_generation: 5,
            }),
            incomplete: false,
        };
        let mut cal_mark = None;
        write_session_calendar(&data, journal.dir(), now, &live, Vec::new(), &mut cal_mark)
            .unwrap();
        let mode =
            |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let snapshot = journal.dir().join("calendar.json");
        assert_eq!(mode(&snapshot), 0o600);
        assert_eq!(mode(&root), 0o700);
        assert_eq!(mode(journal.dir()), 0o700);
        for track in ["mic", "system"] {
            assert_eq!(mode(&journal.dir().join(track)), 0o700);
        }
        let cache: CalendarCache = broscribe_core::fsutil::read_json(&snapshot).unwrap();
        assert_eq!(cache.events.len(), 1);
        let leftovers = std::fs::read_dir(journal.dir())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }

    /// Google's state cannot be read (e.g. its lock is busy); the others work.
    #[derive(Default)]
    struct OneBrokenAccount {
        synced: Mutex<Vec<IntegrationId>>,
        kept: Mutex<Vec<IntegrationId>>,
    }
    impl AccountService for OneBrokenAccount {
        no_remote_accounts!();
        fn keep_alive(&self, id: IntegrationId) -> broscribe_integrations::Result<()> {
            lock(&self.kept).push(id);
            Ok(())
        }
        fn state(
            &self,
            id: IntegrationId,
        ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
            if id == IntegrationId::Google {
                return Err(broscribe_integrations::IntegrationError::Transient(
                    "synthetic busy account lock".into(),
                ));
            }
            Ok(broscribe_integrations::AccountState {
                status: broscribe_integrations::AccountStatus::Active,
                ..Default::default()
            })
        }
        fn sync_calendar(
            &self,
            id: IntegrationId,
            _: chrono::DateTime<chrono::Utc>,
            _: chrono::DateTime<chrono::Utc>,
        ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure> {
            lock(&self.synced).push(id);
            Ok(0)
        }
        no_native_calendar!();
        fn google_authority(&self) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
            panic!("sync maintenance never asks for the Google snapshot authority")
        }
    }

    #[test]
    fn one_unreadable_account_neither_stops_other_syncs_nor_token_refreshes() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts = Arc::new(OneBrokenAccount::default());
        let maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(accounts.clone());
        maintenance.sync(None, false).unwrap();
        assert!(!lock(&accounts.synced).contains(&IntegrationId::Google));
        assert_eq!(*lock(&accounts.synced), vec![IntegrationId::SystemCalendar]);
        // An explicitly selected account still reports its own failure.
        assert!(maintenance.sync(Some("google"), true).is_err());
        maintenance.keep_alive().unwrap();
        assert_eq!(
            *lock(&accounts.kept),
            vec![IntegrationId::SystemCalendar, IntegrationId::Google]
        );
    }

    /// Maintenance whose calendar sync always fails.
    #[derive(Default)]
    struct SyncFails {
        keeps: std::sync::atomic::AtomicUsize,
        lists: std::sync::atomic::AtomicUsize,
    }
    impl IntegrationMaintenance for SyncFails {
        fn list_accounts(&self) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
            self.lists.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn calendar_accounts(
            &self,
        ) -> Result<Vec<broscribe_integrations::MicrosoftAccount>, IpcError> {
            Ok(Vec::new())
        }
        fn remote_authority(&self, _: &AccountRef) -> Result<Option<AccountAuthority>, IpcError> {
            Ok(None)
        }
        fn remote_calendar_events(&self) -> Result<CalendarRead, IpcError> {
            Ok(CalendarRead::default())
        }
        fn reload(&self) -> Result<(), IpcError> {
            Ok(())
        }
        fn keep_alive(&self) -> Result<Vec<NotificationRequest>, IpcError> {
            self.keeps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn sync(&self, _: Option<&str>, _: bool) -> Result<Vec<SyncRow>, IpcError> {
            Err(IpcError::new("transient", "synthetic sync failure"))
        }
        fn native_calendar(
            &self,
            _: CalendarProvider,
            _: SystemCalendarAction,
        ) -> Result<IntegrationStatus, IpcError> {
            Err(IpcError::new("not_configured", "synthetic maintenance"))
        }
        fn native_generation(&self, _: CalendarProvider) -> Result<Option<u64>, IpcError> {
            Err(IpcError::new("not_configured", "synthetic maintenance"))
        }
        fn calendar_generation(&self, _: IntegrationId) -> Result<Option<u64>, IpcError> {
            Err(IpcError::new("not_configured", "synthetic maintenance"))
        }
        fn google_authority(&self) -> Result<Option<GoogleCalendarStamp>, IpcError> {
            Err(IpcError::new("not_configured", "synthetic maintenance"))
        }
    }

    #[tokio::test]
    async fn scheduler_refreshes_tokens_even_when_calendar_sync_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = crate::DaemonConfig::new(
            tmp.path().join("library"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            crate::WorkerCommand::new("/bin/false"),
        );
        cfg.integrations_every = std::time::Duration::from_millis(10);
        let daemon = Daemon::new(
            cfg,
            Arc::new(Engine),
            Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                std::process::id(),
            )),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        let maintenance = Arc::new(SyncFails::default());
        daemon.set_integrations(maintenance.clone());
        let task = tokio::spawn(run(daemon.shared.clone()));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            while maintenance.keeps.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        daemon.trigger_shutdown();
        task.await.unwrap();
    }

    /// The minute pass reads the accounts for its sign-in prompts only while one waits.
    #[test]
    fn accounts_are_read_for_prompts_only_while_one_waits() {
        let tmp = tempfile::tempdir().unwrap();
        let accounts = Arc::new(remote_fixture(chrono::Utc::now()));
        let daemon = calendar_policy_daemon(tmp.path(), accounts, "ask");
        let maintenance = Arc::new(SyncFails::default());
        daemon.set_integrations(maintenance.clone());
        let lists = || {
            daemon.shared.reconcile_integration_prompts();
            maintenance.lists.load(std::sync::atomic::Ordering::SeqCst)
        };
        assert_eq!(lists(), 0);
        daemon
            .shared
            .notify(sign_in_notice(broscribe_integrations::ReauthNotification {
                integration: IntegrationId::MicrosoftGraph,
                account: Some(remote_ref('a')),
                message: "Synthetic".into(),
            }));
        assert_eq!(daemon.state().pending_notifications.len(), 1);
        // That account is gone: its prompt leaves with the first pass.
        assert_eq!(lists(), 1);
        assert!(daemon.state().pending_notifications.is_empty());
        assert_eq!(lists(), 1);
    }

    /// Native events enter the session snapshot only stamped with their provider's live
    /// generation; Google events only stamped with the live account AND calendar-selection
    /// pair while `state.json` is at both. Legacy scalar-stamped, unstamped, older-account
    /// and older-selection Google priors fail closed, and neither provider's stamp stands
    /// in for the other's.
    #[test]
    fn record_session_snapshot_admits_events_only_under_their_live_authority() {
        use broscribe_integrations::{AccountState, AccountStatus, CalendarCache, CalendarEvent};
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let now = chrono::Utc::now();
        let event = |id: &str, integration, account_generation, google| CalendarEvent {
            id: id.into(),
            integration,
            title: Some("Synthetic sync".into()),
            start: now,
            end: now + chrono::Duration::hours(1),
            join_links: Vec::new(),
            app: None,
            attendees: Vec::new(),
            account_generation,
            google,
            remote: None,
            ical_uid: None,
            series_id: None,
            occurrence_id: None,
        };
        let seed = |id: IntegrationId,
                    generation: u64,
                    selection_generation: u64,
                    events: Vec<CalendarEvent>| {
            let dir = broscribe_integrations::account_dir(&data, id);
            std::fs::create_dir_all(&dir).unwrap();
            broscribe_core::fsutil::write_json_atomic(
                &dir.join("state.json"),
                &AccountState {
                    generation,
                    selection_generation,
                    status: AccountStatus::Active,
                    ..Default::default()
                },
            )
            .unwrap();
            broscribe_core::fsutil::write_json_atomic(
                &dir.join("calendar.json"),
                &CalendarCache { events },
            )
            .unwrap();
        };
        let pair = |generation, selection_generation| GoogleCalendarStamp {
            generation,
            selection_generation,
        };
        let native = IntegrationId::SystemCalendar;
        let google = IntegrationId::Google;
        let current = pair(1, 5);
        seed(
            native,
            3,
            0,
            vec![
                event("live", native, Some(3), None),
                event("previous-selection", native, Some(2), None),
                event("unstamped", native, None, None),
                event("native-with-google-pair", native, None, Some(pair(3, 0))),
            ],
        );
        seed(
            google,
            current.generation,
            current.selection_generation,
            vec![
                event("google", google, None, Some(current)),
                event("google-unstamped", google, None, None),
                // A pre-pair prior stamped with the account generation only.
                event("google-legacy-scalar", google, Some(1), None),
                event("google-previous-selection", google, None, Some(pair(1, 4))),
                event("google-previous-account", google, None, Some(pair(0, 5))),
                event("native-in-google-cache", native, Some(3), None),
            ],
        );
        // A capture journal: its proofs name the capture in its manifest.
        let session = broscribe_capture::journal::JournalWriter::create(
            tmp.path(),
            "session",
            Default::default(),
            2.0,
            std::process::id(),
        )
        .unwrap()
        .dir()
        .to_owned();
        let mut cal_mark = None;
        let mut snapshot = |native_live: Option<u64>, google_live: Option<GoogleCalendarStamp>| {
            let live = LiveCalendars {
                native: native_live.map(|live| (native, live)).into_iter().collect(),
                google: google_live,
                incomplete: false,
            };
            write_session_calendar(&data, &session, now, &live, Vec::new(), &mut cal_mark).unwrap();
            let cache: CalendarCache =
                broscribe_core::fsutil::read_json(&session.join("calendar.json")).unwrap();
            cache.events.into_iter().map(|e| e.id).collect::<Vec<_>>()
        };
        assert_eq!(snapshot(Some(3), Some(current)), ["live", "google"]);
        // Revoked, disconnected or unknown authority: state.json alone never admits them.
        assert!(snapshot(None, None).is_empty());
        // A live generation the cached account no longer matches admits nothing either.
        assert_eq!(snapshot(Some(4), Some(current)), ["google"]);
        // Google reselected its calendars after this cache, or signed in again: the old
        // pair's priors stay out while native ones are untouched.
        assert_eq!(snapshot(Some(3), Some(pair(1, 6))), ["live"]);
        assert_eq!(snapshot(Some(3), Some(pair(2, 5))), ["live"]);
        // A live pair older than state.json (reselected after the answer) admits nothing,
        // not even the events stamped with that older pair.
        assert_eq!(snapshot(Some(3), Some(pair(1, 4))), ["live"]);
        // Google not signed in with the configured client: left out although its
        // state.json says active.
        assert_eq!(snapshot(Some(3), None), ["live"]);
    }

    /// An opted-in system calendar; every other account is signed out.
    struct NativeAccounts {
        state: Mutex<broscribe_integrations::AccountState>,
        synced: Mutex<Vec<IntegrationId>>,
    }
    impl AccountService for NativeAccounts {
        no_remote_accounts!();
        fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
            Ok(())
        }
        fn state(
            &self,
            id: IntegrationId,
        ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
            Ok(if id == IntegrationId::SystemCalendar {
                lock(&self.state).clone()
            } else {
                Default::default()
            })
        }
        fn sync_calendar(
            &self,
            id: IntegrationId,
            _: chrono::DateTime<chrono::Utc>,
            to: chrono::DateTime<chrono::Utc>,
        ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure> {
            lock(&self.synced).push(id);
            lock(&self.state).last_sync = Some(to - chrono::Duration::days(30));
            Ok(0)
        }
        no_native_calendar!();
        fn google_authority(&self) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
            panic!("sync maintenance never asks for the Google snapshot authority")
        }
    }

    #[test]
    fn system_calendar_refreshes_on_the_minute_tick_not_daily() {
        let tmp = tempfile::tempdir().unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-11-14T12:00:00Z")
            .unwrap()
            .to_utc();
        let clock = Arc::new(Mutex::new(start));
        let accounts = Arc::new(NativeAccounts {
            state: Mutex::new(broscribe_integrations::AccountState {
                status: broscribe_integrations::AccountStatus::Active,
                ..Default::default()
            }),
            synced: Mutex::default(),
        });
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(accounts.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });
        let at = |seconds: i64| {
            *lock(&clock) = start + chrono::Duration::seconds(seconds);
            maintenance.sync(None, false).unwrap();
            lock(&accounts.synced).len()
        };
        assert_eq!(at(0), 1);
        assert_eq!(at(60), 2);
        assert_eq!(at(120), 3);
        assert_eq!(
            *lock(&accounts.synced),
            [IntegrationId::SystemCalendar; 3],
            "signed-out remote accounts are never synced"
        );
    }

    #[test]
    fn system_calendar_disconnects_without_configuration_or_helper_authority() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("config.toml"), "[integration.google\n").unwrap();
        let maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        assert!(maintenance.reload().is_err());
        let account =
            broscribe_integrations::account_dir(tmp.path(), IntegrationId::SystemCalendar);
        std::fs::create_dir_all(&account).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &account.join("state.json"),
            &broscribe_integrations::AccountState {
                generation: 2,
                status: broscribe_integrations::AccountStatus::Active,
                native_calendar_ids: vec!["synthetic-work".into()],
                ..Default::default()
            },
        )
        .unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &account.join("calendar.json"),
            &broscribe_integrations::CalendarCache::default(),
        )
        .unwrap();
        let error = maintenance
            .native_calendar(CalendarProvider::EventKit, SystemCalendarAction::Connect)
            .unwrap_err();
        assert_eq!(error.code, "helper_required");
        assert_eq!(
            maintenance
                .native_generation(CalendarProvider::EventKit)
                .unwrap_err()
                .code,
            "helper_required"
        );
        let status = maintenance
            .native_calendar(CalendarProvider::EventKit, SystemCalendarAction::Disconnect)
            .unwrap();
        assert_eq!(status.state.generation, 3);
        assert_eq!(
            status.state.status,
            broscribe_integrations::AccountStatus::SignedOut
        );
        assert!(status.state.native_calendar_ids.is_empty());
        assert!(status.system_calendar.unwrap().helper_required);
        assert!(!account.join("calendar.json").exists());
        assert_eq!(
            maintenance
                .native_generation(CalendarProvider::EventKit)
                .unwrap(),
            None
        );
    }

    /// An unreadable OS trust store fails only provider traffic: the daemon's
    /// reload still installs the service, so maintenance runs and the native
    /// calendar still disconnects offline; nothing opens a browser.
    #[test]
    fn an_unreadable_trust_store_keeps_reload_and_native_disconnect_working() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("config.toml"),
            "[integration.google]\nclient_id=\"synthetic-client\"\n",
        )
        .unwrap();
        let browser = Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default());
        let store = Arc::new(broscribe_platform::fakes::FakeTrustStore::default());
        let maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            browser.clone(),
        )
        .with_trust_store(store);
        maintenance.reload().unwrap();
        assert!(maintenance.service().is_some());
        maintenance.keep_alive().unwrap();
        let account =
            broscribe_integrations::account_dir(tmp.path(), IntegrationId::SystemCalendar);
        std::fs::create_dir_all(&account).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &account.join("state.json"),
            &broscribe_integrations::AccountState {
                generation: 2,
                status: broscribe_integrations::AccountStatus::Active,
                native_calendar_ids: vec!["synthetic-work".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let status = maintenance
            .native_calendar(CalendarProvider::EventKit, SystemCalendarAction::Disconnect)
            .unwrap();
        assert_eq!(
            status.state.status,
            broscribe_integrations::AccountStatus::SignedOut
        );
        assert!(browser.opened.lock().unwrap().is_empty());
    }
    struct RemoteAccounts {
        allow_google_authority: bool,
        google_authority: Option<GoogleCalendarStamp>,
        calendar_failure: Mutex<Option<IntegrationId>>,
        accounts: Mutex<BTreeMap<AccountRef, broscribe_integrations::MicrosoftAccount>>,
        authorities: Mutex<BTreeMap<AccountRef, AccountAuthority>>,
        caches: BTreeMap<AccountRef, broscribe_integrations::CalendarCache>,
        attempts: Mutex<Vec<SyncContext>>,
        kept: Mutex<Vec<AccountRef>>,
        fail: AccountRef,
        now: chrono::DateTime<chrono::Utc>,
    }

    fn remote_ref(handle: char) -> AccountRef {
        AccountRef {
            integration: broscribe_core::calendar::RemoteIntegration::MicrosoftGraph,
            account_id: broscribe_core::calendar::AccountId::parse(&handle.to_string().repeat(32))
                .unwrap(),
        }
    }

    fn own_target(id: &str) -> broscribe_core::calendar::CalendarTarget {
        broscribe_core::calendar::CalendarTarget::Own {
            calendar_id: id.into(),
        }
    }

    fn remote_fixture(now: chrono::DateTime<chrono::Utc>) -> RemoteAccounts {
        use broscribe_integrations::{
            CalendarCache, CalendarEvent, Capability, MicrosoftAccount, VerifiedMicrosoftIdentity,
        };
        let mut accounts = BTreeMap::new();
        let mut authorities = BTreeMap::new();
        let mut caches = BTreeMap::new();
        for handle in ['a', 'b', 'c'] {
            let account = remote_ref(handle);
            let selected_calendars = vec![
                own_target("same-id"),
                own_target("denied-id"),
                own_target("never-readable-id"),
            ];
            let state = MicrosoftAccount {
                account: account.clone(),
                identity: VerifiedMicrosoftIdentity {
                    authority_host: "login.example.invalid".into(),
                    resource_tenant_id: format!("tenant-{handle}"),
                    object_id: format!("object-{handle}"),
                    client_id: "synthetic-client".into(),
                    display_name: None,
                    tenant_display_name: None,
                    verified_addresses: Vec::new(),
                },
                generation: 7,
                selection_generation: 11,
                status: broscribe_integrations::AccountStatus::Active,
                granted_scopes: Vec::new(),
                selected_calendars,
                calendar: Capability::Available,
                directory: Capability::Unknown,
                shared_calendars: Capability::Unknown,
                microsoft365_groups: Capability::Unknown,
                last_sync: None,
                last_refresh_at: None,
                access_error: (handle == 'c').then(|| "conditional_access_blocked".into()),
                target_results: vec![
                    broscribe_integrations::CalendarTargetResult {
                        target: own_target("same-id"),
                        outcome: broscribe_integrations::CalendarTargetOutcome::Available {
                            event_count: 1,
                        },
                    },
                    broscribe_integrations::CalendarTargetResult {
                        target: own_target("denied-id"),
                        outcome: broscribe_integrations::CalendarTargetOutcome::Denied {
                            code: "forbidden".into(),
                        },
                    },
                    broscribe_integrations::CalendarTargetResult {
                        target: own_target("never-readable-id"),
                        outcome: broscribe_integrations::CalendarTargetOutcome::Error {
                            code: "transient".into(),
                        },
                    },
                ],
                route_reads: Vec::new(),
            };
            authorities.insert(
                account.clone(),
                AccountAuthority {
                    account: account.clone(),
                    generation: 7,
                    selection_generation: 11,
                    selected_calendars: vec![own_target("same-id")],
                },
            );
            let valid = CalendarEvent {
                id: format!("event-{handle}"),
                integration: IntegrationId::MicrosoftGraph,
                title: Some("Synthetic remote meeting".into()),
                start: now,
                end: now + chrono::Duration::hours(1),
                join_links: Vec::new(),
                app: None,
                attendees: Vec::new(),
                account_generation: None,
                google: None,
                remote: Some(broscribe_core::calendar::RemoteCalendarStamp {
                    account: account.clone(),
                    generation: 7,
                    selection_generation: 11,
                    target: own_target("same-id"),
                }),
                ical_uid: Some("same-uid".into()),
                series_id: None,
                occurrence_id: None,
            };
            let mut missing = valid.clone();
            missing.id = "missing-stamp".into();
            missing.remote = None;
            let mut denied = valid.clone();
            denied.id = "denied-route".into();
            denied.remote.as_mut().unwrap().target = own_target("denied-id");
            let mut unread = valid.clone();
            unread.id = "never-readable-route".into();
            unread.remote.as_mut().unwrap().target = own_target("never-readable-id");
            let mut wrong_route = valid.clone();
            wrong_route.id = "wrong-routing-kind".into();
            wrong_route.remote.as_mut().unwrap().target =
                broscribe_core::calendar::CalendarTarget::RecipientShared {
                    calendar_id: "same-id".into(),
                };
            let mut other = valid.clone();
            other.id = "another-account".into();
            other.remote.as_mut().unwrap().account =
                remote_ref(if handle == 'a' { 'b' } else { 'a' });
            caches.insert(
                account.clone(),
                CalendarCache {
                    events: vec![valid, missing, denied, unread, wrong_route, other],
                },
            );
            accounts.insert(account, state);
        }
        RemoteAccounts {
            allow_google_authority: false,
            google_authority: None,
            calendar_failure: Mutex::new(None),
            accounts: Mutex::new(accounts),
            authorities: Mutex::new(authorities),
            caches,
            attempts: Mutex::new(Vec::new()),
            kept: Mutex::new(Vec::new()),
            fail: remote_ref('a'),
            now,
        }
    }

    impl AccountService for RemoteAccounts {
        fn list_accounts(
            &self,
        ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>> {
            Ok(lock(&self.accounts).values().cloned().collect())
        }
        fn calendar_accounts(
            &self,
        ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>> {
            self.list_accounts()
        }
        fn keep_account_alive(&self, account: &AccountRef) -> broscribe_integrations::Result<()> {
            lock(&self.kept).push(account.clone());
            Ok(())
        }
        fn account_authority(
            &self,
            account: &AccountRef,
        ) -> broscribe_integrations::Result<Option<AccountAuthority>> {
            if account == &remote_ref('a') {
                self.check_calendar_authority(IntegrationId::MicrosoftGraph)?;
            }
            if lock(&self.accounts).get(account).is_some_and(|state| {
                state.access_error.as_deref() == Some("conditional_access_blocked")
            }) {
                return Ok(None);
            }
            Ok(lock(&self.authorities).get(account).cloned())
        }
        /// The service's contract: only events under the account's live authority.
        fn cached_account_calendar(
            &self,
            account: &AccountRef,
        ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache> {
            let Some(authority) = self.account_authority(account)? else {
                return Ok(Default::default());
            };
            let mut cache = self.caches.get(account).unwrap().clone();
            cache.events.retain(|event| {
                event.remote.as_ref().is_some_and(|stamp| {
                    stamp.account == authority.account
                        && stamp.generation == authority.generation
                        && stamp.selection_generation == authority.selection_generation
                        && authority.selected_calendars.contains(&stamp.target)
                })
            });
            Ok(cache)
        }
        fn sync_account(
            &self,
            account: &AccountRef,
            _: chrono::DateTime<chrono::Utc>,
            _: chrono::DateTime<chrono::Utc>,
        ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync> {
            lock(&self.attempts).push(SyncContext::Account(account.clone()));
            if *account == self.fail {
                return Err(broscribe_integrations::IntegrationError::Transient(
                    "synthetic account outage".into(),
                ));
            }
            let mut accounts = lock(&self.accounts);
            let state = accounts.get_mut(account).unwrap();
            state.last_sync = Some(self.now);
            Ok(broscribe_integrations::AccountCalendarSync {
                account: account.clone(),
                generation: state.generation,
                selection_generation: state.selection_generation,
                outcome: broscribe_integrations::AccountSyncOutcome::Partial,
                targets: state.target_results.clone(),
                routes: state.route_reads.clone(),
                event_count: self.caches.get(account).unwrap().events.len(),
            })
        }
        fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
            Ok(())
        }
        fn state(
            &self,
            _: IntegrationId,
        ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
            Ok(broscribe_integrations::AccountState {
                status: broscribe_integrations::AccountStatus::Active,
                ..Default::default()
            })
        }
        fn sync_calendar(
            &self,
            id: IntegrationId,
            _: chrono::DateTime<chrono::Utc>,
            _: chrono::DateTime<chrono::Utc>,
        ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure> {
            lock(&self.attempts).push(SyncContext::Provider(id));
            Ok(0)
        }
        fn native_calendar(
            &self,
            _: CalendarProvider,
            _: SystemCalendarAction,
        ) -> broscribe_integrations::Result<IntegrationStatus> {
            no_system_calendar()
        }
        fn native_generation(
            &self,
            _: CalendarProvider,
        ) -> broscribe_integrations::Result<Option<u64>> {
            Ok(Some(7))
        }
        fn calendar_generation(
            &self,
            id: IntegrationId,
        ) -> broscribe_integrations::Result<Option<u64>> {
            self.check_calendar_authority(id)?;
            Ok(Some(7))
        }
        fn google_authority(&self) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
            assert!(
                self.allow_google_authority,
                "account maintenance never asks for the Google snapshot authority"
            );
            self.check_calendar_authority(IntegrationId::Google)?;
            Ok(self.google_authority)
        }
    }

    impl RemoteAccounts {
        fn check_calendar_authority(
            &self,
            id: IntegrationId,
        ) -> broscribe_integrations::Result<()> {
            if *lock(&self.calendar_failure) == Some(id) {
                return Err(broscribe_integrations::IntegrationError::Transient(
                    "synthetic authority read failure".into(),
                ));
            }
            Ok(())
        }
    }

    #[test]
    fn account_maintenance_scopes_backoff_and_blocked_attempts_without_stopping_native_or_google() {
        let tmp = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let accounts = Arc::new(remote_fixture(now));
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_owned(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        let clock = Arc::new(Mutex::new(now));
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });
        maintenance.install(accounts.clone());
        maintenance.keep_alive().unwrap();
        assert_eq!(
            *lock(&accounts.kept),
            vec![remote_ref('a'), remote_ref('b')]
        );
        maintenance.sync(None, false).unwrap();
        assert_eq!(
            *lock(&accounts.attempts),
            vec![
                SyncContext::Provider(IntegrationId::SystemCalendar),
                SyncContext::Provider(IntegrationId::Google),
                SyncContext::Account(remote_ref('a')),
                SyncContext::Account(remote_ref('b')),
            ]
        );
        lock(&accounts.attempts).clear();
        maintenance.sync(None, false).unwrap();
        assert_eq!(
            *lock(&accounts.attempts),
            vec![
                SyncContext::Provider(IntegrationId::SystemCalendar),
                SyncContext::Provider(IntegrationId::Google),
            ]
        );
        lock(&accounts.accounts)
            .get_mut(&remote_ref('a'))
            .unwrap()
            .selection_generation += 1;
        lock(&accounts.attempts).clear();
        maintenance.sync(None, false).unwrap();
        assert!(lock(&accounts.attempts).contains(&SyncContext::Account(remote_ref('a'))));
        assert!(!lock(&accounts.attempts).contains(&SyncContext::Account(remote_ref('b'))));
        assert!(!lock(&accounts.attempts).contains(&SyncContext::Account(remote_ref('c'))));
        *lock(&clock) = now + chrono::Duration::minutes(2);
        lock(&accounts.attempts).clear();
        maintenance.sync(None, false).unwrap();
        assert!(lock(&accounts.attempts).contains(&SyncContext::Account(remote_ref('a'))));
        // B's partial read retries on its own backoff despite a fresh last_sync.
        assert!(lock(&accounts.attempts).contains(&SyncContext::Account(remote_ref('b'))));
        assert!(!lock(&accounts.attempts).contains(&SyncContext::Account(remote_ref('c'))));
        // A provider is an aggregate, not an implicit first-account request.
        lock(&accounts.attempts).clear();
        let report =
            serde_json::to_value(maintenance.sync(Some("microsoft-graph"), true).unwrap()).unwrap();
        assert_eq!(
            *lock(&accounts.attempts),
            vec![
                SyncContext::Account(remote_ref('a')),
                SyncContext::Account(remote_ref('b')),
            ]
        );
        assert_eq!(report[0]["account"], serde_json::json!(remote_ref('a')));
        assert_eq!(report[0]["error"]["code"], "transient");
        assert_eq!(report[1]["account"], serde_json::json!(remote_ref('b')));
        assert_eq!(report[1]["outcome"], "partial");
        // IN12: counts only; event contents never travel in the report.
        assert_eq!(report[1]["event_count"], 6);
        assert!(report[1].get("cache").is_none() && report[1].get("events").is_none());
        assert!(!report[1].to_string().contains("Synthetic remote meeting"));
        assert_eq!(report[2]["account"], serde_json::json!(remote_ref('c')));
        assert_eq!(report[2]["error"]["code"], "conditional_access_blocked");

        lock(&accounts.accounts)
            .get_mut(&remote_ref('b'))
            .unwrap()
            .status = broscribe_integrations::AccountStatus::ReauthRequired;
        lock(&accounts.attempts).clear();
        let report =
            serde_json::to_value(maintenance.sync(Some("microsoft-graph"), true).unwrap()).unwrap();
        assert_eq!(
            *lock(&accounts.attempts),
            vec![SyncContext::Account(remote_ref('a'))]
        );
        assert_eq!(report[1]["account"], serde_json::json!(remote_ref('b')));
        assert_eq!(report[1]["error"]["code"], "reauth_required");
        assert_eq!(report[2]["account"], serde_json::json!(remote_ref('c')));
        assert_eq!(report[2]["error"]["code"], "conditional_access_blocked");
    }

    #[tokio::test]
    async fn calendar_authority_failure_excludes_its_events_and_requires_recording_confirmation() {
        use broscribe_core::{calendar::EventRecordingPolicy, fsutil};
        use broscribe_detect::{Policy, PolicyChoice};
        use broscribe_integrations::{AccountState, AccountStatus, upcoming::set_event_policy};
        use chrono::{TimeDelta, Utc};

        for provider in [
            IntegrationId::Google,
            IntegrationId::SystemCalendar,
            IntegrationId::MicrosoftGraph,
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let data = tmp.path().join("data");
            let now = Utc::now();
            let starts = now + TimeDelta::minutes(2);
            let mut accounts = remote_fixture(starts);
            accounts.allow_google_authority = true;
            let google = GoogleCalendarStamp {
                generation: 7,
                selection_generation: 11,
            };
            let mut event = accounts.caches[&remote_ref('a')].events[0].clone();
            event.app = Some("teams".into());
            event.occurrence_id = Some(starts.to_rfc3339());
            event.integration = provider;
            let id = event.recording_policy_id().unwrap();
            if provider == IntegrationId::MicrosoftGraph {
                accounts.caches.get_mut(&remote_ref('a')).unwrap().events[0] = event;
            } else {
                event.remote = None;
                event.google = (provider == IntegrationId::Google).then_some(google);
                event.account_generation = (provider == IntegrationId::SystemCalendar).then_some(7);
                accounts.google_authority = event.google;
                let dir = broscribe_integrations::account_dir(&data, provider);
                std::fs::create_dir_all(&dir).unwrap();
                fsutil::write_json_atomic(
                    &dir.join("state.json"),
                    &AccountState {
                        generation: 7,
                        selection_generation: 11,
                        status: AccountStatus::Active,
                        ..Default::default()
                    },
                )
                .unwrap();
                CalendarCache {
                    events: vec![event],
                }
                .save_private(&dir.join("calendar.json"))
                .unwrap();
            }
            let accounts = Arc::new(accounts);
            let daemon = calendar_policy_daemon(tmp.path(), accounts.clone(), "auto");
            let cap = |app| {
                crate::calendar::detection_policy(&daemon.shared, &Default::default(), app, now).0
            };
            assert_eq!(cap("teams"), PolicyChoice::Cap(Policy::Auto));
            for (policy, detection_policy) in [
                (EventRecordingPolicy::Never, Policy::Off),
                (EventRecordingPolicy::Ask, Policy::Ask),
            ] {
                // The failed source may hide an occurrence rule, so even an
                // explicit choice only caps while the read is incomplete.
                set_event_policy(&data, &id, policy, false).unwrap();
                assert_eq!(cap("teams"), PolicyChoice::Cap(detection_policy));
                set_event_policy(&data, &id, policy, true).unwrap();
                assert_eq!(cap("teams"), PolicyChoice::Override(detection_policy));
                *lock(&accounts.calendar_failure) = Some(provider);
                let (read, _) = cached_calendars(&daemon.shared, true).unwrap();
                assert!(read.incomplete);
                assert!(read.cache.events.iter().all(|event| event.app.is_none()));
                assert!(read.cache.events.iter().any(|event| event.id == "event-b"));
                assert_eq!(cap("teams"), PolicyChoice::IncompleteCalendar);
                *lock(&accounts.calendar_failure) = None;
            }

            // The failed source could hide a saved Never. Check both app rules
            // through the daemon with a held mic and an active prompt subscriber.
            *lock(&accounts.calendar_failure) = Some(provider);
            set_event_policy(&data, &id, EventRecordingPolicy::Never, true).unwrap();
            assert_calendar_failure_requires_confirmation(&daemon).await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn calendar_metadata_failures_require_recording_confirmation() {
        use broscribe_core::{calendar::EventRecordingPolicy, fsutil};
        use broscribe_detect::{Policy, PolicyChoice};
        use broscribe_integrations::upcoming::set_event_policy;
        use chrono::{TimeDelta, Utc};

        for file in ["calendar.json", "state.json"] {
            let tmp = tempfile::tempdir().unwrap();
            let data = tmp.path().join("data");
            let now = Utc::now();
            let starts = now + TimeDelta::minutes(2);
            let mut accounts = remote_fixture(starts);
            let stamp = GoogleCalendarStamp {
                generation: 7,
                selection_generation: 11,
            };
            accounts.allow_google_authority = true;
            accounts.google_authority = Some(stamp);

            let mut event = accounts.caches[&remote_ref('a')].events[0].clone();
            event.integration = IntegrationId::Google;
            event.google = Some(stamp);
            event.remote = None;
            event.app = Some("teams".into());
            event.occurrence_id = Some(starts.to_rfc3339());
            let id = event.recording_policy_id().unwrap();
            let dir = broscribe_integrations::account_dir(&data, IntegrationId::Google);
            std::fs::create_dir_all(&dir).unwrap();
            fsutil::write_json_atomic(
                &dir.join("state.json"),
                &AccountState {
                    generation: stamp.generation,
                    selection_generation: stamp.selection_generation,
                    status: AccountStatus::Active,
                    ..Default::default()
                },
            )
            .unwrap();
            CalendarCache {
                events: vec![event],
            }
            .save_private(&dir.join("calendar.json"))
            .unwrap();

            let daemon = calendar_policy_daemon(tmp.path(), Arc::new(accounts), "auto");
            set_event_policy(&data, &id, EventRecordingPolicy::Never, true).unwrap();
            let cap = || {
                crate::calendar::detection_policy(&daemon.shared, &Default::default(), "teams", now)
                    .0
            };
            assert_eq!(cap(), PolicyChoice::Override(Policy::Off));

            let path = dir.join(file);
            std::fs::rename(&path, dir.join("hidden.json")).unwrap();
            assert_eq!(cap(), PolicyChoice::Cap(Policy::Auto), "missing {file}");
            // A symlink loop fails path lookup even when run with elevated permissions.
            std::os::unix::fs::symlink(file, &path).unwrap();
            let error = std::fs::metadata(&path).unwrap_err();
            assert_ne!(error.kind(), std::io::ErrorKind::NotFound);
            assert_eq!(cap(), PolicyChoice::IncompleteCalendar, "unreadable {file}");
            let (read, _) = cached_calendars(&daemon.shared, true).unwrap();
            assert!(read.incomplete);
            assert!(read.cache.events.iter().all(|event| event.app.is_none()));
            assert!(read.cache.events.iter().any(|event| event.id == "event-b"));
            assert_calendar_failure_requires_confirmation(&daemon).await;
        }
    }

    /// A Teams event set to Don't record silences the notice about a Teams
    /// call in a browser at its time.
    #[tokio::test]
    async fn an_excluded_event_silences_the_notice_about_a_call_in_a_browser() {
        use broscribe_core::calendar::EventRecordingPolicy;
        use broscribe_integrations::upcoming::set_event_policy;
        use broscribe_ipc::{Call, Request};
        use broscribe_platform::fakes::{FakeMicUsageMonitor, FakeWindowInspector};
        use broscribe_platform::{MicUser, WindowInfo};
        use chrono::{TimeDelta, Utc};

        let google = Some(IntegrationId::Google);
        for (choice, series, failure, told) in [
            (EventRecordingPolicy::Never, false, None, false),
            (EventRecordingPolicy::Ask, false, None, true),
            // Another calendar cannot be read: it could say not to record.
            (EventRecordingPolicy::Ask, false, google, false),
            // The choice for the whole series counts the same.
            (EventRecordingPolicy::Never, true, None, false),
            (EventRecordingPolicy::Ask, true, None, true),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let starts = Utc::now() + TimeDelta::minutes(2);
            let account = remote_ref('a');
            let mut accounts = remote_fixture(starts);
            accounts.allow_google_authority = true;
            accounts.caches.retain(|key, _| key == &account);
            lock(&accounts.accounts).retain(|key, _| key == &account);
            lock(&accounts.accounts)
                .get_mut(&account)
                .unwrap()
                .selected_calendars = vec![own_target("same-id")];
            let event = &mut accounts.caches.get_mut(&account).unwrap().events[0];
            event.app = Some("teams".into());
            event.occurrence_id = Some(starts.to_rfc3339());
            event.series_id = Some("synthetic-series".into());
            let id = event.recording_policy_id().unwrap();
            *lock(&accounts.calendar_failure) = failure;
            let daemon = calendar_policy_daemon(tmp.path(), Arc::new(accounts), "auto");
            if series {
                let policy = Some(choice);
                let call = Call::CalendarPolicySeries {
                    event_id: id,
                    policy,
                };
                daemon.handle(Request::new(call)).await.outcome.unwrap();
            } else {
                set_event_policy(&tmp.path().join("data"), &id, choice, true).unwrap();
            }
            let sub = daemon.subscribe();
            let bundle_id = Some("org.mozilla.firefox".to_owned());
            daemon
                .start_detection(
                    Box::new(FakeMicUsageMonitor::new(vec![MicUser {
                        pid: 42,
                        bundle_id: bundle_id.clone(),
                        ..Default::default()
                    }])),
                    Box::new(FakeWindowInspector {
                        windows: vec![WindowInfo {
                            pid: 42,
                            app: "Firefox".into(),
                            bundle_id,
                            title: Some("Sync | Microsoft Teams".into()),
                        }],
                    }),
                    Box::new(broscribe_detect::FakeClock::new()),
                )
                .unwrap();
            let events = crate::detection::poll(&daemon.shared).unwrap().unwrap();
            assert!(events.is_empty(), "{events:?}");
            let shown = std::iter::from_fn(|| sub.try_next())
                .any(|event| matches!(event, broscribe_ipc::Event::Notification(n) if n.id.starts_with("browser-call-")));
            assert_eq!(shown, told, "{choice:?} {series} {failure:?}");
        }
    }

    async fn assert_calendar_failure_requires_confirmation(daemon: &Daemon) {
        use broscribe_core::config::Config;
        use broscribe_detect::{DetectState, FakeClock};
        use broscribe_platform::{
            MicUser,
            fakes::{FakeMicUsageMonitor, FakeWindowInspector},
        };

        let _subscriber = daemon.subscribe();
        for (app_rule, expected) in [("off", DetectState::Idle), ("auto", DetectState::Asking)] {
            Config::update(&daemon.shared.cfg.data_dir, |config| {
                config
                    .detect
                    .policies
                    .insert("teams".into(), app_rule.into());
                Ok(())
            })
            .unwrap();
            daemon
                .start_detection(
                    Box::new(FakeMicUsageMonitor::new(vec![MicUser {
                        pid: 42,
                        bundle_id: Some("com.microsoft.teams2".into()),
                        ..Default::default()
                    }])),
                    Box::new(FakeWindowInspector::default()),
                    Box::new(FakeClock::new()),
                )
                .unwrap();
            crate::detection::tick(daemon).await;
            assert_eq!(
                lock(&daemon.shared.detector)
                    .as_ref()
                    .unwrap()
                    .state("teams"),
                expected
            );
            let state = daemon.state();
            assert!(state.recording.is_none());
            if expected == DetectState::Asking {
                let [prompt] = state.pending_notifications.as_slice() else {
                    panic!("expected a single Record/Ignore prompt");
                };
                assert_eq!(prompt.id, "ask-teams");
                let actions: Vec<_> = prompt
                    .actions
                    .iter()
                    .map(|action| action.id.as_str())
                    .collect();
                assert_eq!(actions, ["record", "ignore"]);
            } else {
                assert!(state.pending_notifications.is_empty());
            }
        }
    }

    fn calendar_policy_daemon(
        root: &std::path::Path,
        accounts: Arc<RemoteAccounts>,
        app_setting: &str,
    ) -> Daemon {
        let data = root.join("data");
        let maintenance = Arc::new(AccountMaintenance::new(
            data.clone(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        ));
        maintenance.install(accounts);
        broscribe_core::config::Config::update(&data, |config| {
            config
                .detect
                .policies
                .insert("teams".into(), app_setting.into());
            Ok(())
        })
        .unwrap();
        let daemon = Daemon::new(
            crate::DaemonConfig::new(
                root.join("library"),
                data.clone(),
                root.join("cache"),
                crate::WorkerCommand::new("/bin/false"),
            ),
            Arc::new(Engine),
            Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                std::process::id(),
            )),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &data,
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        daemon.set_integrations(maintenance);
        daemon
    }

    #[tokio::test]
    async fn calendar_policy_reaches_a_detection_waiting_behind_a_recording() {
        for initially_authorized in [true, false] {
            check_deferred_calendar_policy(initially_authorized).await;
        }
    }

    async fn check_deferred_calendar_policy(initially_authorized: bool) {
        use broscribe_core::{calendar::EventRecordingPolicy, config::Config};
        use broscribe_detect::{DetectState, FakeClock};
        use broscribe_integrations::upcoming::{UpcomingCalendar, event_policy};
        use broscribe_ipc::{Call, RecordStartParams, Request};
        use broscribe_platform::{
            MicUser,
            fakes::{FakeMicUsageMonitor, FakeWindowInspector},
        };
        use chrono::{TimeDelta, Utc};

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let starts = Utc::now() + TimeDelta::minutes(2);
        let account = remote_ref('a');
        let mut accounts = remote_fixture(starts);
        accounts.allow_google_authority = true;
        let events = &mut accounts.caches.get_mut(&account).unwrap().events;
        events[0].app = Some("teams".into());
        events[0].occurrence_id = Some(starts.to_rfc3339());
        let event_id = events[0].recording_policy_id().unwrap();
        let mut later = events[0].clone();
        later.start += TimeDelta::days(1);
        later.end += TimeDelta::days(1);
        later.occurrence_id = Some(later.start.to_rfc3339());
        let later_id = later.recording_policy_id().unwrap();
        events.push(later);
        let authority =
            (!initially_authorized).then(|| lock(&accounts.authorities).remove(&account).unwrap());

        let accounts = Arc::new(accounts);
        let maintenance = Arc::new(AccountMaintenance::new(
            data.clone(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        ));
        maintenance.install(accounts.clone());
        let daemon = crate::daemon::tests::fake_recording_daemon(tmp.path());
        daemon.set_integrations(maintenance);
        Config::update(&data, |config| {
            config.detect.policies.insert("teams".into(), "auto".into());
            Ok(())
        })
        .unwrap();
        daemon
            .handle(Request::new(Call::RecordStart(RecordStartParams {
                app: Some("zoom".into()),
                ..Default::default()
            })))
            .await
            .outcome
            .unwrap();
        daemon
            .start_detection(
                Box::new(FakeMicUsageMonitor::new(vec![MicUser {
                    pid: 42,
                    bundle_id: Some("com.microsoft.teams2".into()),
                    ..Default::default()
                }])),
                Box::new(FakeWindowInspector::default()),
                Box::new(FakeClock::new()),
            )
            .unwrap();
        crate::detection::tick(&daemon).await;
        assert_eq!(
            daemon.state().recording.unwrap().app.as_deref(),
            Some("zoom")
        );
        assert_eq!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .state("teams"),
            DetectState::Active
        );
        if let Some(authority) = authority {
            // The occurrence appeared after the early detection.
            lock(&accounts.authorities).insert(account, authority);
        }

        let save = |policy| {
            let event_id = event_id.clone();
            let daemon = &daemon;
            async move {
                let call = match policy {
                    Some(policy) => Call::CalendarPolicyOverride { event_id, policy },
                    None => Call::CalendarPolicyClear { event_id },
                };
                let saved = daemon.handle(Request::new(call)).await.outcome.unwrap();
                let detector = lock(&daemon.shared.detector);
                let state = detector.as_ref().unwrap().state("teams");
                (saved["effective_policy"].clone(), state)
            }
        };
        let asked = save(Some(EventRecordingPolicy::Ask)).await;
        assert_eq!(asked, ("ask".into(), DetectState::Asking));
        daemon
            .handle(Request::new(Call::CalendarPolicyOverride {
                event_id: later_id.clone(),
                policy: EventRecordingPolicy::Never,
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(
            event_policy(&data, &later_id).unwrap().map(|c| c.policy),
            Some(EventRecordingPolicy::Never)
        );

        if initially_authorized {
            // The sampled link still supports a definite policy when a
            // different source can no longer be checked.
            *lock(&accounts.calendar_failure) = Some(IntegrationId::Google);
        }
        let agenda: UpcomingCalendar = serde_json::from_value(
            daemon
                .handle(Request::new(Call::CalendarUpcoming {
                    include_active: false,
                    include_today: false,
                    limit: 10,
                    library: None,
                }))
                .await
                .outcome
                .unwrap(),
        )
        .unwrap();
        let pending = agenda
            .events
            .iter()
            .find(|event| event.event_id.as_ref() == Some(&event_id))
            .unwrap();
        assert!(pending.meeting_app_detected);
        assert!(pending.policy_applies);
        assert_eq!(pending.effective_policy, Some(EventRecordingPolicy::Ask));
        let later = agenda
            .events
            .iter()
            .find(|event| event.event_id.as_ref() == Some(&later_id))
            .unwrap();
        assert_eq!(
            later.effective_policy,
            (!initially_authorized).then_some(EventRecordingPolicy::Never)
        );
        *lock(&accounts.calendar_failure) = None;
        // The app's rule alone does not answer the question.
        assert_eq!(save(None).await, ("ask".into(), DetectState::Asking));
        assert_eq!(event_policy(&data, &event_id).unwrap(), None);
        let silenced = save(Some(EventRecordingPolicy::Never)).await;
        assert_eq!(silenced, ("never".into(), DetectState::Ignored));
        daemon.trigger_shutdown();
        daemon.finish().await;
    }

    #[tokio::test]
    async fn calendar_occurrence_policy_caps_detector_and_prompts() {
        use broscribe_core::{PersonId, calendar::EventRecordingPolicy, schema::Person};
        use broscribe_detect::{DetectState, FakeClock};
        use broscribe_integrations::{
            Attendee, CalendarRouteRead, RouteCopy, upcoming::UpcomingCalendar,
        };
        use broscribe_ipc::{Call, Request};
        use broscribe_platform::{
            MicUser,
            fakes::{FakeMicUsageMonitor, FakeWindowInspector},
        };
        use chrono::{TimeDelta, Utc};

        for (choice, app_setting, expected) in [
            (EventRecordingPolicy::Never, "ask", DetectState::Ignored),
            (EventRecordingPolicy::Ask, "auto", DetectState::Asking),
            (EventRecordingPolicy::Auto, "ask", DetectState::Asking),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let now = Utc::now();
            let starts = now + TimeDelta::minutes(2);
            let updated = now - TimeDelta::hours(3);
            let account = remote_ref('a');
            let mut accounts = remote_fixture(starts);
            accounts.allow_google_authority = true;
            accounts.caches.retain(|key, _| key == &account);
            lock(&accounts.accounts).retain(|key, _| key == &account);
            {
                let mut states = lock(&accounts.accounts);
                let state = states.get_mut(&account).unwrap();
                state.selected_calendars = vec![own_target("same-id")];
                state.last_sync = Some(now);
                state.route_reads = vec![CalendarRouteRead {
                    target: own_target("same-id"),
                    last_success: Some(updated),
                    copy: RouteCopy::Retained,
                    cached_events: 3,
                }];
            }
            let event = &mut accounts.caches.get_mut(&account).unwrap().events[0];
            event.occurrence_id = Some(starts.to_rfc3339());
            event.app = Some("teams".into());
            event.join_links = vec!["https://teams.microsoft.com/l/meetup-join/synthetic".into()];
            event.attendees.push(Attendee {
                name: Some("C. Example".into()),
                email: None,
                is_self: false,
            });
            let id = event.recording_policy_id().unwrap();
            let mut unlinked = event.clone();
            unlinked.id = "unlinked".into();
            unlinked.ical_uid = Some("other-uid".into());
            unlinked.app = None;
            unlinked.join_links.clear();
            let mut next = event.clone();
            next.id = "later-occurrence".into();
            next.start += TimeDelta::days(7);
            next.end += TimeDelta::days(7);
            next.occurrence_id = Some(next.start.to_rfc3339());
            let mut zero_length = unlinked.clone();
            zero_length.id = "zero-length".into();
            zero_length.ical_uid = Some("zero-length-uid".into());
            zero_length.end = zero_length.start;
            let zero_length_id = zero_length.recording_policy_id().unwrap();
            accounts
                .caches
                .get_mut(&account)
                .unwrap()
                .events
                .extend([unlinked, next, zero_length]);

            let accounts = Arc::new(accounts);
            let daemon = calendar_policy_daemon(tmp.path(), accounts.clone(), app_setting);
            daemon
                .start_detection(
                    Box::new(FakeMicUsageMonitor::new(vec![MicUser {
                        pid: 42,
                        bundle_id: Some("com.microsoft.teams2".into()),
                        ..Default::default()
                    }])),
                    Box::new(FakeWindowInspector::default()),
                    Box::new(FakeClock::new()),
                )
                .unwrap();

            let person_id = PersonId::parse("p-000001").unwrap();
            let mut person = Person::new(person_id.clone(), "Casey Example");
            person.aliases.push("C. Example".into());
            daemon
                .shared
                .lib
                .write(|tx| tx.save_person(&person))
                .unwrap();

            let agenda = || async {
                let result = daemon
                    .handle(Request::new(Call::CalendarUpcoming {
                        include_active: false,
                        include_today: false,
                        limit: 10,
                        library: None,
                    }))
                    .await
                    .outcome
                    .unwrap();
                serde_json::from_value::<UpcomingCalendar>(result).unwrap()
            };
            let before = agenda().await;
            assert_eq!(before.sources[0].last_synced_at, Some(updated));
            assert_eq!(before.events.len(), 3);
            assert_eq!(
                daemon
                    .handle(Request::new(Call::CalendarPolicy {
                        event_id: zero_length_id,
                        policy: choice,
                    }))
                    .await
                    .outcome
                    .unwrap_err()
                    .code,
                "not_found"
            );
            assert_eq!(before.events[0].event_id.as_deref(), Some(id.as_str()));
            assert_eq!(
                before.events[0].attendees[0].person_id.as_ref(),
                Some(&person_id)
            );
            assert_eq!(
                before.events[0].policy,
                Some(if app_setting == "auto" {
                    EventRecordingPolicy::Auto
                } else {
                    EventRecordingPolicy::Ask
                })
            );
            assert!(before.events[0].policy_applies);
            assert!(!before.events[0].meeting_app_detected);
            assert!(!before.events[1].policy_applies);
            assert_eq!(
                before.events[1].policy_label,
                "Recording policy unconfirmed"
            );

            // An older caller: the choice can only lower the app rule.
            let saved = daemon
                .handle(Request::new(Call::CalendarPolicy {
                    event_id: id.clone(),
                    policy: choice,
                }))
                .await
                .outcome
                .unwrap();
            assert_eq!(
                saved["effective_policy"],
                serde_json::json!(if expected == DetectState::Asking {
                    EventRecordingPolicy::Ask
                } else {
                    EventRecordingPolicy::Never
                })
            );
            crate::detection::tick(&daemon).await;
            // Reloading a per-app rule must preserve the occurrence cap of a pending ask.
            daemon
                .handle(Request::new(Call::DetectReload))
                .await
                .outcome
                .unwrap();
            assert_eq!(
                lock(&daemon.shared.detector)
                    .as_ref()
                    .unwrap()
                    .state("teams"),
                expected
            );
            let pending = daemon
                .handle(Request::new(Call::Status))
                .await
                .outcome
                .unwrap();
            assert_eq!(
                pending["pending_notifications"].as_array().unwrap().len(),
                usize::from(expected == DetectState::Asking)
            );
            let after = agenda().await;
            assert_eq!(after.events[0].policy, Some(choice));
            assert!(after.events[0].policy_overridden);
            assert!(after.events[0].meeting_app_detected);
            assert_eq!(
                after.events[0].policy_label,
                if expected == DetectState::Asking {
                    "Will ask before recording"
                } else {
                    "Won’t record automatically"
                }
            );
            assert!(!after.events[2].policy_overridden);
            assert!(
                lock(&accounts.attempts).is_empty(),
                "agenda read triggered a sync"
            );
        }
    }

    #[tokio::test]
    async fn calendar_explicit_event_choice_replaces_the_app_rule_and_default_restores_it() {
        use broscribe_core::calendar::EventRecordingPolicy;
        use broscribe_detect::{DetectState, FakeClock, Policy, PolicyChoice};
        use broscribe_integrations::upcoming::{UpcomingCalendar, event_policy, set_event_policy};
        use broscribe_ipc::{Call, Request};
        use broscribe_platform::fakes::{FakeMicUsageMonitor, FakeWindowInspector};
        use chrono::{TimeDelta, Utc};

        // An app rule of off or auto, lifted or lowered for one occurrence.
        for (app_setting, choice, expected, label) in [
            (
                "off",
                EventRecordingPolicy::Auto,
                DetectState::Active,
                "Will record automatically",
            ),
            (
                "off",
                EventRecordingPolicy::Ask,
                DetectState::Asking,
                "Will ask before recording",
            ),
            (
                "auto",
                EventRecordingPolicy::Never,
                DetectState::Ignored,
                "Won’t record automatically",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let data = tmp.path().join("data");
            let starts = Utc::now() + TimeDelta::minutes(2);
            let account = remote_ref('a');
            let mut accounts = remote_fixture(starts);
            accounts.allow_google_authority = true;
            let event = &mut accounts.caches.get_mut(&account).unwrap().events[0];
            event.occurrence_id = Some(starts.to_rfc3339());
            event.app = Some("teams".into());
            let id = event.recording_policy_id().unwrap();
            let accounts = Arc::new(accounts);
            let daemon = calendar_policy_daemon(tmp.path(), accounts.clone(), app_setting);
            let call = |policy, explicit_override| {
                Request::new(match policy {
                    Some(policy) if explicit_override => Call::CalendarPolicyOverride {
                        event_id: id.clone(),
                        policy,
                    },
                    Some(policy) => Call::CalendarPolicy {
                        event_id: id.clone(),
                        policy,
                    },
                    None => Call::CalendarPolicyClear {
                        event_id: id.clone(),
                    },
                })
            };
            let agenda = || async {
                let result = daemon
                    .handle(Request::new(Call::CalendarUpcoming {
                        include_active: false,
                        include_today: false,
                        limit: 10,
                        library: None,
                    }))
                    .await
                    .outcome
                    .unwrap();
                serde_json::from_value::<UpcomingCalendar>(result)
                    .unwrap()
                    .events
                    .into_iter()
                    .find(|event| event.event_id.as_deref() == Some(id.as_str()))
                    .unwrap()
            };
            // No mic holder yet: the detector only supplies the app rules.
            daemon
                .start_detection(
                    Box::new(FakeMicUsageMonitor::new(Vec::new())),
                    Box::new(FakeWindowInspector::default()),
                    Box::new(FakeClock::new()),
                )
                .unwrap();

            let before = agenda().await;
            assert!(before.event_id.is_some());
            assert!(!before.policy_overridden && !before.explicit_override);
            let app_rule = before.effective_policy;

            let reminder = crate::reminders::CalendarReminder {
                data_dir: data.clone(),
                library: daemon.shared.lib.root().to_owned(),
                event_id: id.clone(),
                title: None,
                app: Some("teams".into()),
                start: starts,
                expires_at: starts + TimeDelta::minutes(10),
            };
            let can_record = || {
                crate::reminders::admit_reminder_start(&daemon.shared, &reminder, starts).is_ok()
            };

            // An older caller's choice only lowers the app rule, never lifts it.
            let saved = daemon
                .handle(call(Some(EventRecordingPolicy::Auto), false))
                .await
                .outcome
                .unwrap();
            assert_eq!(saved["explicit_override"], false);
            assert_eq!(saved["effective_policy"], serde_json::json!(app_rule));
            let legacy = agenda().await;
            assert!(legacy.policy_overridden && !legacy.explicit_override);
            assert_eq!(legacy.effective_policy, app_rule);
            assert_eq!(can_record(), app_setting != "off");

            let saved = daemon
                .handle(call(Some(choice), true))
                .await
                .outcome
                .unwrap();
            assert_eq!(saved["explicit_override"], true);
            assert_eq!(saved["effective_policy"], serde_json::json!(choice));
            assert_eq!(saved["policy_label"], label);
            let explicit = agenda().await;
            assert!(explicit.policy_overridden && explicit.explicit_override);
            assert_eq!(explicit.effective_policy, Some(choice));
            assert_eq!(explicit.policy_label, label);
            assert_eq!(can_record(), choice != EventRecordingPolicy::Never);
            if app_setting == "off" {
                // A failed read of a different source can hide restrictions.
                *lock(&accounts.calendar_failure) = Some(IntegrationId::Google);
                assert_eq!(
                    crate::reminders::admit_reminder_start(&daemon.shared, &reminder, starts)
                        .unwrap_err()
                        .code,
                    "app_not_recorded"
                );
                *lock(&accounts.calendar_failure) = None;
            }
            assert_eq!(
                crate::calendar::detection_policy(
                    &daemon.shared,
                    &Default::default(),
                    "teams",
                    starts
                )
                .0,
                PolicyChoice::Override(match choice {
                    EventRecordingPolicy::Auto => Policy::Auto,
                    EventRecordingPolicy::Ask => Policy::Ask,
                    EventRecordingPolicy::Never => Policy::Off,
                })
            );

            // `default` removes the file and returns to the app rule.
            let cleared = daemon.handle(call(None, true)).await.outcome.unwrap();
            assert_eq!(cleared["policy"], serde_json::Value::Null);
            assert_eq!(cleared["effective_policy"], serde_json::json!(app_rule));
            assert_eq!(event_policy(&data, &id).unwrap(), None);
            let restored = agenda().await;
            assert!(!restored.policy_overridden && !restored.explicit_override);
            assert_eq!(restored.effective_policy, app_rule);
            assert_eq!(can_record(), app_setting != "off");

            // A held mic now follows the saved choice, also across a reload.
            set_event_policy(&data, &id, choice, true).unwrap();
            daemon
                .start_detection(
                    Box::new(FakeMicUsageMonitor::new(vec![
                        broscribe_platform::MicUser {
                            pid: 42,
                            bundle_id: Some("com.microsoft.teams2".into()),
                            ..Default::default()
                        },
                    ])),
                    Box::new(FakeWindowInspector::default()),
                    Box::new(FakeClock::new()),
                )
                .unwrap();
            crate::detection::tick(&daemon).await;
            daemon
                .handle(Request::new(Call::DetectReload))
                .await
                .outcome
                .unwrap();
            assert_eq!(
                lock(&daemon.shared.detector)
                    .as_ref()
                    .unwrap()
                    .state("teams"),
                expected,
                "app rule {app_setting}"
            );
            // An open prompt, or a start that failed, follows the choice at once. Nothing
            // undoes a silence during this mic hold.
            for policy in [
                Some(EventRecordingPolicy::Never),
                Some(EventRecordingPolicy::Auto),
                None,
            ] {
                let saved = daemon.handle(call(policy, true)).await.outcome.unwrap();
                assert_eq!(saved["effective_policy"], "never");
                assert!(!daemon.shared.has_detection_ask());
                assert_eq!(
                    agenda().await.effective_policy,
                    Some(EventRecordingPolicy::Never)
                );
                crate::detection::tick(&daemon).await;
                assert_eq!(
                    lock(&daemon.shared.detector)
                        .as_ref()
                        .unwrap()
                        .state("teams"),
                    DetectState::Ignored
                );
            }
        }
    }

    #[tokio::test]
    async fn calendar_unreadable_config_caps_explicit_auto_at_ask_and_recovers() {
        use broscribe_core::calendar::EventRecordingPolicy;
        use broscribe_detect::{DetectState, FakeClock};
        use broscribe_integrations::upcoming::UpcomingCalendar;
        use broscribe_ipc::{Call, Request};
        use broscribe_platform::fakes::{FakeMicUsageMonitor, FakeWindowInspector};
        use chrono::{TimeDelta, Utc};

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let starts = Utc::now() + TimeDelta::minutes(2);
        let account = remote_ref('a');
        let mut accounts = remote_fixture(starts);
        accounts.allow_google_authority = true;
        let event = &mut accounts.caches.get_mut(&account).unwrap().events[0];
        event.occurrence_id = Some(starts.to_rfc3339());
        event.app = Some("teams".into());
        let id = event.recording_policy_id().unwrap();
        let daemon = calendar_policy_daemon(tmp.path(), Arc::new(accounts), "off");
        daemon
            .start_detection(
                Box::new(FakeMicUsageMonitor::new(vec![
                    broscribe_platform::MicUser {
                        pid: 42,
                        bundle_id: Some("com.microsoft.teams2".into()),
                        ..Default::default()
                    },
                ])),
                Box::new(FakeWindowInspector::default()),
                Box::new(FakeClock::new()),
            )
            .unwrap();

        std::fs::write(data.join("config.toml"), "[broken\n").unwrap();
        daemon
            .handle(Request::new(Call::DetectReload))
            .await
            .outcome
            .unwrap();

        let saved = daemon
            .handle(Request::new(Call::CalendarPolicyOverride {
                event_id: id.clone(),
                policy: EventRecordingPolicy::Auto,
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(saved["effective_policy"], "ask");
        assert_eq!(saved["policy_label"], "Will ask before recording");

        let agenda: UpcomingCalendar = serde_json::from_value(
            daemon
                .handle(Request::new(Call::CalendarUpcoming {
                    include_active: false,
                    include_today: false,
                    limit: 10,
                    library: None,
                }))
                .await
                .outcome
                .unwrap(),
        )
        .unwrap();
        let item = agenda
            .events
            .iter()
            .find(|event| event.event_id.as_deref() == Some(id.as_str()))
            .unwrap();
        assert_eq!(item.effective_policy, Some(EventRecordingPolicy::Ask));

        crate::detection::tick(&daemon).await;
        assert_eq!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .state("teams"),
            DetectState::Asking
        );

        std::fs::write(
            data.join("config.toml"),
            "[detect.policies]\nteams = \"off\"\n",
        )
        .unwrap();
        daemon
            .handle(Request::new(Call::DetectReload))
            .await
            .outcome
            .unwrap();
        let recovered: UpcomingCalendar = serde_json::from_value(
            daemon
                .handle(Request::new(Call::CalendarUpcoming {
                    include_active: false,
                    include_today: false,
                    limit: 10,
                    library: None,
                }))
                .await
                .outcome
                .unwrap(),
        )
        .unwrap();
        let item = recovered
            .events
            .iter()
            .find(|event| event.event_id.as_deref() == Some(id.as_str()))
            .unwrap();
        assert_eq!(item.effective_policy, Some(EventRecordingPolicy::Auto));
    }

    #[tokio::test]
    async fn calendar_off_held_early_join_reports_never_and_explicit_policy_rearms_the_call() {
        calendar_off_held_early_join(false, None).await;
    }

    #[tokio::test]
    async fn calendar_never_saved_during_an_off_held_call_latches_ignored() {
        calendar_off_held_early_join(true, None).await;
        calendar_off_held_early_join(true, Some(IntegrationId::SystemCalendar)).await;
    }

    async fn calendar_off_held_early_join(
        exclude_call: bool,
        failed_source: Option<IntegrationId>,
    ) {
        use broscribe_core::{calendar::EventRecordingPolicy, fsutil};
        use broscribe_detect::{Clock as _, DetectState, FakeClock, Rearm};
        use broscribe_integrations::upcoming::{UpcomingCalendar, set_event_policy};
        use broscribe_ipc::{Call, Request};
        use broscribe_platform::{
            MicUser,
            fakes::{FakeMicUsageMonitor, FakeWindowInspector},
        };
        use chrono::{TimeDelta, Utc};

        // 1. Joining an off-app call before the 5-minute window latches OffHeld;
        // once the occurrence enters the window, no recording starts and the
        // agenda reports "Won’t record automatically" for that hold.
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let clock = FakeClock::new();
        let now: chrono::DateTime<Utc> = clock.wall().into();
        let starts = now + TimeDelta::minutes(10);
        let mut accounts = remote_fixture(now);
        let stamp = GoogleCalendarStamp {
            generation: 7,
            selection_generation: 11,
        };
        accounts.caches.clear();
        lock(&accounts.accounts).clear();
        accounts.allow_google_authority = true;
        accounts.google_authority = Some(stamp);

        let dir = broscribe_integrations::account_dir(&data, IntegrationId::Google);
        std::fs::create_dir_all(&dir).unwrap();
        fsutil::write_json_atomic(
            &dir.join("state.json"),
            &AccountState {
                generation: stamp.generation,
                selection_generation: stamp.selection_generation,
                status: AccountStatus::Active,
                ..Default::default()
            },
        )
        .unwrap();
        let mut event = broscribe_integrations::CalendarEvent {
            id: "ev-early".into(),
            integration: IntegrationId::Google,
            title: Some("Early join".into()),
            start: starts,
            end: starts + TimeDelta::minutes(30),
            join_links: Vec::new(),
            app: Some("teams".into()),
            attendees: Vec::new(),
            account_generation: None,
            remote: None,
            google: Some(stamp),
            ical_uid: Some("uid-early".into()),
            series_id: None,
            occurrence_id: Some(starts.to_rfc3339()),
        };
        let id = event.recording_policy_id().unwrap();
        CalendarCache {
            events: vec![event.clone()],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();
        set_event_policy(&data, &id, EventRecordingPolicy::Auto, true).unwrap();

        let accounts = Arc::new(accounts);
        let daemon = calendar_policy_daemon(tmp.path(), accounts.clone(), "off");
        daemon
            .start_detection(
                Box::new(FakeMicUsageMonitor::new(vec![MicUser {
                    pid: 42,
                    bundle_id: Some("com.microsoft.teams2".into()),
                    ..Default::default()
                }])),
                Box::new(FakeWindowInspector::default()),
                Box::new(clock),
            )
            .unwrap();
        crate::detection::tick(&daemon).await;
        assert!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .is_off_held("teams")
        );

        // Shift start into the 5-minute matching window while keeping the same occurrence ID.
        event.start = now + TimeDelta::minutes(2);
        event.end = now + TimeDelta::minutes(32);
        CalendarCache {
            events: vec![event.clone()],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();
        crate::detection::tick(&daemon).await;
        assert_eq!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .state("teams"),
            DetectState::Idle
        );
        let agenda: UpcomingCalendar = serde_json::from_value(
            daemon
                .handle(Request::new(Call::CalendarUpcoming {
                    include_active: false,
                    include_today: false,
                    limit: 10,
                    library: None,
                }))
                .await
                .outcome
                .unwrap(),
        )
        .unwrap();
        let row = agenda
            .events
            .iter()
            .find(|e| e.event_id.as_deref() == Some(id.as_str()))
            .unwrap();
        assert!(row.meeting_app_detected);
        assert_eq!(row.effective_policy, Some(EventRecordingPolicy::Never));
        assert_eq!(row.policy_label, "Won’t record automatically");

        if exclude_call {
            // A successful Never save takes effect for this hold, even if a
            // subsequent write replaces it before the detector polls again.
            *lock(&accounts.calendar_failure) = failed_source;
            let saved = daemon
                .handle(Request::new(Call::CalendarPolicyOverride {
                    event_id: id.clone(),
                    policy: EventRecordingPolicy::Never,
                }))
                .await
                .outcome
                .unwrap();
            if failed_source.is_some() {
                assert!(saved["effective_policy"].is_null());
                *lock(&accounts.calendar_failure) = None;
            } else {
                assert_eq!(saved["effective_policy"], "never");
            }
            assert_eq!(
                lock(&daemon.shared.detector)
                    .as_ref()
                    .unwrap()
                    .state("teams"),
                DetectState::Ignored
            );
        }

        let saved = daemon
            .handle(Request::new(Call::CalendarPolicyOverride {
                event_id: id.clone(),
                policy: EventRecordingPolicy::Auto,
            }))
            .await
            .outcome
            .unwrap();
        if exclude_call {
            assert_eq!(saved["effective_policy"], "never");
        } else {
            assert!(saved["effective_policy"].is_null());
        }
        assert_eq!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .pending_rearm("teams")
                .cloned(),
            (!exclude_call).then(|| Rearm::Occurrence(vec![id.clone()]))
        );
        if exclude_call {
            broscribe_core::config::Config::update(&data, |config| {
                config.detect.policies.insert("teams".into(), "auto".into());
                Ok(())
            })
            .unwrap();
            daemon
                .handle(Request::new(Call::DetectReload))
                .await
                .outcome
                .unwrap();
            // Once the occurrence has disappeared, the app rule still
            // cannot restart the call on the same microphone hold.
            CalendarCache::default()
                .save_private(&dir.join("calendar.json"))
                .unwrap();
        }
        crate::detection::tick(&daemon).await;
        assert_eq!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .state("teams"),
            if exclude_call {
                DetectState::Ignored
            } else {
                DetectState::Active
            }
        );
    }

    #[tokio::test]
    async fn calendar_off_held_rearms_across_nonmatching_tab_and_mic_debounce() {
        use broscribe_core::{calendar::EventRecordingPolicy, fsutil};
        use broscribe_detect::{Clock as _, DetectState, FakeClock, Rearm};
        use broscribe_integrations::upcoming::{UpcomingCalendar, set_event_policy};
        use broscribe_ipc::{Call, Request};
        use broscribe_platform::{
            MicUsageMonitor, MicUser, WindowInfo, WindowInspector, fakes::FakeMicUsageMonitor,
        };
        use chrono::{TimeDelta, Utc};
        use std::time::Duration;

        struct SharedMic(Arc<FakeMicUsageMonitor>);
        impl MicUsageMonitor for SharedMic {
            fn mic_users(&self) -> broscribe_platform::Result<Vec<MicUser>> {
                self.0.mic_users()
            }
        }
        struct SharedWindows(Arc<Mutex<Vec<WindowInfo>>>);
        impl WindowInspector for SharedWindows {
            fn windows(&self) -> broscribe_platform::Result<Vec<WindowInfo>> {
                Ok(lock(&self.0).clone())
            }
        }
        struct SharedClock(Arc<FakeClock>);
        impl broscribe_detect::Clock for SharedClock {
            fn now(&self) -> std::time::Instant {
                self.0.now()
            }
            fn wall(&self) -> std::time::SystemTime {
                self.0.wall()
            }
        }

        // Case 1: OffHeld on a browser rule (`meet`) survives a non-matching tab
        // while `mic_held == true`, keeps `effective_policy: "never"`, and
        // still rearms on an explicit Auto save.
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let clock = Arc::new(FakeClock::new());
        let now: chrono::DateTime<Utc> = clock.wall().into();
        let starts = now + TimeDelta::minutes(10);
        let mut accounts = remote_fixture(now);
        let stamp = GoogleCalendarStamp {
            generation: 7,
            selection_generation: 11,
        };
        accounts.caches.clear();
        lock(&accounts.accounts).clear();
        accounts.allow_google_authority = true;
        accounts.google_authority = Some(stamp);

        let dir = broscribe_integrations::account_dir(&data, IntegrationId::Google);
        std::fs::create_dir_all(&dir).unwrap();
        fsutil::write_json_atomic(
            &dir.join("state.json"),
            &AccountState {
                generation: stamp.generation,
                selection_generation: stamp.selection_generation,
                status: AccountStatus::Active,
                ..Default::default()
            },
        )
        .unwrap();
        let mut event = broscribe_integrations::CalendarEvent {
            id: "ev-meet-tab".into(),
            integration: IntegrationId::Google,
            title: Some("Browser sync".into()),
            start: starts,
            end: starts + TimeDelta::minutes(30),
            join_links: Vec::new(),
            app: Some("meet".into()),
            attendees: Vec::new(),
            account_generation: None,
            remote: None,
            google: Some(stamp),
            ical_uid: Some("uid-meet-tab".into()),
            series_id: None,
            occurrence_id: Some(starts.to_rfc3339()),
        };
        let meet_id = event.recording_policy_id().unwrap();
        CalendarCache {
            events: vec![event.clone()],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();

        let daemon = calendar_policy_daemon(tmp.path(), Arc::new(accounts), "off");
        broscribe_core::config::Config::update(&data, |config| {
            config.detect.policies.insert("meet".into(), "off".into());
            Ok(())
        })
        .unwrap();
        let mic = Arc::new(FakeMicUsageMonitor::new(vec![MicUser {
            pid: 42,
            bundle_id: Some("com.google.Chrome".into()),
            ..Default::default()
        }]));
        let windows = Arc::new(Mutex::new(vec![WindowInfo {
            pid: 42,
            app: "Google Chrome".into(),
            bundle_id: Some("com.google.Chrome".into()),
            title: Some("Meet - Browser sync".into()),
        }]));
        daemon
            .start_detection(
                Box::new(SharedMic(mic.clone())),
                Box::new(SharedWindows(windows.clone())),
                Box::new(SharedClock(clock.clone())),
            )
            .unwrap();
        crate::detection::tick(&daemon).await;
        assert!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .is_off_held("meet")
        );

        // Enter the 5-minute window and switch Chrome to a non-matching tab while holding the mic.
        event.start = now + TimeDelta::minutes(2);
        event.end = now + TimeDelta::minutes(32);
        let mut other = event.clone();
        other.id = "ev-other-tab".into();
        other.ical_uid = Some("uid-other-tab".into());
        other.start = starts;
        other.end = starts + TimeDelta::minutes(30);
        let other_id = other.recording_policy_id().unwrap();
        CalendarCache {
            events: vec![event.clone(), other.clone()],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();
        *lock(&windows) = vec![WindowInfo {
            pid: 42,
            app: "Google Chrome".into(),
            bundle_id: Some("com.google.Chrome".into()),
            title: Some("Inbox - Browser".into()),
        }];
        clock.advance(Duration::from_secs(1));
        crate::detection::tick(&daemon).await;

        // A hidden tab can start on return after an app-rule upgrade.
        // Reverting the rule cancels that pending change.
        for policy in ["off", "auto", "off"] {
            broscribe_core::config::Config::update(&data, |config| {
                config.detect.policies.insert("meet".into(), policy.into());
                Ok(())
            })
            .unwrap();
            daemon.reclassify(crate::detection::reload).await.unwrap();
            crate::detection::tick(&daemon).await;
            let agenda: UpcomingCalendar = serde_json::from_value(
                daemon
                    .handle(Request::new(Call::CalendarUpcoming {
                        include_active: false,
                        include_today: false,
                        limit: 10,
                        library: None,
                    }))
                    .await
                    .outcome
                    .unwrap(),
            )
            .unwrap();
            let row = agenda
                .events
                .iter()
                .find(|e| e.event_id.as_deref() == Some(meet_id.as_str()))
                .unwrap();
            assert!(!row.meeting_app_detected);
            if policy == "auto" {
                assert_eq!(row.effective_policy, None);
                assert_eq!(row.policy_label, "Recording policy unconfirmed");
            } else {
                assert_eq!(row.effective_policy, Some(EventRecordingPolicy::Never));
                assert_eq!(row.policy_label, "Won’t record automatically");
            }
        }

        let saved = daemon
            .handle(Request::new(Call::CalendarPolicyOverride {
                event_id: meet_id.clone(),
                policy: EventRecordingPolicy::Auto,
            }))
            .await
            .outcome
            .unwrap();
        assert!(saved["effective_policy"].is_null(), "{saved}");
        assert_eq!(saved["policy_label"], "Recording policy unconfirmed");
        let held = || {
            let detector = lock(&daemon.shared.detector);
            let detector = detector.as_ref().unwrap();
            (
                detector.state("meet"),
                detector.pending_rearm("meet").cloned(),
            )
        };
        assert_eq!(
            held(),
            (
                DetectState::Idle,
                Some(Rearm::Occurrence(vec![meet_id.clone()]))
            )
        );

        daemon
            .handle(Request::new(Call::CalendarPolicyOverride {
                event_id: other_id.clone(),
                policy: EventRecordingPolicy::Never,
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(
            held(),
            (
                DetectState::Idle,
                Some(Rearm::Occurrence(vec![meet_id.clone()]))
            )
        );

        // While the browser tab is hidden, the cache changes which
        // occurrence matches. A complete qualifying poll must reject B.
        other.start = event.start;
        other.end = event.end;
        set_event_policy(&data, &other_id, EventRecordingPolicy::Auto, true).unwrap();
        CalendarCache {
            events: vec![other],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();
        crate::detection::tick(&daemon).await;
        assert_eq!(
            held(),
            (
                DetectState::Idle,
                Some(Rearm::Occurrence(vec![meet_id.clone()]))
            )
        );

        lock(&windows)[0].title = Some("Meet - Browser sync".into());
        crate::detection::tick(&daemon).await;
        assert_eq!(held(), (DetectState::Idle, None));

        CalendarCache {
            events: vec![event.clone()],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();
        crate::detection::tick(&daemon).await;
        assert_eq!(held(), (DetectState::Idle, None));

        daemon
            .handle(Request::new(Call::CalendarPolicyOverride {
                event_id: meet_id.clone(),
                policy: EventRecordingPolicy::Auto,
            }))
            .await
            .outcome
            .unwrap();
        std::fs::write(dir.join("calendar.json"), b"broken cache").unwrap();
        crate::detection::tick(&daemon).await;
        assert_eq!(
            held(),
            (DetectState::Idle, Some(Rearm::Occurrence(vec![meet_id])))
        );

        CalendarCache {
            events: vec![event.clone()],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();
        crate::detection::tick(&daemon).await;
        assert_eq!(held(), (DetectState::Active, None));

        // Case 2: OffHeld during the <20s mic-release debounce still rearms on
        // an explicit Auto save, so re-acquiring the mic starts on the next tick.
        let mut teams_event = event.clone();
        teams_event.id = "ev-teams-debounce".into();
        teams_event.app = Some("teams".into());
        teams_event.ical_uid = Some("uid-teams-debounce".into());
        teams_event.start = now + TimeDelta::minutes(10);
        teams_event.end = now + TimeDelta::minutes(40);
        teams_event.occurrence_id = Some(teams_event.start.to_rfc3339());
        let teams_id = teams_event.recording_policy_id().unwrap();
        CalendarCache {
            events: vec![teams_event.clone()],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();
        mic.set(vec![MicUser {
            pid: 99,
            bundle_id: Some("com.microsoft.teams2".into()),
            ..Default::default()
        }]);
        clock.advance(Duration::from_secs(1));
        crate::detection::tick(&daemon).await;
        assert!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .is_off_held("teams")
        );

        // Release mic for 5s (<20s debounce) while occurrence enters the matching window.
        mic.set(Vec::new());
        crate::detection::tick(&daemon).await;
        teams_event.start = now + TimeDelta::minutes(2);
        teams_event.end = now + TimeDelta::minutes(32);
        CalendarCache {
            events: vec![teams_event],
        }
        .save_private(&dir.join("calendar.json"))
        .unwrap();
        clock.advance(Duration::from_secs(5));
        crate::detection::tick(&daemon).await;
        assert!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .is_off_held("teams")
        );

        let saved = daemon
            .handle(Request::new(Call::CalendarPolicyOverride {
                event_id: teams_id.clone(),
                policy: EventRecordingPolicy::Auto,
            }))
            .await
            .outcome
            .unwrap();
        assert!(saved["effective_policy"].is_null());
        assert_eq!(saved["policy_label"], "Recording policy unconfirmed");
        assert_eq!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .pending_rearm("teams")
                .cloned(),
            Some(Rearm::Occurrence(vec![teams_id.clone()]))
        );
        crate::detection::tick(&daemon).await;
        assert_eq!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .pending_rearm("teams")
                .cloned(),
            Some(Rearm::Occurrence(vec![teams_id.clone()]))
        );

        mic.set(vec![MicUser {
            pid: 99,
            bundle_id: Some("com.microsoft.teams2".into()),
            ..Default::default()
        }]);
        clock.advance(Duration::from_secs(1));
        crate::detection::tick(&daemon).await;
        assert_eq!(
            lock(&daemon.shared.detector)
                .as_ref()
                .unwrap()
                .state("teams"),
            DetectState::Active
        );
    }

    #[tokio::test]
    async fn daemon_account_authority_and_snapshots_never_swap_equal_account_calendar_generations()
    {
        use broscribe_ipc::{Call, Request};
        let tmp = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now();
        let accounts = Arc::new(remote_fixture(now));
        let maintenance = Arc::new(AccountMaintenance::new(
            tmp.path().join("data"),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        ));
        maintenance.install(accounts.clone());
        let daemon = Daemon::new(
            crate::DaemonConfig::new(
                tmp.path().join("library"),
                tmp.path().join("data"),
                tmp.path().join("cache"),
                crate::WorkerCommand::new("/bin/false"),
            ),
            Arc::new(Engine),
            Arc::new(broscribe_platform::fakes::FakeProcessProbe::new(
                std::process::id(),
            )),
            Arc::new(
                broscribe_core::maintenance::ModeLease::acquire(
                    &tmp.path().join("data"),
                    broscribe_core::maintenance::ModeLease::DEFAULT_WAIT,
                )
                .unwrap(),
            ),
        )
        .unwrap();
        daemon.set_integrations(maintenance.clone());
        for handle in ['a', 'b'] {
            let result = daemon
                .handle(Request::new(Call::MicrosoftCalendarAuthority {
                    account: remote_ref(handle),
                }))
                .await
                .outcome
                .unwrap();
            assert_eq!(
                result["authority"]["account"]["account_id"],
                remote_ref(handle).account_id.as_str()
            );
            assert_eq!(
                result["authority"]["selected_calendars"]
                    .as_array()
                    .unwrap()
                    .len(),
                1
            );
        }
        let ids = || {
            maintenance
                .remote_calendar_events()
                .unwrap()
                .cache
                .events
                .into_iter()
                .map(|event| event.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(), ["event-a", "event-b"]);
        // Latest transient outcomes do not revoke the last successful read.
        lock(&accounts.accounts)
            .get_mut(&remote_ref('a'))
            .unwrap()
            .target_results[0]
            .outcome = broscribe_integrations::CalendarTargetOutcome::Error {
            code: "transient".into(),
        };
        assert_eq!(ids(), ["event-a", "event-b"]);
        lock(&accounts.authorities).remove(&remote_ref('a'));
        assert_eq!(ids(), ["event-b"]);
        lock(&accounts.authorities).insert(
            remote_ref('a'),
            AccountAuthority {
                account: remote_ref('a'),
                generation: 7,
                selection_generation: 12,
                selected_calendars: vec![own_target("same-id")],
            },
        );
        assert_eq!(ids(), ["event-b"]);
        let missing = daemon
            .handle(Request::new(Call::MicrosoftCalendarAuthority {
                account: remote_ref('d'),
            }))
            .await
            .outcome
            .unwrap();
        assert!(missing["authority"].is_null());
        let blocked = daemon
            .handle(Request::new(Call::MicrosoftCalendarAuthority {
                account: remote_ref('c'),
            }))
            .await
            .outcome
            .unwrap();
        assert!(blocked["authority"].is_null());
        let notification_id = format!(
            "integration-reauth-microsoft-graph-{}",
            remote_ref('b').account_id
        );
        daemon.shared.notify(NotificationRequest {
            notice: None,
            id: notification_id.clone(),
            title: "Sign-in required".into(),
            body: "Synthetic account".into(),
            actions: vec![broscribe_ipc::NotificationButton {
                id: "open".into(),
                label: "Sign in".into(),
            }],
            meeting_id: None,
        });
        let result = daemon
            .handle(Request::new(Call::NotificationAction {
                notification_id,
                action: "open".into(),
            }))
            .await
            .outcome
            .unwrap();
        assert_eq!(
            result["integration"],
            format!("microsoft-graph/{}", remote_ref('b').account_id)
        );
    }

    /// IN09: a requested Google sync through the agent keeps the service's own code and
    /// fixed guidance (here `trust_store_unavailable` from the real service with an
    /// unreadable trust store), never a configuration message, a token or a browser.
    #[test]
    fn a_requested_sync_keeps_the_services_sanitized_code_and_message() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(
            tmp.path().join("config.toml"),
            "[integration.google]\nclient_id=\"synthetic-client\"\n",
        )
        .unwrap();
        let account = broscribe_integrations::account_dir(tmp.path(), IntegrationId::Google);
        std::fs::create_dir_all(&account).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &account.join("state.json"),
            &broscribe_integrations::AccountState {
                generation: 1,
                status: broscribe_integrations::AccountStatus::Active,
                client_id: Some("synthetic-client".into()),
                native_calendar_ids: vec!["synthetic-work".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let secrets = Arc::new(broscribe_platform::fakes::FakeSecretStore::default());
        secrets
            .set(
                &broscribe_integrations::tokens_secret_key(IntegrationId::Google),
                r#"{"access_token":"synthetic-token-marker","expires_at":4102444800}"#,
            )
            .unwrap();
        let browser = Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default());
        let maintenance =
            AccountMaintenance::new(tmp.path().to_path_buf(), secrets, browser.clone())
                .with_trust_store(Arc::new(
                    broscribe_platform::fakes::FakeTrustStore::default(),
                ));
        maintenance.reload().unwrap();
        let error = maintenance.sync(Some("google"), true).unwrap_err();
        assert_eq!(error.code, "trust_store_unavailable");
        assert!(error.message.contains("trust store"), "{error}");
        assert!(!error.message.contains("configuration"), "{error}");
        assert!(!error.message.contains("synthetic-token-marker"), "{error}");
        assert!(browser.opened.lock().unwrap().is_empty());
    }

    #[test]
    fn calendar_sign_in_notice_uses_the_calendar_sentence() {
        let notice = sign_in_notice(broscribe_integrations::ReauthNotification {
            integration: IntegrationId::Google,
            message: "Sign in to Google to keep calendar sync.".into(),
            account: None,
        });
        let title = if broscribe_platform_native::NativePlatform::host_platform()
            == broscribe_platform::HostPlatform::MacOs
        {
            "Sign-In Required"
        } else {
            "Sign-in required"
        };
        assert_eq!(notice.title, title);
        assert_eq!(notice.body, "Sign in to Google to keep calendar sync.");
        assert_eq!(
            notice.notice,
            Some(NoticeKind::SignIn {
                provider: "Google".into(),
                account: false
            })
        );

        let account = sign_in_notice(broscribe_integrations::ReauthNotification {
            integration: IntegrationId::MicrosoftGraph,
            message: "Sign in to restore this Microsoft account's access.".into(),
            account: Some(remote_ref('a')),
        });
        assert_eq!(
            account.notice,
            Some(NoticeKind::SignIn {
                provider: "Microsoft".into(),
                account: true
            })
        );
    }

    /// An explicit Google sync through the agent says that Google needs sign-in, with the
    /// code the service gives without the agent, instead of an empty success. Unqualified
    /// maintenance, forced or not, still skips the inactive source. No browser opens.
    #[test]
    fn an_explicit_google_sync_reports_sign_in_but_maintenance_skips_it() {
        use broscribe_integrations::AccountStatus;
        for (status, code) in [
            (AccountStatus::ReauthRequired, "reauth_required"),
            (AccountStatus::SignedOut, "signed_out"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            std::fs::write(
                tmp.path().join("config.toml"),
                "[integration.google]\nclient_id=\"synthetic-client\"\n",
            )
            .unwrap();
            let account = broscribe_integrations::account_dir(tmp.path(), IntegrationId::Google);
            std::fs::create_dir_all(&account).unwrap();
            broscribe_core::fsutil::write_json_atomic(
                &account.join("state.json"),
                &broscribe_integrations::AccountState {
                    generation: 2,
                    status,
                    client_id: Some("synthetic-client".into()),
                    native_calendar_ids: vec!["synthetic-work".into()],
                    ..Default::default()
                },
            )
            .unwrap();
            let browser = Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default());
            let maintenance = AccountMaintenance::new(
                tmp.path().to_path_buf(),
                Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
                browser.clone(),
            );
            maintenance.reload().unwrap();
            let error = maintenance.sync(Some("google"), true).unwrap_err();
            assert_eq!(error.code, code);
            assert!(maintenance.sync(None, false).unwrap().is_empty());
            assert!(maintenance.sync(None, true).unwrap().is_empty());
            assert!(browser.opened.lock().unwrap().is_empty());
        }
    }

    /// One provider-wide account whose every read fails with `error`.
    struct ErringAccounts(fn() -> broscribe_integrations::IntegrationError);
    impl AccountService for ErringAccounts {
        no_remote_accounts!();
        fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
            Ok(())
        }
        fn state(
            &self,
            id: IntegrationId,
        ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
            Ok(broscribe_integrations::AccountState {
                status: if id == IntegrationId::Google {
                    broscribe_integrations::AccountStatus::Active
                } else {
                    broscribe_integrations::AccountStatus::SignedOut
                },
                ..Default::default()
            })
        }
        fn sync_calendar(
            &self,
            _: IntegrationId,
            _: chrono::DateTime<chrono::Utc>,
            _: chrono::DateTime<chrono::Utc>,
        ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure> {
            Err((self.0)().into())
        }
        no_native_calendar!();
        fn google_authority(&self) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
            panic!("sync maintenance never asks for the Google snapshot authority")
        }
    }

    #[test]
    fn sync_failures_report_their_own_code_without_local_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let maintenance = |error: fn() -> broscribe_integrations::IntegrationError| {
            let maintenance = AccountMaintenance::new(
                tmp.path().to_path_buf(),
                Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
                Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
            );
            maintenance.install(Arc::new(ErringAccounts(error)));
            maintenance
        };
        let reauth = maintenance(|| {
            broscribe_integrations::IntegrationError::ReauthRequired("google".into())
        })
        .sync(Some("google"), true)
        .unwrap_err();
        assert_eq!(reauth.code, "reauth_required");
        assert!(reauth.message.contains("sign-in required"), "{reauth}");
        // A forced report keeps every row; a storage failure's row names no file.
        let rows = maintenance(|| {
            broscribe_integrations::IntegrationError::Core(broscribe_core::Error::io_at(
                std::path::Path::new("/synthetic/private/google/state.json"),
                std::io::Error::other("synthetic"),
            ))
        })
        .sync(None, true)
        .unwrap();
        let rows = serde_json::to_value(rows).unwrap();
        assert_eq!(rows[0]["integration"], "google");
        assert_eq!(rows[0]["error"]["code"], "io");
        assert!(!rows.to_string().contains("/synthetic/private"), "{rows}");
    }

    /// IN19: an unchanged session snapshot is not rewritten every maintenance pass (no
    /// replacement file, no sync); a changed one is replaced at once.
    #[test]
    #[cfg(unix)]
    fn an_unchanged_session_snapshot_is_not_rewritten() {
        use std::os::unix::fs::MetadataExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let session = broscribe_capture::journal::JournalWriter::create(
            tmp.path(),
            "session",
            Default::default(),
            2.0,
            std::process::id(),
        )
        .unwrap()
        .dir()
        .to_owned();
        let now = chrono::Utc::now();
        let event = |id: &str| broscribe_integrations::CalendarEvent {
            id: id.into(),
            integration: IntegrationId::MicrosoftGraph,
            title: Some("Synthetic sync".into()),
            start: now,
            end: now + chrono::Duration::hours(1),
            join_links: Vec::new(),
            app: None,
            attendees: Vec::new(),
            account_generation: None,
            google: None,
            remote: None,
            ical_uid: None,
            series_id: None,
            occurrence_id: None,
        };
        let live = LiveCalendars::default();
        let mut cal_mark = None;
        let mut write = |events| {
            write_session_calendar(tmp.path(), &session, now, &live, events, &mut cal_mark)
                .unwrap();
            std::fs::metadata(session.join("calendar.json"))
                .unwrap()
                .ino()
        };
        let first = write(vec![event("a")]);
        assert_eq!(write(vec![event("a")]), first);
        assert_ne!(write(vec![event("a"), event("b")]), first);
    }

    #[test]
    fn r66_session_calendar_preserves_unlisted_and_changed_file() {
        let tmp = tempfile::tempdir().unwrap();
        let session = tmp.path().join("session");
        std::fs::create_dir_all(&session).unwrap();
        let now = chrono::Utc::now();
        let live = LiveCalendars::default();
        let cal_path = session.join("calendar.json");
        let restored = br#"{"restored":true}"#;
        std::fs::write(&cal_path, restored).unwrap();
        let mut cal_mark = None;
        let err =
            write_session_calendar(tmp.path(), &session, now, &live, Vec::new(), &mut cal_mark);
        assert!(err.is_err(), "must not overwrite unlisted calendar.json");
        assert_eq!(std::fs::read(&cal_path).unwrap(), restored);
        assert!(!broscribe_core::cleanup::journal_proof_path(&cal_path).exists());
    }

    /// The recording window lists the matching event's invitees as expected
    /// names: a name or, without one, the e-mail; nobody without a single
    /// matching event.
    #[test]
    fn expected_roster_lists_the_matching_events_invitees() {
        let now = chrono::Utc::now();
        let attendee =
            |name: Option<&str>, email: Option<&str>, is_self| broscribe_integrations::Attendee {
                name: name.map(Into::into),
                email: email.map(Into::into),
                is_self,
            };
        let event = broscribe_integrations::CalendarEvent {
            id: "e".into(),
            integration: IntegrationId::Google,
            title: Some("Synthetic sync".into()),
            start: now - chrono::Duration::minutes(5),
            end: now + chrono::Duration::hours(1),
            join_links: Vec::new(),
            app: None,
            attendees: vec![
                attendee(Some("Iris Vale"), Some("iris@example.test"), false),
                attendee(None, Some(" noor@example.test "), false),
                attendee(Some("Owner"), None, true),
                attendee(None, None, false),
            ],
            account_generation: None,
            google: Some(broscribe_core::calendar::GoogleCalendarStamp {
                generation: 1,
                selection_generation: 1,
            }),
            remote: None,
            ical_uid: None,
            series_id: None,
            occurrence_id: None,
        };
        let matched = |events: &[&broscribe_integrations::CalendarEvent], start, app| {
            let events = events.iter().map(|event| (*event).clone()).collect();
            let cache = broscribe_integrations::CalendarCache { events };
            matching_event(cache, start, start + chrono::Duration::seconds(30), app)
        };
        let minutes = chrono::Duration::minutes;
        let roster = expected_roster(&matched(&[&event], now, None).unwrap());
        let member = |name: &str, email: Option<&str>, is_self| broscribe_readers::RosterMember {
            name: name.into(),
            email: email.map(Into::into),
            is_self,
        };
        assert_eq!(
            roster,
            [
                member("Iris Vale", Some("iris@example.test"), false),
                member("noor@example.test", Some("noor@example.test"), false),
                member("Owner", None, true),
            ]
        );
        // A recording long after the event matches nothing.
        assert!(matched(&[&event], now + minutes(180), None).is_none());
        let other =
            |id: &str, start, length, app: Option<&str>| broscribe_integrations::CalendarEvent {
                id: id.into(),
                start,
                end: start + minutes(length),
                app: app.map(Into::into),
                ..event.clone()
            };
        // Two equally good events: no single invitee list.
        let twin = other("twin", event.start, 65, None);
        assert!(matched(&[&event, &twin], now, None).is_none());
        // Joined a minute early, the next meeting is matched, not the one ending.
        let next = other("next", event.end, 60, None);
        let found = matched(&[&event, &next], event.end - minutes(1), None);
        assert_eq!(found.unwrap().id, "next");
        // One further off than 15 minutes is no match yet, alone or over a
        // meeting that is on, whatever its app.
        assert!(matched(&[&next], next.start - minutes(29), None).is_none());
        let short = other("short", now, 20, None);
        let later = other("later", now + minutes(25), 60, Some("zoom"));
        let found = matched(&[&short, &later], now, Some("zoom"));
        assert_eq!(found.unwrap().id, "short");
    }

    #[test]
    fn permanent_denied_microsoft_partial_and_denied_outcomes_do_not_retry_hourly() {
        use broscribe_integrations::{
            AccountSyncOutcome, CalendarTargetOutcome, CalendarTargetResult,
        };
        let tmp = tempfile::tempdir().unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
            .unwrap()
            .to_utc();
        let clock = Arc::new(Mutex::new(start));

        struct DeniedVsTransientAccounts {
            accounts: Mutex<BTreeMap<AccountRef, broscribe_integrations::MicrosoftAccount>>,
            attempts: Mutex<BTreeMap<AccountRef, usize>>,
            clock: Arc<Mutex<chrono::DateTime<chrono::Utc>>>,
        }
        impl AccountService for DeniedVsTransientAccounts {
            fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn state(
                &self,
                _: IntegrationId,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
                Ok(broscribe_integrations::AccountState::default())
            }
            fn sync_calendar(
                &self,
                _: IntegrationId,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure>
            {
                Ok(0)
            }
            no_native_calendar!();
            fn google_authority(
                &self,
            ) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
                Ok(None)
            }
            fn list_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                Ok(lock(&self.accounts).values().cloned().collect())
            }
            fn calendar_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                self.list_accounts()
            }
            fn keep_account_alive(&self, _: &AccountRef) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn sync_account(
                &self,
                account: &AccountRef,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync>
            {
                *lock(&self.attempts).entry(account.clone()).or_default() += 1;
                let now = *lock(&self.clock);
                let mut accounts = lock(&self.accounts);
                let state = accounts.get_mut(account).unwrap();
                state.last_sync = Some(now);
                // Simulate commit_account_sync bumping selection_generation on first denial.
                if *account == remote_ref('a') && state.selection_generation == 1 {
                    state.selection_generation = 2;
                }
                let outcome = if *account == remote_ref('b') {
                    AccountSyncOutcome::Denied
                } else if *account == remote_ref('d') {
                    AccountSyncOutcome::Available
                } else if *account == remote_ref('e') {
                    AccountSyncOutcome::NoSelection
                } else {
                    AccountSyncOutcome::Partial
                };
                Ok(broscribe_integrations::AccountCalendarSync {
                    account: account.clone(),
                    generation: state.generation,
                    selection_generation: state.selection_generation,
                    outcome,
                    targets: state.target_results.clone(),
                    routes: Vec::new(),
                    event_count: 1,
                })
            }
            fn account_authority(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<Option<AccountAuthority>> {
                Ok(None)
            }
            fn cached_account_calendar(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache> {
                Ok(Default::default())
            }
        }

        let make_account = |ch: char, targets: Vec<CalendarTargetResult>| {
            let account = remote_ref(ch);
            let mut base = remote_fixture(start)
                .accounts
                .into_inner()
                .unwrap()
                .remove(&remote_ref('a'))
                .unwrap();
            base.account = account.clone();
            base.generation = 1;
            base.selection_generation = 1;
            base.last_sync = None;
            base.access_error = None;
            base.target_results = targets;
            (account, base)
        };
        let mut map = BTreeMap::new();
        // A: Partial with Available + permanent Denied (NO transient route error)
        map.extend([make_account(
            'a',
            vec![
                CalendarTargetResult {
                    target: own_target("healthy"),
                    outcome: CalendarTargetOutcome::Available { event_count: 1 },
                },
                CalendarTargetResult {
                    target: own_target("revoked"),
                    outcome: CalendarTargetOutcome::Denied {
                        code: "forbidden".into(),
                    },
                },
            ],
        )]);
        // B: All routes permanently Denied
        map.extend([make_account(
            'b',
            vec![CalendarTargetResult {
                target: own_target("revoked"),
                outcome: CalendarTargetOutcome::Denied {
                    code: "insufficient_grant".into(),
                },
            }],
        )]);
        // C: Partial with a transient route error -> MUST still retry with exponential backoff!
        map.extend([make_account(
            'c',
            vec![
                CalendarTargetResult {
                    target: own_target("healthy"),
                    outcome: CalendarTargetOutcome::Available { event_count: 1 },
                },
                CalendarTargetResult {
                    target: own_target("flaky"),
                    outcome: CalendarTargetOutcome::Error {
                        code: "transient".into(),
                    },
                },
            ],
        )]);
        // D: healthy.
        map.extend([make_account('d', Vec::new())]);
        // E: signed in, no calendar selected yet.
        let (account, mut unselected) = make_account('e', Vec::new());
        unselected.selected_calendars.clear();
        map.insert(account, unselected);

        let svc = Arc::new(DeniedVsTransientAccounts {
            accounts: Mutex::new(map),
            attempts: Mutex::new(BTreeMap::new()),
            clock: clock.clone(),
        });
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(svc.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });
        let count = |ch: char| {
            lock(&svc.attempts)
                .get(&remote_ref(ch))
                .copied()
                .unwrap_or(0)
        };
        let tick = |minutes: i64| {
            *lock(&clock) = start + chrono::Duration::minutes(minutes);
            maintenance.sync(None, false).unwrap();
        };

        // Run ticks across nearly 24 hours: 0, 1, 2, 6, 14, 30, 62, 122, 182, 720, 1439 min.
        for mins in [0, 1, 2, 6, 14, 30, 62, 122, 182, 720, 1439] {
            tick(mins);
        }
        assert_eq!(
            count('a'),
            1,
            "partial-denied account must not retry hourly"
        );
        assert_eq!(count('b'), 1, "fully-denied account must not retry hourly");
        assert!(
            count('c') >= 8,
            "partial account with transient error must continue exponential retry (got {})",
            count('c')
        );
        assert_eq!(
            count('d'),
            7,
            "a healthy account syncs on every pass at least 15 minutes after its last"
        );
        assert_eq!(count('e'), 1, "nothing to read again without a selection");

        // At 24 hours (1440 min), the denial wait ends once for A and B.
        tick(1440);
        assert_eq!(count('a'), 2);
        assert_eq!(count('b'), 2);
        tick(1500);
        assert_eq!(count('a'), 2);
        assert_eq!(count('b'), 2);

        // Changing selection_generation immediately resets A's daily wait.
        lock(&svc.accounts)
            .get_mut(&remote_ref('a'))
            .unwrap()
            .selection_generation += 1;
        lock(&svc.accounts)
            .get_mut(&remote_ref('a'))
            .unwrap()
            .last_sync = None;
        tick(1501);
        assert_eq!(count('a'), 3);
        assert_eq!(count('b'), 2);

        // Explicit forced sync ignores daily wait for all accounts.
        maintenance.sync(Some("microsoft-graph"), true).unwrap();
        assert_eq!(count('a'), 4);
        assert_eq!(count('b'), 3);
    }

    #[test]
    fn permanent_denied_google_403_waits_for_daily_sync_and_resets_on_reselect_or_force() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
            .unwrap()
            .to_utc();
        let clock = Arc::new(Mutex::new(start));

        struct DeniedGoogle {
            calls: AtomicUsize,
            generation: AtomicU64,
            selection_generation: AtomicU64,
        }
        impl AccountService for DeniedGoogle {
            no_remote_accounts!();
            fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn state(
                &self,
                id: IntegrationId,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
                Ok(broscribe_integrations::AccountState {
                    status: if id == IntegrationId::Google {
                        AccountStatus::Active
                    } else {
                        AccountStatus::SignedOut
                    },
                    generation: self.generation.load(Ordering::SeqCst),
                    selection_generation: self.selection_generation.load(Ordering::SeqCst),
                    // deny_google_calendar clears last_sync to None!
                    last_sync: None,
                    ..Default::default()
                })
            }
            fn sync_calendar(
                &self,
                _: IntegrationId,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure>
            {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                // First denial transitions to Denied and bumps selection_generation 0 -> 1.
                if n == 0 {
                    self.selection_generation.store(1, Ordering::SeqCst);
                }
                let stamp = GoogleCalendarStamp {
                    generation: self.generation.load(Ordering::SeqCst),
                    selection_generation: self.selection_generation.load(Ordering::SeqCst),
                };
                Err(broscribe_integrations::CalendarSyncFailure {
                    error: broscribe_integrations::IntegrationError::Forbidden("google".into()),
                    denial_stamp: Some(stamp),
                })
            }
            no_native_calendar!();
            fn google_authority(
                &self,
            ) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
                Ok(None)
            }
        }

        let svc = Arc::new(DeniedGoogle {
            calls: AtomicUsize::new(0),
            generation: AtomicU64::new(1),
            selection_generation: AtomicU64::new(0),
        });
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(svc.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });
        let tick = |minutes: i64| {
            *lock(&clock) = start + chrono::Duration::minutes(minutes);
            maintenance.sync(None, false).unwrap();
            svc.calls.load(Ordering::SeqCst)
        };

        assert_eq!(tick(0), 1);
        for mins in [1, 2, 6, 60, 120, 720, 1439] {
            assert_eq!(
                tick(mins),
                1,
                "permanent Google 403 must not retry hourly (minute {mins})"
            );
        }
        // The denial wait ends at minute 1440.
        assert_eq!(tick(1440), 2);
        assert_eq!(tick(1500), 2);
        // Reselecting calendars bumps selection_generation -> immediate retry.
        svc.selection_generation.store(2, Ordering::SeqCst);
        assert_eq!(tick(1501), 3);
        assert_eq!(tick(1560), 3);
        // Explicit forced sync ignores daily wait.
        assert!(maintenance.sync(Some("google"), true).is_err());
        assert_eq!(svc.calls.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn concurrent_google_reselection_after_forbidden_is_not_suppressed_by_old_denial_cooldown() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        let tmp = tempfile::tempdir().unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
            .unwrap()
            .to_utc();
        let clock = Arc::new(Mutex::new(start));

        struct ConcurrentReselectGoogle {
            calls: AtomicUsize,
            generation: AtomicU64,
            selection_generation: AtomicU64,
            last_sync: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
            clock: Arc<Mutex<chrono::DateTime<chrono::Utc>>>,
        }
        impl AccountService for ConcurrentReselectGoogle {
            no_remote_accounts!();
            fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn state(
                &self,
                id: IntegrationId,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
                Ok(broscribe_integrations::AccountState {
                    status: if id == IntegrationId::Google {
                        AccountStatus::Active
                    } else {
                        AccountStatus::SignedOut
                    },
                    generation: self.generation.load(Ordering::SeqCst),
                    selection_generation: self.selection_generation.load(Ordering::SeqCst),
                    last_sync: *lock(&self.last_sync),
                    ..Default::default()
                })
            }
            fn sync_calendar(
                &self,
                _: IntegrationId,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure>
            {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Denial transaction commits selection_generation 0 -> 1 and clears last_sync.
                    let denied_stamp = GoogleCalendarStamp {
                        generation: self.generation.load(Ordering::SeqCst),
                        selection_generation: 1,
                    };
                    // Before AccountMaintenance records the failure cooldown, a concurrent
                    // reselection completes and advances selection_generation 1 -> 2.
                    self.selection_generation.store(2, Ordering::SeqCst);
                    *lock(&self.last_sync) = None;
                    return Err(broscribe_integrations::CalendarSyncFailure {
                        error: broscribe_integrations::IntegrationError::Forbidden("google".into()),
                        denial_stamp: Some(denied_stamp),
                    });
                }
                // The newly selected calendars (selection_generation == 2) succeed!
                assert_eq!(self.selection_generation.load(Ordering::SeqCst), 2);
                *lock(&self.last_sync) = Some(*lock(&self.clock));
                Ok(3)
            }
            no_native_calendar!();
            fn google_authority(
                &self,
            ) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
                Ok(None)
            }
        }

        let svc = Arc::new(ConcurrentReselectGoogle {
            calls: AtomicUsize::new(0),
            generation: AtomicU64::new(1),
            selection_generation: AtomicU64::new(0),
            last_sync: Mutex::new(None),
            clock: clock.clone(),
        });
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(svc.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });

        // Tick 0 hits Forbidden for selection 0->1 while reselection concurrently commits 2.
        *lock(&clock) = start;
        maintenance.sync(None, false).unwrap();
        assert_eq!(svc.calls.load(Ordering::SeqCst), 1);

        // Next tick (1 minute later): cooldown was tied to denied stamp (1, 1), NOT live
        // state (1, 2), so selection 2 is NOT suppressed and syncs immediately!
        *lock(&clock) = start + chrono::Duration::minutes(1);
        maintenance.sync(None, false).unwrap();
        assert_eq!(
            svc.calls.load(Ordering::SeqCst),
            2,
            "concurrently reselected Google calendars must sync on the next tick instead of waiting 24h"
        );
        // Once selection 2 synced, ticks within the next 15 minutes stay quiet.
        *lock(&clock) = start + chrono::Duration::minutes(15);
        maintenance.sync(None, false).unwrap();
        assert_eq!(svc.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn non_denial_errors_including_account_identity_unavailable_keep_exponential_backoff() {
        use broscribe_integrations::{
            AccountSyncOutcome, CalendarTargetOutcome, CalendarTargetResult, IntegrationError,
        };
        let tmp = tempfile::tempdir().unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
            .unwrap()
            .to_utc();
        let clock = Arc::new(Mutex::new(start));

        enum OutcomeSpec {
            Err(fn() -> IntegrationError),
            Sync(AccountSyncOutcome, Vec<CalendarTargetResult>),
        }

        struct ClassifiedAccounts {
            accounts: Mutex<BTreeMap<AccountRef, broscribe_integrations::MicrosoftAccount>>,
            specs: BTreeMap<AccountRef, OutcomeSpec>,
            attempts: Mutex<BTreeMap<AccountRef, usize>>,
            google_error: fn() -> IntegrationError,
            google_attempts: Mutex<usize>,
            clock: Arc<Mutex<chrono::DateTime<chrono::Utc>>>,
        }
        impl AccountService for ClassifiedAccounts {
            fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn state(
                &self,
                id: IntegrationId,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
                Ok(broscribe_integrations::AccountState {
                    status: if id == IntegrationId::Google {
                        AccountStatus::Active
                    } else {
                        AccountStatus::SignedOut
                    },
                    generation: 1,
                    selection_generation: 1,
                    last_sync: None,
                    ..Default::default()
                })
            }
            fn sync_calendar(
                &self,
                _: IntegrationId,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure>
            {
                *lock(&self.google_attempts) += 1;
                Err((self.google_error)().into())
            }
            no_native_calendar!();
            fn google_authority(
                &self,
            ) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
                Ok(None)
            }
            fn list_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                Ok(lock(&self.accounts).values().cloned().collect())
            }
            fn calendar_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                self.list_accounts()
            }
            fn keep_account_alive(&self, _: &AccountRef) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn sync_account(
                &self,
                account: &AccountRef,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync>
            {
                *lock(&self.attempts).entry(account.clone()).or_default() += 1;
                let now = *lock(&self.clock);
                let mut accounts = lock(&self.accounts);
                let state = accounts.get_mut(account).unwrap();
                match self.specs.get(account).unwrap() {
                    OutcomeSpec::Err(make) => Err(make()),
                    OutcomeSpec::Sync(outcome, targets) => {
                        state.last_sync = Some(now);
                        Ok(broscribe_integrations::AccountCalendarSync {
                            account: account.clone(),
                            generation: state.generation,
                            selection_generation: state.selection_generation,
                            outcome: *outcome,
                            targets: targets.clone(),
                            routes: Vec::new(),
                            event_count: 1,
                        })
                    }
                }
            }
            fn account_authority(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<Option<AccountAuthority>> {
                Ok(None)
            }
            fn cached_account_calendar(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache> {
                Ok(Default::default())
            }
        }

        let make_account = |ch: char| {
            let account = remote_ref(ch);
            let mut base = remote_fixture(start)
                .accounts
                .into_inner()
                .unwrap()
                .remove(&remote_ref('a'))
                .unwrap();
            base.account = account.clone();
            base.generation = 1;
            base.selection_generation = 1;
            base.last_sync = None;
            base.access_error = None;
            (account, base)
        };

        let mut accounts = BTreeMap::new();
        let mut specs = BTreeMap::new();
        // a: Top-level `account_identity_unavailable` (e.g. temporary /organization 503 during lazy refresh) -> Exponential!
        accounts.extend([make_account('a')]);
        specs.insert(
            remote_ref('a'),
            OutcomeSpec::Err(|| {
                IntegrationError::Core(broscribe_core::Error::Service {
                    code: "account_identity_unavailable",
                    message: "verified resource tenant is unavailable".into(),
                })
            }),
        );
        // b: Microsoft Partial with a Denied route AND an `account_identity_unavailable` route -> Exponential!
        accounts.extend([make_account('b')]);
        specs.insert(
            remote_ref('b'),
            OutcomeSpec::Sync(
                AccountSyncOutcome::Partial,
                vec![
                    CalendarTargetResult {
                        target: own_target("healthy"),
                        outcome: CalendarTargetOutcome::Available { event_count: 1 },
                    },
                    CalendarTargetResult {
                        target: own_target("revoked"),
                        outcome: CalendarTargetOutcome::Denied {
                            code: "forbidden".into(),
                        },
                    },
                    CalendarTargetResult {
                        target: own_target("org-503"),
                        outcome: CalendarTargetOutcome::Error {
                            code: "account_identity_unavailable".into(),
                        },
                    },
                ],
            ),
        );
        // c: Microsoft Partial with `invalid_provider_response` -> Exponential!
        accounts.extend([make_account('c')]);
        specs.insert(
            remote_ref('c'),
            OutcomeSpec::Sync(
                AccountSyncOutcome::Partial,
                vec![
                    CalendarTargetResult {
                        target: own_target("healthy"),
                        outcome: CalendarTargetOutcome::Available { event_count: 1 },
                    },
                    CalendarTargetResult {
                        target: own_target("bad-json"),
                        outcome: CalendarTargetOutcome::Error {
                            code: "invalid_provider_response".into(),
                        },
                    },
                ],
            ),
        );
        // d: Top-level local I/O error -> Exponential!
        accounts.extend([make_account('d')]);
        specs.insert(
            remote_ref('d'),
            OutcomeSpec::Err(|| {
                IntegrationError::Core(broscribe_core::Error::io_at(
                    std::path::Path::new("/synthetic/calendar.json"),
                    std::io::Error::other("synthetic io"),
                ))
            }),
        );
        // e: Top-level `insufficient_grant` (affirmative permanent denial) -> DailyWait!
        accounts.extend([make_account('e')]);
        specs.insert(
            remote_ref('e'),
            OutcomeSpec::Err(|| {
                IntegrationError::Core(broscribe_core::Error::Service {
                    code: "insufficient_grant",
                    message: "permission not granted".into(),
                })
            }),
        );
        // f: Top-level `ReauthRequired` (affirmative auth block) -> DailyWait!
        accounts.extend([make_account('f')]);
        specs.insert(
            remote_ref('f'),
            OutcomeSpec::Err(|| IntegrationError::ReauthRequired("microsoft-graph".into())),
        );

        let svc = Arc::new(ClassifiedAccounts {
            accounts: Mutex::new(accounts),
            specs,
            attempts: Mutex::new(BTreeMap::new()),
            // Google top-level `service` error (non-denial) -> Exponential!
            google_error: || IntegrationError::Service("provider API HTTP 400".into()),
            google_attempts: Mutex::new(0),
            clock: clock.clone(),
        });
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(svc.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });
        let count = |ch: char| {
            lock(&svc.attempts)
                .get(&remote_ref(ch))
                .copied()
                .unwrap_or(0)
        };
        let tick = |minutes: i64| {
            *lock(&clock) = start + chrono::Duration::minutes(minutes);
            maintenance.sync(None, false).unwrap();
        };

        for mins in [0, 1, 2, 6, 14, 30, 62, 122, 182] {
            tick(mins);
        }
        assert!(
            count('a') >= 6,
            "account_identity_unavailable must stay on exponential backoff (got {})",
            count('a')
        );
        assert!(
            count('b') >= 6,
            "partial sync with Denied + account_identity_unavailable must stay on exponential backoff (got {})",
            count('b')
        );
        assert!(
            count('c') >= 6,
            "partial sync with invalid_provider_response must stay on exponential backoff (got {})",
            count('c')
        );
        assert!(
            count('d') >= 6,
            "local I/O sync error must stay on exponential backoff (got {})",
            count('d')
        );
        assert!(
            *lock(&svc.google_attempts) >= 6,
            "non-denial Google service error must stay on exponential backoff (got {})",
            *lock(&svc.google_attempts)
        );
        assert_eq!(
            count('e'),
            1,
            "affirmative insufficient_grant must wait 24h instead of retrying hourly"
        );
        assert_eq!(
            count('f'),
            1,
            "affirmative reauth_required must wait 24h instead of retrying hourly"
        );
    }

    #[test]
    fn clock_rollback_resyncs_future_last_sync_and_bounds_backoff_while_keeping_denial_wait() {
        use broscribe_integrations::IntegrationError;

        let tmp = tempfile::tempdir().unwrap();
        let start = chrono::DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let clock = Arc::new(Mutex::new(start));

        struct ClockRollbackAccounts {
            google_last_sync: Mutex<Option<chrono::DateTime<chrono::Utc>>>,
            google_attempts: Mutex<usize>,
            accounts: Mutex<Vec<broscribe_integrations::MicrosoftAccount>>,
            account_attempts: Mutex<BTreeMap<AccountRef, usize>>,
            account_errors: Mutex<BTreeMap<AccountRef, fn() -> IntegrationError>>,
            clock: Arc<Mutex<chrono::DateTime<chrono::Utc>>>,
        }
        impl AccountService for ClockRollbackAccounts {
            fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn state(
                &self,
                id: IntegrationId,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
                if id != IntegrationId::Google {
                    return Ok(broscribe_integrations::AccountState::default());
                }
                Ok(broscribe_integrations::AccountState {
                    status: broscribe_integrations::AccountStatus::Active,
                    generation: 1,
                    selection_generation: 1,
                    native_calendar_ids: vec!["primary".into()],
                    last_sync: *lock(&self.google_last_sync),
                    ..Default::default()
                })
            }
            fn sync_calendar(
                &self,
                id: IntegrationId,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure>
            {
                assert_eq!(id, IntegrationId::Google);
                *lock(&self.google_attempts) += 1;
                *lock(&self.google_last_sync) = Some(*lock(&self.clock));
                Ok(1)
            }
            no_native_calendar!();
            fn google_authority(
                &self,
            ) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
                Ok(None)
            }
            fn list_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                Ok(lock(&self.accounts).clone())
            }
            fn calendar_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                self.list_accounts()
            }
            fn keep_account_alive(&self, _: &AccountRef) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn sync_account(
                &self,
                account: &AccountRef,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync>
            {
                *lock(&self.account_attempts)
                    .entry(account.clone())
                    .or_default() += 1;
                if let Some(make_err) = lock(&self.account_errors).get(account).copied() {
                    return Err(make_err());
                }
                let mut accounts = lock(&self.accounts);
                let acc = accounts.iter_mut().find(|a| &a.account == account).unwrap();
                acc.last_sync = Some(*lock(&self.clock));
                Ok(broscribe_integrations::AccountCalendarSync {
                    account: account.clone(),
                    generation: acc.generation,
                    selection_generation: acc.selection_generation,
                    outcome: broscribe_integrations::AccountSyncOutcome::Available,
                    targets: Vec::new(),
                    routes: Vec::new(),
                    event_count: 1,
                })
            }
            fn account_authority(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<Option<AccountAuthority>> {
                Ok(None)
            }
            fn cached_account_calendar(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache> {
                Ok(Default::default())
            }
        }

        let transient_acc = remote_ref('a');
        let denied_acc = remote_ref('b');
        let make_account = |ch: char, last_sync| {
            let mut acc = remote_fixture(start)
                .accounts
                .into_inner()
                .unwrap()
                .remove(&remote_ref('a'))
                .unwrap();
            acc.account = remote_ref(ch);
            acc.last_sync = last_sync;
            acc
        };
        let mut account_errors: BTreeMap<AccountRef, fn() -> IntegrationError> = BTreeMap::new();
        account_errors.insert(transient_acc.clone(), || {
            IntegrationError::Transient("outage".into())
        });
        account_errors.insert(denied_acc.clone(), || {
            IntegrationError::Forbidden("microsoft-graph".into())
        });
        let svc = Arc::new(ClockRollbackAccounts {
            // Google last_sync was persisted 3 hours in the future before NTP rollback.
            google_last_sync: Mutex::new(Some(start + chrono::Duration::hours(3))),
            google_attempts: Mutex::new(0),
            accounts: Mutex::new(vec![make_account('a', None), make_account('b', None)]),
            account_attempts: Mutex::new(BTreeMap::new()),
            account_errors: Mutex::new(account_errors),
            clock: clock.clone(),
        });
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(svc.clone());
        maintenance.now = Arc::new({
            let clock = clock.clone();
            move || *lock(&clock)
        });

        // 1. Future last_sync on Google syncs immediately once clock is behind it.
        //    Meanwhile accounts A (transient) and B (forbidden/daily_only) record attempts at `start`.
        maintenance.sync(None, false).unwrap();
        assert_eq!(*lock(&svc.google_attempts), 1);
        assert_eq!(lock(&svc.account_attempts)[&transient_acc], 1);
        assert_eq!(lock(&svc.account_attempts)[&denied_acc], 1);

        // 2. Minor skew (2s in the future) does NOT trigger a redundant sync.
        *lock(&svc.google_last_sync) = Some(start + chrono::Duration::seconds(2));
        maintenance.sync(None, false).unwrap();
        assert_eq!(*lock(&svc.google_attempts), 1);

        // 3. Clock rolls back 3 hours (as if the previous attempts happened while clock was ahead).
        let rolled_back = start - chrono::Duration::hours(3);
        *lock(&clock) = rolled_back;
        // Google's last_sync (now 3h in the future) syncs immediately; A and B clamp their attempt clock.
        maintenance.sync(None, false).unwrap();
        assert_eq!(*lock(&svc.google_attempts), 2);
        assert_eq!(lock(&svc.account_attempts)[&transient_acc], 1);
        assert_eq!(lock(&svc.account_attempts)[&denied_acc], 1);

        // 4. After normal 2-minute exponential backoff from the rolled-back clock, A retries
        //    (instead of stalling 3 hours), while B preserves its 24h denial cooldown.
        *lock(&clock) = rolled_back + chrono::Duration::minutes(3);
        maintenance.sync(None, false).unwrap();
        assert_eq!(lock(&svc.account_attempts)[&transient_acc], 2);
        assert_eq!(lock(&svc.account_attempts)[&denied_acc], 1);
    }

    #[test]
    fn concurrent_periodic_sync_cannot_overwrite_newer_forced_refresh_across_reloads() {
        let tmp = tempfile::tempdir().unwrap();
        let now = chrono::DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let account_ref = remote_ref('a');

        struct RacyAccountService {
            account: Mutex<broscribe_integrations::MicrosoftAccount>,
            published: Arc<Mutex<Vec<&'static str>>>,
            next_label: Mutex<std::collections::VecDeque<&'static str>>,
            pause: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
            on_list: Mutex<Option<std::sync::mpsc::Sender<()>>>,
            now: chrono::DateTime<chrono::Utc>,
        }
        impl AccountService for RacyAccountService {
            fn keep_alive(&self, _: IntegrationId) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn state(
                &self,
                _: IntegrationId,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
                Ok(broscribe_integrations::AccountState::default())
            }
            fn sync_calendar(
                &self,
                _: IntegrationId,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure>
            {
                Ok(0)
            }
            no_native_calendar!();
            fn google_authority(
                &self,
            ) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
                Ok(None)
            }
            fn list_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                let notify = lock(&self.on_list).take();
                if let Some(tx) = notify {
                    let _ = tx.send(());
                }
                Ok(vec![lock(&self.account).clone()])
            }
            fn calendar_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                self.list_accounts()
            }
            fn keep_account_alive(&self, _: &AccountRef) -> broscribe_integrations::Result<()> {
                Ok(())
            }
            fn sync_account(
                &self,
                account: &AccountRef,
                _: chrono::DateTime<chrono::Utc>,
                _: chrono::DateTime<chrono::Utc>,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync>
            {
                let label = lock(&self.next_label).pop_front().unwrap();
                // Drop the pause mutex before blocking so the fake never serializes calls itself.
                let pause = lock(&self.pause).take();
                if let Some((entered, release)) = pause {
                    entered.send(()).unwrap();
                    release
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                }
                lock(&self.published).push(label);
                let mut acc = lock(&self.account);
                acc.last_sync = Some(self.now);
                Ok(broscribe_integrations::AccountCalendarSync {
                    account: account.clone(),
                    generation: acc.generation,
                    selection_generation: acc.selection_generation,
                    outcome: broscribe_integrations::AccountSyncOutcome::Available,
                    targets: Vec::new(),
                    routes: Vec::new(),
                    event_count: 1,
                })
            }
            fn account_authority(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<Option<AccountAuthority>> {
                Ok(None)
            }
            fn cached_account_calendar(
                &self,
                _: &AccountRef,
            ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache> {
                Ok(Default::default())
            }
        }

        let base_account = {
            let mut acc = remote_fixture(now)
                .accounts
                .into_inner()
                .unwrap()
                .remove(&account_ref)
                .unwrap();
            acc.last_sync = None;
            acc
        };
        let published = Arc::new(Mutex::new(Vec::new()));
        let svc = Arc::new(RacyAccountService {
            account: Mutex::new(base_account.clone()),
            published: published.clone(),
            next_label: Mutex::new(std::collections::VecDeque::from([
                "periodic-old",
                "forced-new",
            ])),
            pause: Mutex::new(None),
            on_list: Mutex::new(None),
            now,
        });
        let mut maintenance = AccountMaintenance::new(
            tmp.path().to_path_buf(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        );
        maintenance.install(svc.clone());
        maintenance.now = Arc::new(move || now);
        let maintenance = Arc::new(maintenance);
        let wait_contended = |m: &AccountMaintenance| {
            let probe = m.sync_lock(&SyncContext::Account(account_ref.clone()));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            // Map entry + thread 1 + thread 2 + this probe == 4 strong references.
            while Arc::strong_count(&probe) < 4 {
                assert!(
                    std::time::Instant::now() < deadline,
                    "timed out waiting for second sync caller to reach context lock"
                );
                std::thread::yield_now();
            }
        };

        // Part A: Delayed periodic sync + concurrent forced refresh -> forced refresh runs
        // strictly after periodic finishes and publishes last.
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *lock(&svc.pause) = Some((enter_tx, rel_rx));
        let m1 = maintenance.clone();
        let t1 = std::thread::spawn(move || m1.sync(None, false).unwrap());
        enter_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let (list_tx, list_rx) = std::sync::mpsc::channel();
        *lock(&svc.on_list) = Some(list_tx);
        let m2 = maintenance.clone();
        let t2 = std::thread::spawn(move || m2.sync(Some("microsoft-graph"), true).unwrap());
        list_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        wait_contended(&maintenance);
        assert!(
            lock(&published).is_empty(),
            "forced refresh must wait for in-flight periodic sync instead of racing it"
        );
        rel_tx.send(()).unwrap();
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(*lock(&published), vec!["periodic-old", "forced-new"]);

        // Part B: Forced refresh completes while an unforced periodic pass is waiting on the
        // context lock -> periodic rechecks freshness and skips without a second sync.
        lock(&published).clear();
        lock(&svc.account).last_sync = None;
        *lock(&svc.next_label) = std::collections::VecDeque::from(["forced-fresh", "unexpected"]);
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *lock(&svc.pause) = Some((enter_tx, rel_rx));
        let m1 = maintenance.clone();
        let t1 = std::thread::spawn(move || m1.sync(Some("microsoft-graph"), true).unwrap());
        enter_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let (list_tx, list_rx) = std::sync::mpsc::channel();
        *lock(&svc.on_list) = Some(list_tx);
        let m2 = maintenance.clone();
        let t2 = std::thread::spawn(move || m2.sync(None, false).unwrap());
        list_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        wait_contended(&maintenance);
        rel_tx.send(()).unwrap();
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(*lock(&published), vec!["forced-fresh"]);

        // Part C: Serialization holds across service reloads (`install`).
        lock(&published).clear();
        lock(&svc.account).last_sync = None;
        *lock(&svc.next_label) = std::collections::VecDeque::from(["pre-reload"]);
        let (enter_tx, enter_rx) = std::sync::mpsc::channel();
        let (rel_tx, rel_rx) = std::sync::mpsc::channel();
        *lock(&svc.pause) = Some((enter_tx, rel_rx));
        let m1 = maintenance.clone();
        let t1 = std::thread::spawn(move || m1.sync(None, false).unwrap());
        enter_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let (list_tx, list_rx) = std::sync::mpsc::channel();
        let svc2 = Arc::new(RacyAccountService {
            account: Mutex::new(base_account),
            published: published.clone(),
            next_label: Mutex::new(std::collections::VecDeque::from(["post-reload-forced"])),
            pause: Mutex::new(None),
            on_list: Mutex::new(Some(list_tx)),
            now,
        });
        maintenance.install(svc2);
        let m2 = maintenance.clone();
        let t2 = std::thread::spawn(move || m2.sync(Some("microsoft-graph"), true).unwrap());
        list_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        wait_contended(&maintenance);
        assert!(
            lock(&published).is_empty(),
            "post-reload sync must still serialize behind in-flight pre-reload sync"
        );
        rel_tx.send(()).unwrap();
        t1.join().unwrap();
        t2.join().unwrap();
        assert_eq!(*lock(&published), vec!["pre-reload", "post-reload-forced"]);
    }

    #[tokio::test]
    async fn malformed_microsoft_table_and_mid_read_failure_cap_auto_at_ask_keeping_healthy_rules()
    {
        use broscribe_core::calendar::{EventRecordingPolicy, RemoteCalendarStamp};
        use broscribe_detect::{Policy, PolicyChoice};
        use broscribe_integrations::upcoming::set_event_policy;
        use chrono::{TimeDelta, Utc};

        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let now = Utc::now();
        let starts = now + TimeDelta::minutes(2);

        // Seed a valid config with Microsoft Graph client_id, a stored active Microsoft account,
        // and a cached Teams event marked Don't record.
        let valid_cfg = r#"
[integration.microsoft-graph]
client_id = "synthetic-client"
tenant = "common"
"#;
        std::fs::write(data.join("config.toml"), valid_cfg).unwrap();

        let ms_dir = broscribe_integrations::account_dir(&data, IntegrationId::MicrosoftGraph);
        let account = remote_ref('a');
        let acc_dir = ms_dir.join("accounts").join(account.account_id.as_str());
        std::fs::create_dir_all(&acc_dir).unwrap();
        let target = own_target("work");
        let ms_event = broscribe_integrations::CalendarEvent {
            id: "ms-teams-event".into(),
            integration: IntegrationId::MicrosoftGraph,
            account_generation: None,
            google: None,
            remote: Some(RemoteCalendarStamp {
                account: account.clone(),
                generation: 1,
                selection_generation: 1,
                target: target.clone(),
            }),
            ical_uid: Some("uid-ms-teams".into()),
            series_id: None,
            occurrence_id: Some(starts.to_rfc3339()),
            title: Some("Synthetic Teams Standup".into()),
            start: starts,
            end: starts + TimeDelta::minutes(30),
            app: Some("teams".into()),
            join_links: vec!["https://teams.microsoft.com/l/meetup-join/synthetic".into()],
            attendees: Vec::new(),
        };
        let ms_policy_id = ms_event.recording_policy_id().unwrap();
        CalendarCache {
            events: vec![ms_event],
        }
        .save_private(&acc_dir.join("calendar.json"))
        .unwrap();
        set_event_policy(&data, &ms_policy_id, EventRecordingPolicy::Never, true).unwrap();

        let view = broscribe_integrations::MicrosoftAccount {
            account: account.clone(),
            identity: broscribe_integrations::VerifiedMicrosoftIdentity {
                authority_host: "login.microsoftonline.com".into(),
                resource_tenant_id: "tenant-a".into(),
                object_id: "obj-a".into(),
                client_id: "synthetic-client".into(),
                display_name: None,
                tenant_display_name: None,
                verified_addresses: vec!["reader@example.invalid".into()],
            },
            generation: 1,
            selection_generation: 1,
            status: AccountStatus::Active,
            granted_scopes: vec!["Calendars.Read".into(), "User.Read".into()],
            selected_calendars: vec![target.clone()],
            calendar: broscribe_integrations::Capability::Available,
            directory: broscribe_integrations::Capability::NotRequested,
            shared_calendars: broscribe_integrations::Capability::NotRequested,
            microsoft365_groups: broscribe_integrations::Capability::NotRequested,
            last_sync: Some(now),
            last_refresh_at: Some(now),
            access_error: None,
            target_results: Vec::new(),
            route_reads: Vec::new(),
        };
        let registry = serde_json::json!({
            "version": 1,
            "accounts": [{
                "view": view,
                "readable_targets": [target],
                "secret_key": format!("integration/microsoft-graph/accounts/{}/tokens/11111111111111111111111111111111", account.account_id)
            }],
            "pending_secrets": []
        });
        broscribe_core::fsutil::write_json_atomic(&ms_dir.join("accounts.json"), &registry)
            .unwrap();

        // Also seed a healthy Google Zoom event marked Don't record so we verify healthy
        // restrictions survive when Microsoft fails.
        let google_stamp = GoogleCalendarStamp {
            generation: 1,
            selection_generation: 1,
        };
        let google_dir = broscribe_integrations::account_dir(&data, IntegrationId::Google);
        std::fs::create_dir_all(&google_dir).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &google_dir.join("state.json"),
            &AccountState {
                generation: 1,
                selection_generation: 1,
                status: AccountStatus::Active,
                client_id: Some("google-client".into()),
                native_calendar_ids: vec!["primary".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let g_event = broscribe_integrations::CalendarEvent {
            id: "google-zoom-event".into(),
            integration: IntegrationId::Google,
            account_generation: None,
            google: Some(google_stamp),
            remote: None,
            ical_uid: Some("uid-google-zoom".into()),
            series_id: None,
            occurrence_id: Some(starts.to_rfc3339()),
            title: Some("Synthetic Zoom Sync".into()),
            start: starts,
            end: starts + TimeDelta::minutes(30),
            app: Some("zoom".into()),
            join_links: vec!["https://zoom.us/j/123456789".into()],
            attendees: Vec::new(),
        };
        let g_policy_id = g_event.recording_policy_id().unwrap();
        CalendarCache {
            events: vec![g_event],
        }
        .save_private(&google_dir.join("calendar.json"))
        .unwrap();
        set_event_policy(&data, &g_policy_id, EventRecordingPolicy::Never, true).unwrap();

        let valid_with_google = r#"
[detect.policies]
teams = "auto"
zoom = "auto"

[integration.google]
client_id = "google-client"

[integration.microsoft-graph]
client_id = "synthetic-client"
tenant = "common"
"#;
        let maintenance = Arc::new(AccountMaintenance::new(
            data.clone(),
            Arc::new(broscribe_platform::fakes::FakeSecretStore::default()),
            Arc::new(broscribe_platform::fakes::FakeBrowserLauncher::default()),
        ));
        let daemon = calendar_policy_daemon(tmp.path(), Arc::new(remote_fixture(starts)), "auto");
        std::fs::write(data.join("config.toml"), valid_with_google).unwrap();
        maintenance.reload().unwrap();
        daemon.set_integrations(maintenance.clone());

        // Baseline: both Microsoft Teams and Google Zoom Don't record choices apply.
        let (read, _) = cached_calendars(&daemon.shared, true).unwrap();
        assert!(!read.incomplete);
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "teams", now).0,
            PolicyChoice::Override(Policy::Off)
        );
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "zoom", now).0,
            PolicyChoice::Override(Policy::Off)
        );

        // Corrupt ONLY [integration.microsoft-graph] with `tenant = 42` (valid TOML overall).
        let malformed_ms = r#"
[detect.policies]
teams = "auto"
zoom = "auto"

[integration.google]
client_id = "google-client"

[integration.microsoft-graph]
client_id = "synthetic-client"
tenant = 42
"#;
        std::fs::write(data.join("config.toml"), malformed_ms).unwrap();

        // Both before and after reload: Microsoft events are omitted, read is incomplete,
        // Teams Auto is capped at IncompleteCalendar (Ask), and healthy Google Don't record stays!
        for _ in 0..2 {
            let (read, _) = cached_calendars(&daemon.shared, true).unwrap();
            assert!(read.incomplete);
            assert!(read.cache.events.iter().all(|e| e.id != "ms-teams-event"));
            assert!(
                read.cache
                    .events
                    .iter()
                    .any(|e| e.id == "google-zoom-event")
            );
            assert_eq!(
                crate::calendar::detection_policy(
                    &daemon.shared,
                    &Default::default(),
                    "teams",
                    now
                )
                .0,
                PolicyChoice::IncompleteCalendar
            );
            assert_eq!(
                crate::calendar::detection_policy(&daemon.shared, &Default::default(), "zoom", now)
                    .0,
                PolicyChoice::Override(Policy::Off)
            );
            maintenance.reload().unwrap();
        }

        // Repair config.toml WITHOUT reloading after the broken reload: the stale facade
        // (loaded with empty Microsoft settings) must stay fail-closed until reload() runs.
        std::fs::write(data.join("config.toml"), valid_with_google).unwrap();
        let (read, _) = cached_calendars(&daemon.shared, true).unwrap();
        assert!(read.incomplete);
        assert!(read.cache.events.iter().all(|e| e.id != "ms-teams-event"));
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "teams", now).0,
            PolicyChoice::IncompleteCalendar
        );
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "zoom", now).0,
            PolicyChoice::Override(Policy::Off)
        );
        maintenance.reload().unwrap();
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "teams", now).0,
            PolicyChoice::Override(Policy::Off)
        );

        // Invalid string tenant syntax edited on disk BEFORE reload also fails closed.
        let invalid_tenant = r#"
[detect.policies]
teams = "auto"
zoom = "auto"

[integration.google]
client_id = "google-client"

[integration.microsoft-graph]
client_id = "synthetic-client"
tenant = "bad tenant!"
"#;
        std::fs::write(data.join("config.toml"), invalid_tenant).unwrap();
        let (read, _) = cached_calendars(&daemon.shared, true).unwrap();
        assert!(read.incomplete);
        assert!(read.cache.events.iter().all(|e| e.id != "ms-teams-event"));
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "teams", now).0,
            PolicyChoice::IncompleteCalendar
        );
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "zoom", now).0,
            PolicyChoice::Override(Policy::Off)
        );

        // Google early withdrawal (selection_generation bumped while sibling remains selected,
        // leaving older calendar.json on disk) marks the read incomplete and caps Zoom Auto.
        std::fs::write(data.join("config.toml"), valid_with_google).unwrap();
        maintenance.reload().unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &google_dir.join("state.json"),
            &AccountState {
                generation: 1,
                selection_generation: 2,
                status: AccountStatus::Active,
                client_id: Some("google-client".into()),
                native_calendar_ids: vec!["primary".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let (read, _) = cached_calendars(&daemon.shared, true).unwrap();
        assert!(read.incomplete);
        assert!(
            read.cache
                .events
                .iter()
                .all(|e| e.id != "google-zoom-event")
        );
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "zoom", now).0,
            PolicyChoice::IncompleteCalendar
        );
        assert_eq!(
            crate::calendar::detection_policy(&daemon.shared, &Default::default(), "teams", now).0,
            PolicyChoice::Override(Policy::Off)
        );
        // Google early withdrawal window 1: stale live stamp `(1, 1)` against already-advanced
        // active `state.json` `(1, 2)` at the FIRST state check must mark `incomplete = true`.
        let stale_live = LiveCalendars {
            native: BTreeMap::new(),
            google: Some(GoogleCalendarStamp {
                generation: 1,
                selection_generation: 1,
            }),
            incomplete: false,
        };
        let (stale_read, _) = cached_provider_calendars(&data, &stale_live);
        assert!(stale_read.incomplete);
        assert!(stale_read.cache.events.is_empty());

        // Google early withdrawal window 2: withdrawal + mixed-cache removal between the first
        // state check and `calendar.json` open must still recheck state and return ChangedMidRead.
        broscribe_core::fsutil::write_json_atomic(
            &google_dir.join("state.json"),
            &AccountState {
                generation: 1,
                selection_generation: 1,
                status: AccountStatus::Active,
                client_id: Some("google-client".into()),
                native_calendar_ids: vec!["primary".into(), "lost".into()],
                capabilities: broscribe_integrations::Capabilities {
                    calendar: broscribe_integrations::Capability::Available,
                    ..Default::default()
                },
                last_sync: Some(now),
                ..Default::default()
            },
        )
        .unwrap();
        let saved_google_cache = std::fs::read(google_dir.join("calendar.json")).unwrap();
        let mid_read = read_provider_calendar_with(&google_dir, 1, Some(1), || {
            broscribe_core::fsutil::write_json_atomic(
                &google_dir.join("state.json"),
                &AccountState {
                    generation: 1,
                    selection_generation: 2,
                    status: AccountStatus::Active,
                    client_id: Some("google-client".into()),
                    native_calendar_ids: vec!["primary".into()],
                    capabilities: broscribe_integrations::Capabilities {
                        calendar: broscribe_integrations::Capability::Error,
                        ..Default::default()
                    },
                    last_sync: None,
                    ..Default::default()
                },
            )
            .unwrap();
            std::fs::remove_file(google_dir.join("calendar.json")).unwrap();
        })
        .unwrap();
        assert!(matches!(mid_read, ProviderCalendarRead::ChangedMidRead));

        // Stable missing cache file, confirmed sign-out, and empty selection preserve
        // Ready(_, None) / Absent without falsely setting ChangedMidRead.
        let stable_missing = read_provider_calendar(&google_dir, 1, Some(2)).unwrap();
        assert!(matches!(
            stable_missing,
            ProviderCalendarRead::Ready(_, None)
        ));
        broscribe_core::fsutil::write_json_atomic(
            &google_dir.join("state.json"),
            &AccountState {
                generation: 1,
                selection_generation: 2,
                status: AccountStatus::SignedOut,
                client_id: Some("google-client".into()),
                native_calendar_ids: vec!["primary".into()],
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(
            read_provider_calendar(&google_dir, 1, Some(1)).unwrap(),
            ProviderCalendarRead::Absent
        ));
        broscribe_core::fsutil::write_json_atomic(
            &google_dir.join("state.json"),
            &AccountState {
                generation: 1,
                selection_generation: 2,
                status: AccountStatus::Active,
                client_id: Some("google-client".into()),
                native_calendar_ids: Vec::new(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(matches!(
            read_provider_calendar(&google_dir, 1, Some(1)).unwrap(),
            ProviderCalendarRead::Absent
        ));

        // Disappearing `state.json` between check 1 and check 2 while `calendar.json`
        // remains readable must NOT be classified as `Absent`: it propagates an error so
        // `cached_provider_calendars` marks `incomplete = true`.
        std::fs::write(google_dir.join("calendar.json"), &saved_google_cache).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &google_dir.join("state.json"),
            &AccountState {
                generation: 1,
                selection_generation: 1,
                status: AccountStatus::Active,
                client_id: Some("google-client".into()),
                native_calendar_ids: vec!["primary".into()],
                ..Default::default()
            },
        )
        .unwrap();
        let vanished = read_provider_calendar_with(&google_dir, 1, Some(1), || {
            std::fs::remove_file(google_dir.join("state.json")).unwrap();
        });
        assert!(
            vanished.is_err(),
            "state.json vanishing mid-read must fail closed, not return Absent"
        );

        // Restore Google state.json and calendar.json for the mid-read test.
        std::fs::write(google_dir.join("calendar.json"), &saved_google_cache).unwrap();
        broscribe_core::fsutil::write_json_atomic(
            &google_dir.join("state.json"),
            &AccountState {
                generation: 1,
                selection_generation: 1,
                status: AccountStatus::Active,
                client_id: Some("google-client".into()),
                native_calendar_ids: vec!["primary".into()],
                ..Default::default()
            },
        )
        .unwrap();

        // Mid-read failure between listing and opening the account calendar cache:
        std::fs::write(data.join("config.toml"), valid_with_google).unwrap();
        maintenance.reload().unwrap();
        let real = maintenance.service().unwrap();
        struct CorruptBeforeCacheOpen {
            inner: Arc<dyn AccountService>,
            config_path: PathBuf,
            malformed: String,
        }
        impl AccountService for CorruptBeforeCacheOpen {
            fn keep_alive(&self, id: IntegrationId) -> broscribe_integrations::Result<()> {
                self.inner.keep_alive(id)
            }
            fn state(
                &self,
                id: IntegrationId,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountState> {
                self.inner.state(id)
            }
            fn sync_calendar(
                &self,
                id: IntegrationId,
                from: chrono::DateTime<chrono::Utc>,
                to: chrono::DateTime<chrono::Utc>,
            ) -> std::result::Result<usize, broscribe_integrations::CalendarSyncFailure>
            {
                self.inner.sync_calendar(id, from, to)
            }
            fn native_calendar(
                &self,
                provider: CalendarProvider,
                action: SystemCalendarAction,
            ) -> broscribe_integrations::Result<IntegrationStatus> {
                self.inner.native_calendar(provider, action)
            }
            fn native_generation(
                &self,
                provider: CalendarProvider,
            ) -> broscribe_integrations::Result<Option<u64>> {
                self.inner.native_generation(provider)
            }
            fn calendar_generation(
                &self,
                id: IntegrationId,
            ) -> broscribe_integrations::Result<Option<u64>> {
                self.inner.calendar_generation(id)
            }
            fn google_authority(
                &self,
            ) -> broscribe_integrations::Result<Option<GoogleCalendarStamp>> {
                self.inner.google_authority()
            }
            fn list_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                self.inner.list_accounts()
            }
            fn calendar_accounts(
                &self,
            ) -> broscribe_integrations::Result<Vec<broscribe_integrations::MicrosoftAccount>>
            {
                let accounts = self.inner.calendar_accounts()?;
                std::fs::write(&self.config_path, &self.malformed).unwrap();
                Ok(accounts)
            }
            fn keep_account_alive(
                &self,
                account: &AccountRef,
            ) -> broscribe_integrations::Result<()> {
                self.inner.keep_account_alive(account)
            }
            fn sync_account(
                &self,
                account: &AccountRef,
                from: chrono::DateTime<chrono::Utc>,
                to: chrono::DateTime<chrono::Utc>,
            ) -> broscribe_integrations::Result<broscribe_integrations::AccountCalendarSync>
            {
                self.inner.sync_account(account, from, to)
            }
            fn account_authority(
                &self,
                account: &AccountRef,
            ) -> broscribe_integrations::Result<Option<AccountAuthority>> {
                self.inner.account_authority(account)
            }
            fn cached_account_calendar(
                &self,
                account: &AccountRef,
            ) -> broscribe_integrations::Result<broscribe_integrations::CalendarCache> {
                self.inner.cached_account_calendar(account)
            }
        }
        maintenance.install(Arc::new(CorruptBeforeCacheOpen {
            inner: real,
            config_path: data.join("config.toml"),
            malformed: malformed_ms.into(),
        }));
        let read = maintenance.remote_calendar_events().unwrap();
        assert!(read.incomplete);
        assert!(read.cache.events.is_empty());
    }
}
