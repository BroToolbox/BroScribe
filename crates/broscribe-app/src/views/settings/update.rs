//! Software updates (SH23): the signed, opt-in updater.
//!
//! Automatic part: [`start_automatic_checks`] first looks for a due check a
//! minute after launch. It then polls every 15 minutes against the saved
//! wall-clock attempt time, so sleep and restarts count toward the six-hour
//! period (one hour after a failure). Manual checks also reset the schedule.
//! Each cycle rereads the configuration. The app's [`CliRunner`] can refresh
//! local status with checks off, and only checks the signed release envelope
//! when updates are enabled and configured. [`UpdateNotices`] shares the result with Settings, the
//! menus, the main-window banner and the system notification host. The app
//! remembers which build it notified about and which banner was dismissed.
//!
//! Manual part: downloading, installing, keeping, rolling back and
//! recovering happen only from this view (or the CLI), each as a
//! `broscribe --json update …` child on the background executor; no updater
//! code runs in the GUI process. Every child goes through the app's shared
//! [`CliRunner`] transport: stdout and stderr are drained at once and
//! bounded, so a large answer completes or fails as too large and never
//! leaves the view loading. Download progress comes from the CLI's
//! `{"progress":{…}}` stderr lines, coalesced to the newest value. Only
//! checking and downloading can be cancelled (nothing is replaced before an
//! install); install, rollback, keep and recover run to their own result.
//! Install and rollback need an
//! explicit confirmation naming the exact version, build, target and signer
//! the CLI reported; confirming sends exactly that update back
//! (`--expectation-stdin`), and the CLI refuses (`update_changed`) when the
//! pending update is no longer that one, so the view reloads and asks
//! again: there is no unbound `--yes`. The settings toggle saves the
//! `[updates]` preference through `update settings set --enabled --expect-revision`,
//! so a change made elsewhere is never overwritten. Feeds and keys are set
//! with the CLI (`update settings set`); the app never shows the feed URL or
//! key material. Every line, status, alert and the confirmation's
//! disclosure is an identified accessible node carrying its actual words.

use std::collections::BTreeMap;
use std::ffi::OsString;
#[cfg(test)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::ui::kit::Button;
use crate::ui::kit::Switch;
use broscribe_core::config::{CONFIG_STALE, Config, UpdateSettings};
use broscribe_platform::HostPlatform;
use broscribe_platform::update::{PayloadIdentity, SignerIdentity};
use broscribe_platform_native::NativePlatform;
use broscribe_updates::{LocalizedReleaseNotes, UpdateConfig};
use chrono::{DateTime, TimeDelta, Utc};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Context, Div, Entity, Global, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, Stateful, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, WeakEntity, Window, div,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::i18n::{self, Key, Locale, MenuKey};
use crate::jobs::{ChildKind, CliError, CliRunner, failure_text};
use crate::state::AppState;
use crate::ui::kit::{self, ChoiceGroup, ConfirmSpec, StatusKind, confirm_line};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{text_line, title};
use crate::ui_state::{self, SavedUpdateOffer, UpdateCheckAttempt};

const ADMIN_COMMAND: &str = "broscribe update settings set --spec-stdin";

/// Built-in update release channels selectable in Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateChannel {
    Stable,
    Nightly,
}

impl UpdateChannel {
    pub const ALL: [Self; 2] = [Self::Stable, Self::Nightly];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        }
    }

    pub fn label_in(self, locale: Locale) -> &'static str {
        i18n::t_in(
            locale,
            match self {
                Self::Stable => Key::UpdateChannelStable,
                Self::Nightly => Key::UpdateChannelNightly,
            },
        )
    }

    pub fn id(self) -> &'static str {
        match self {
            Self::Stable => "updates-channel-stable",
            Self::Nightly => "updates-channel-nightly",
        }
    }
}

/// A release as the CLI reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    pub build: u64,
    pub target: String,
}

impl Release {
    fn from_value(value: &Value) -> Option<Self> {
        Some(Self {
            version: value["version"].as_str()?.to_owned(),
            build: value["build"].as_u64()?,
            target: value["target"].as_str().unwrap_or_default().to_owned(),
        })
    }

    pub fn label_in(&self, locale: Locale) -> String {
        // Build numbers are identifiers. Never add locale-specific grouping.
        i18n::fmt_in(
            locale,
            Key::UpdateReleaseBuild,
            &[
                ("version", &self.version),
                ("build", &self.build.to_string()),
            ],
        )
    }
}

impl From<&PayloadIdentity> for Release {
    fn from(identity: &PayloadIdentity) -> Self {
        Self {
            version: identity.version.clone(),
            build: identity.build,
            target: identity.target.clone(),
        }
    }
}

/// One pending update exactly as `update status` reports it: the
/// installation it replaces, the update (its target included) and the
/// signer the update was verified against. A confirmation names it and
/// `--expectation-stdin` sends it back unchanged.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expectation {
    pub from: PayloadIdentity,
    pub to: PayloadIdentity,
    pub signer: SignerIdentity,
}

impl Expectation {
    fn from_update(update: &Value) -> Option<Self> {
        Some(Self {
            from: PayloadIdentity::deserialize(&update["from"]).ok()?,
            to: PayloadIdentity::deserialize(&update["to"]).ok()?,
            signer: SignerIdentity::deserialize(&update["signer"]).ok()?,
        })
    }

    fn signer_text_in(&self, locale: Locale) -> String {
        match &self.signer.signer {
            Some(signer) => i18n::fmt_in(locale, Key::UpdateReleaseSigned, &[("signer", signer)]),
            None => i18n::t_in(locale, Key::UpdateReleaseVerified).into(),
        }
    }
}

/// The updater's state from `update status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateState {
    Off,
    Unavailable { code: String, message: String },
    Idle,
    Staged(Expectation),
    Interrupted { from: Release, to: Release },
    AwaitingConfirmation(Expectation),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateSnapshot {
    pub state: UpdateState,
    pub enabled: bool,
    pub channel: String,
    pub built_in_source: bool,
    source_reported: bool,
    settings_revision: Option<u64>,
    /// A feed and at least one trusted key are set.
    pub configured: bool,
    pub signer_pin: Option<String>,
    /// The installation as the platform qualified it; `None` when it cannot
    /// be updated (development build, unsupported location).
    pub installed: Option<Release>,
    /// Unknown when the local agent query failed.
    pub agent_running: Option<bool>,
    /// Status can establish release only with a known agent state and an install field.
    admission_known: bool,
    /// The agent holds an install admission: nothing can record.
    pub admission_held: bool,
    pub admission_in_progress: bool,
    /// A replacement step was handed to the update runner.
    pub handed_off: bool,
    /// Keep only the public outcome, never the runner's raw error.
    runner: Option<RunnerResult>,
}

pub fn parse_status(value: &Value) -> UpdateSnapshot {
    let update = &value["update"];
    let release = |key: &str| Release::from_value(&update[key]);
    let state = match update["state"].as_str() {
        Some("idle") => UpdateState::Idle,
        // Never confirmable without its exact identities and signer.
        Some("staged") => {
            Expectation::from_update(update).map_or_else(unreadable, UpdateState::Staged)
        }
        Some("interrupted") => match (release("from"), release("to")) {
            (Some(from), Some(to)) => UpdateState::Interrupted { from, to },
            _ => unreadable(),
        },
        Some("awaiting_confirmation") => Expectation::from_update(update)
            .map_or_else(unreadable, UpdateState::AwaitingConfirmation),
        Some("unavailable") => UpdateState::Unavailable {
            code: update["code"].as_str().unwrap_or("internal").to_owned(),
            message: update["message"].as_str().unwrap_or_default().to_owned(),
        },
        Some("off") => UpdateState::Off,
        _ => unreadable(),
    };
    let settings = &value["settings"];
    let runner = value["runner"]["outcome"]
        .as_object()
        .map(|_| RunnerResult::parse(&value["runner"]));
    let agent = &value["agent"];
    let agent_running = agent["running"].as_bool();
    let install = agent.get("install");
    let channel = settings["channel"].as_str().unwrap_or("stable").to_owned();
    let source_reported = settings["source"].is_string();
    let built_in_source = settings["source"].as_str() == Some("built_in");
    UpdateSnapshot {
        state,
        enabled: settings["enabled"].as_bool().unwrap_or(false),
        channel,
        built_in_source,
        source_reported,
        settings_revision: settings["revision"].as_u64(),
        configured: settings["feed_configured"].as_bool().unwrap_or(false)
            && settings["trusted_keys"].as_u64().unwrap_or(0) > 0,
        signer_pin: settings["signer"].as_str().map(str::to_owned),
        installed: Release::from_value(&value["installed"]),
        agent_running,
        admission_known: agent_running.is_some()
            && install.is_some_and(|install| install.is_null() || install.is_object()),
        admission_held: install.is_some_and(Value::is_object),
        admission_in_progress: agent["install"]["durable"].as_bool() == Some(false),
        handed_off: !value["handed_off"].is_null(),
        runner,
    }
}

fn unreadable() -> UpdateState {
    UpdateState::Unavailable {
        code: "bad_output".into(),
        message: "the updater's state couldn't be read".into(),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RunnerResult {
    outcome: RunnerOutcome,
    agent_start_failed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RunnerOutcome {
    Installed(Option<Release>),
    Restored(Option<Release>),
    Unchanged,
    Failed,
}

impl RunnerResult {
    fn parse(report: &Value) -> Self {
        let outcome = &report["outcome"];
        Self {
            outcome: match outcome["state"].as_str() {
                Some("installed") => RunnerOutcome::Installed(Release::from_value(&outcome["to"])),
                Some("rolled_back") => {
                    RunnerOutcome::Restored(Release::from_value(&outcome["restored"]))
                }
                Some("unchanged") => RunnerOutcome::Unchanged,
                _ => RunnerOutcome::Failed,
            },
            agent_start_failed: report["agent_start_error"].is_string(),
        }
    }

    fn text_in(&self, locale: Locale) -> String {
        let key = match &self.outcome {
            RunnerOutcome::Installed(Some(_)) => Key::FeedbackSettingsUpdateInstalledBuild,
            RunnerOutcome::Installed(None) => Key::FeedbackSettingsUpdateInstalled,
            RunnerOutcome::Restored(Some(_)) => Key::FeedbackSettingsUpdateRestoredBuild,
            RunnerOutcome::Restored(None) => Key::FeedbackSettingsUpdateRestored,
            RunnerOutcome::Unchanged => Key::FeedbackSettingsUpdateUnchanged,
            RunnerOutcome::Failed => Key::FeedbackSettingsUpdateRunnerFailed,
        };
        let mut text = match &self.outcome {
            RunnerOutcome::Installed(Some(release)) | RunnerOutcome::Restored(Some(release)) => {
                i18n::fmt_in(locale, key, &[("release", &release.label_in(locale))])
            }
            _ => i18n::t_in(locale, key).to_owned(),
        };
        if self.agent_start_failed {
            text.push(' ');
            text.push_str(i18n::t_in(locale, Key::FeedbackSettingsUpdateRestartFailed));
        }
        text
    }
}

/// A newer release offered by `update check`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub release: Release,
    pub size: u64,
    pub release_notes: Option<String>,
    pub release_notes_i18n: Option<BTreeMap<String, LocalizedReleaseNotes>>,
    pub installed: Release,
    pub signer_pin: Option<String>,
}

impl Offer {
    /// Picks the localized release notes entry for `locale` (`en`, `pt-BR`,
    /// `fr`), falling back to `"en"` when the active locale is absent.
    pub fn localized_notes(&self, locale: i18n::Locale) -> Option<&LocalizedReleaseNotes> {
        let i18n = self.release_notes_i18n.as_ref()?;
        i18n.get(i18n::component_tag(locale))
            .or_else(|| i18n.get("en"))
    }

    /// Returns localized highlight bullets for `locale` (falling back to
    /// `"en"`), or an empty slice when only flat `release_notes` exist.
    pub fn localized_highlights(&self, locale: i18n::Locale) -> &[String] {
        self.localized_notes(locale)
            .map_or(&[], |entry| entry.highlights.as_slice())
    }

    /// Picks the localized release notes body for `locale`, falling back to
    /// `"en"` and then to the flat `release_notes` string.
    pub fn localized_body(&self, locale: i18n::Locale) -> Option<&str> {
        self.localized_notes(locale)
            .map(|entry| entry.body.as_str())
            .filter(|body| !body.trim().is_empty())
            .or(self.release_notes.as_deref())
    }
}

fn parse_release_notes_i18n(value: &Value) -> Option<BTreeMap<String, LocalizedReleaseNotes>> {
    if value.is_null() {
        return None;
    }
    let map: BTreeMap<String, LocalizedReleaseNotes> =
        serde_json::from_value(value.clone()).ok()?;
    (!map.is_empty()).then_some(map)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckResult {
    UpToDate { installed: Release },
    NoVerifiedUpdate,
    Available(Offer),
}

pub fn parse_check(value: &Value) -> Option<CheckResult> {
    let installed = Release::from_value(&value["installed"])?;
    match value["state"].as_str()? {
        "up_to_date" => Some(CheckResult::UpToDate { installed }),
        "no_verified_update" => Some(CheckResult::NoVerifiedUpdate),
        "available" => Some(CheckResult::Available(Offer {
            release: Release::from_value(value)?,
            size: value["size"].as_u64()?,
            release_notes: value["release_notes"]
                .as_str()
                .filter(|notes| !notes.trim().is_empty())
                .map(str::to_owned),
            release_notes_i18n: parse_release_notes_i18n(&value["release_notes_i18n"]),
            installed,
            signer_pin: value["signer_pin"].as_str().map(str::to_owned),
        })),
        _ => None,
    }
}

/// `{"progress":{"step":"download","bytes":N,"total":M}}`, the line
/// `update download --json` writes to stderr.
pub fn parse_progress(line: &str) -> Option<(u64, u64)> {
    let value: Value = serde_json::from_str(line).ok()?;
    let progress = value.get("progress")?;
    if progress["step"] != "download" {
        return None;
    }
    Some((progress["bytes"].as_u64()?, progress["total"].as_u64()?))
}

/// One `update` command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Status,
    Check,
    Download,
    Discard,
    Install,
    Confirm,
    Rollback,
    Recover,
    SettingsSet {
        enabled: bool,
        expect_revision: u64,
    },
    ChannelSet {
        channel: UpdateChannel,
        expect_revision: u64,
    },
}

impl Step {
    /// Arguments after `broscribe --json`.
    pub fn args(self) -> Vec<OsString> {
        let words: &[&str] = match self {
            Step::Status => &["update", "status"],
            Step::Check => &["update", "check"],
            Step::Download => &["update", "download"],
            Step::Discard => &["update", "discard"],
            Step::Install => &["update", "install", "--expectation-stdin"],
            Step::Confirm => &["update", "confirm"],
            Step::Rollback => &["update", "rollback", "--expectation-stdin"],
            Step::Recover => &["update", "recover"],
            Step::SettingsSet {
                enabled,
                expect_revision,
            } => {
                let mut args: Vec<OsString> = [
                    "update",
                    "settings",
                    "set",
                    "--enabled",
                    if enabled { "true" } else { "false" },
                    "--expect-revision",
                ]
                .map(OsString::from)
                .into();
                args.push(expect_revision.to_string().into());
                return args;
            }
            Step::ChannelSet {
                channel,
                expect_revision,
            } => {
                let mut args: Vec<OsString> = [
                    "update",
                    "settings",
                    "set",
                    "--channel",
                    channel.as_str(),
                    "--expect-revision",
                ]
                .map(OsString::from)
                .into();
                args.push(expect_revision.to_string().into());
                return args;
            }
        };
        words.iter().map(OsString::from).collect()
    }

    /// Only steps that replace nothing can be stopped midway.
    pub fn cancellable(self) -> bool {
        matches!(self, Step::Check | Step::Download)
    }

    fn running_key(self) -> Key {
        match self {
            Step::Status => Key::UpdateRunningStatus,
            Step::Check => Key::UpdateRunningCheck,
            Step::Download => Key::UpdateRunningDownload,
            Step::Discard => Key::UpdateRunningDiscard,
            Step::Install => Key::UpdateRunningInstall,
            Step::Confirm => Key::UpdateRunningConfirm,
            Step::Rollback => Key::UpdateRunningRollback,
            Step::Recover => Key::UpdateRunningRecover,
            Step::SettingsSet { .. } | Step::ChannelSet { .. } => Key::CommonSaving,
        }
    }
}

/// A replacement waiting for the user's explicit confirmation: exactly the
/// pending update shown, which confirming sends to the CLI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pending {
    Install(Expectation),
    Rollback(Expectation),
}

impl Pending {
    fn step(&self) -> (Step, &Expectation) {
        match self {
            Pending::Install(expected) => (Step::Install, expected),
            Pending::Rollback(expected) => (Step::Rollback, expected),
        }
    }
}

fn architecture(target: &str) -> Option<Key> {
    match target.split('-').next()? {
        "aarch64" if target.ends_with("-darwin") => Some(Key::UpdateReleaseApple),
        "x86_64" if target.ends_with("-darwin") => Some(Key::UpdateReleaseIntel),
        "aarch64" => Some(Key::UpdateReleaseArm),
        "x86_64" => Some(Key::UpdateReleaseX86),
        _ => None,
    }
}

fn replacement_spec_in(locale: Locale, pending: &Pending) -> ConfirmSpec {
    let (update, install) = match pending {
        Pending::Install(update) => (update, true),
        Pending::Rollback(update) => (update, false),
    };
    let from = Release::from(&update.from);
    let to = Release::from(&update.to);
    let label = |release: &Release| {
        let target = architecture(&release.target)
            .map_or(release.target.as_str(), |key| i18n::t_in(locale, key));
        i18n::fmt_in(
            locale,
            Key::UpdateReleaseTarget,
            &[
                ("release", &release.label_in(locale)),
                ("architecture", target),
            ],
        )
    };
    let (destination, replaced, title, action, warning, changes) = if install {
        (
            label(&to),
            label(&from),
            Key::UpdateConfirmInstall,
            Key::UpdateConfirmRestart,
            Key::UpdateConfirmInstallWarning,
            Key::UpdateConfirmInstallChanges,
        )
    } else {
        (
            label(&from),
            label(&to),
            Key::UpdateConfirmRollback,
            Key::UpdateActionRollback,
            Key::UpdateConfirmRollbackWarning,
            Key::UpdateConfirmRollbackChanges,
        )
    };
    let mut spec = ConfirmSpec::new(
        confirm_line(
            "updates-confirm-title",
            i18n::fmt_in(locale, title, &[("release", &destination)]),
        ),
        "updates-confirm",
        "updates-confirm-actions",
        "updates-no",
        confirm_line("updates-yes", i18n::t_in(locale, action)),
    );
    spec.primary_action = true;
    spec.irreversible = false;
    spec.scroll_title = true;
    spec.warning = Some(confirm_line(
        "updates-restart-warning",
        i18n::t_in(locale, warning),
    ));
    spec.changes.push(confirm_line(
        "updates-replacement",
        i18n::fmt_in(
            locale,
            changes,
            &[
                ("release", &replaced),
                ("signature", &update.signer_text_in(locale)),
            ],
        ),
    ));
    spec
}

/// Words for a refused or failed step: its own sentence for a known code,
/// otherwise "Couldn't continue the update. {Cause}." without the code.
fn refusal_text_in(locale: Locale, error: &CliError) -> String {
    known_refusal_in(locale, &error.code).map_or_else(
        || {
            failure_text(
                i18n::t_in(locale, Key::FeedbackSettingsUpdateContinue),
                &error.user_text_in(locale),
                "",
            )
        },
        str::to_owned,
    )
}

#[cfg(test)]
pub fn refusal_text(error: &CliError) -> String {
    refusal_text_in(Locale::EnUs, error)
}

fn update_location_instructions_in(locale: Locale, host: HostPlatform) -> &'static str {
    i18n::t_in(
        locale,
        match host {
            HostPlatform::MacOs => Key::FeedbackSettingsUpdateMove,
            HostPlatform::Windows | HostPlatform::Linux => Key::FeedbackSettingsUpdateReinstall,
        },
    )
}

fn known_refusal_in(locale: Locale, code: &str) -> Option<&'static str> {
    let key = match code {
        "recording_active" => Key::FeedbackSettingsUpdateRecording,
        "update_installing" | "busy" | "update_busy" => Key::FeedbackSettingsUpdateBusy,
        "daemon_unavailable" => Key::FeedbackSettingsUpdateAgentMissing,
        "helper_outdated" => Key::FeedbackSettingsUpdateAgentOutdated,
        "update_agent_registration_required" => Key::FeedbackSettingsUpdateRegister,
        "update_confirm_record_missing" => Key::FeedbackSettingsUpdateVerify,
        "update_agent_unproven" => Key::FeedbackSettingsUpdateUnproven,
        "not_configured" => Key::FeedbackSettingsUpdateOff,
        "update_signature_invalid" | "update_signer_mismatch" => {
            Key::FeedbackSettingsUpdateSignature
        }
        "update_location_unsupported" => {
            return Some(update_location_instructions_in(
                locale,
                NativePlatform::host_platform(),
            ));
        }
        "trust_store_unavailable" => Key::FeedbackSettingsUpdateCertificates,
        CONFIG_STALE => Key::FeedbackSettingsUpdateStale,
        "update_changed" => Key::FeedbackSettingsUpdateChanged,
        "update_foreign_stage" => Key::FeedbackSettingsUpdateForeignStage,
        "cancelled" => Key::FeedbackSettingsUpdateCanceled,
        _ => return None,
    };
    Some(i18n::t_in(locale, key))
}

fn last_check_failure_in(locale: Locale, error: &CliError) -> String {
    match known_refusal_in(locale, &error.code) {
        Some(refusal) => i18n::fmt_in(
            locale,
            Key::FeedbackSettingsUpdateLastCheck,
            &[("cause", refusal)],
        ),
        None => failure_text(
            i18n::t_in(locale, Key::FeedbackSettingsUpdateCheck),
            &error.user_text_in(locale),
            "",
        ),
    }
}

// ---- automatic checks ----

/// Wait after the app starts before the first automatic check, so it never
/// competes with start-up.
pub const FIRST_CHECK_DELAY: Duration = Duration::from_secs(60);
/// Time between automatic checks.
pub const CHECK_PERIOD: TimeDelta = TimeDelta::hours(6);
const RETRY_PERIOD: TimeDelta = TimeDelta::hours(1);
const CHECK_TICK: Duration = Duration::from_secs(15 * 60);

fn check_due(now: DateTime<Utc>, last_attempt: Option<UpdateCheckAttempt>) -> bool {
    last_attempt.is_none_or(|attempt| {
        let period = if attempt.failed {
            RETRY_PERIOD
        } else {
            CHECK_PERIOD
        };
        let elapsed = now - attempt.at;
        elapsed < TimeDelta::zero() || elapsed >= period
    })
}

/// The outcome of the latest check, automatic or manual.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoCheck {
    /// Updates are off or not set up: nothing was run.
    Off,
    Checked(CheckResult),
    /// The check failed: the CLI's answer, or the app's own failure around
    /// it ([`CliError::from_cli`] tells them apart), shown through
    /// [`last_check_failure_in`].
    Failed(CliError),
}

/// The app-wide result of update checks; it outlives every view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpdateHold {
    Waiting(Release),
    Interrupted(Release),
    Held { handed_off: bool },
}

impl UpdateHold {
    fn of(snapshot: &UpdateSnapshot) -> Option<Self> {
        match &snapshot.state {
            UpdateState::AwaitingConfirmation(update) => {
                Some(Self::Waiting(Release::from(&update.to)))
            }
            UpdateState::Interrupted { from, .. } => Some(Self::Interrupted(from.clone())),
            _ if snapshot.admission_held => Some(Self::Held {
                handed_off: snapshot.handed_off || snapshot.admission_in_progress,
            }),
            _ => None,
        }
    }

    fn words_in(&self, locale: Locale) -> String {
        match self {
            Self::Waiting(update) => i18n::fmt_in(
                locale,
                Key::UpdateHoldWaiting,
                &[("version", &update.version)],
            ),
            Self::Interrupted(from) => i18n::fmt_in(
                locale,
                Key::UpdateHoldInterrupted,
                &[("release", &from.label_in(locale))],
            ),
            Self::Held { handed_off: true } => i18n::t_in(locale, Key::UpdateHoldFinishing).into(),
            Self::Held { handed_off: false } => {
                i18n::t_in(locale, Key::UpdateHoldIncomplete).into()
            }
        }
    }
}

/// The app-wide result of update checks; it outlives every view.
#[derive(Default)]
pub struct UpdateNotices {
    latest: Option<AutoCheck>,
    feed_scope: Option<String>,
    // Later lives for this session. Skip comes from the current feed's config.
    later: BTreeMap<String, u64>,
    skipped_build: Option<u64>,
    // Keep a verified notice through transient check failures.
    verified_release: Option<Release>,
    staged_or_installed_build: Option<u64>,
    notice_ready: bool,
    checked_at: Option<chrono::DateTime<chrono::FixedOffset>>,
    check_sequence: u64,
    downloaded: Option<Offer>,
    hold: Option<UpdateHold>,
}

struct GlobalUpdateNotices(Entity<UpdateNotices>);

impl Global for GlobalUpdateNotices {}

impl UpdateNotices {
    pub(crate) fn current(cx: &App) -> Option<&Self> {
        Some(cx.try_global::<GlobalUpdateNotices>()?.0.read(cx))
    }

    /// The app-wide instance, created on first use.
    pub fn global(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<GlobalUpdateNotices>() {
            return global.0.clone();
        }
        let checked_at = ui_state::current(cx)
            .and_then(|state| state.update_notices.last_attempt)
            .map(|attempt| attempt.at.fixed_offset());
        let notices = cx.new(|_| Self {
            checked_at,
            ..Self::default()
        });
        cx.set_global(GlobalUpdateNotices(notices.clone()));
        notices
    }

    pub fn latest(&self) -> Option<&AutoCheck> {
        self.latest.as_ref()
    }

    /// A newer release the latest check offered.
    pub fn offer(&self) -> Option<&Offer> {
        match &self.latest {
            Some(AutoCheck::Checked(CheckResult::Available(offer))) => Some(offer),
            _ => None,
        }
    }

    /// Remember the offer across launches even if Later hides it for this session.
    fn eligible_notice(&self, cx: &App) -> Option<(&str, &Release)> {
        let scope = self.feed_scope.as_deref()?;
        let release = self.verified_release.as_ref()?;
        let dismissed = self
            .saved_notice(cx)
            .and_then(|saved| saved.dismissed_build);
        self.staged_or_installed_build
            .max(dismissed)
            .max(self.skipped_build)
            .is_none_or(|build| release.build > build)
            .then_some((scope, release))
    }

    pub(crate) fn verified_notice(&self, cx: &App) -> Option<(&str, &Release)> {
        self.eligible_notice(cx).filter(|(scope, release)| {
            self.later
                .get(*scope)
                .is_none_or(|build| release.build > *build)
        })
    }

    fn postponed_version(&self, recording: bool, cx: &App) -> Option<String> {
        if self.notice_deferred(recording) {
            return None;
        }
        let (scope, release) = self.eligible_notice(cx)?;
        (self.later.get(scope) == Some(&release.build)).then(|| release.version.clone())
    }

    pub(crate) fn notice_deferred(&self, recording: bool) -> bool {
        recording || self.holding() || !self.notice_ready
    }

    fn visible_offer(&self, recording: bool) -> Option<&Offer> {
        self.offer().filter(|offer| {
            !self.notice_deferred(recording)
                && self
                    .staged_or_installed_build
                    .is_none_or(|build| offer.release.build > build)
        })
    }

    pub(crate) fn verified_check_at(&self, cx: &App) -> Option<DateTime<Utc>> {
        self.offer()?;
        self.saved_notice(cx)?
            .last_attempt
            .filter(|attempt| !attempt.failed)
            .map(|attempt| attempt.at)
    }

    fn invalidate_status(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.notice_ready) {
            cx.notify();
        }
    }

    pub(crate) fn saved_notice<'a>(&self, cx: &'a App) -> Option<&'a ui_state::UpdateNoticeState> {
        let scope = self.feed_scope.as_deref()?;
        let saved = &ui_state::current(cx)?.update_notices;
        (saved.feed_scope.as_deref() == Some(scope)).then_some(saved)
    }

    fn sync_preferences(
        &mut self,
        settings: &UpdateSettings,
        skips: &BTreeMap<String, u64>,
        cx: &mut Context<Self>,
    ) {
        self.set_preferences(settings, cx);
        let skipped = self
            .feed_scope
            .as_ref()
            .and_then(|scope| skips.get(scope))
            .copied();
        if self.skipped_build != skipped {
            self.skipped_build = skipped;
            cx.notify();
        }
    }

    fn set_preferences(&mut self, settings: &UpdateSettings, cx: &mut Context<Self>) {
        if !checks_allowed(settings) {
            if self.feed_scope.take().is_some() || self.latest != Some(AutoCheck::Off) {
                ui_state::remember_update_notice(cx, |saved| saved.last_attempt = None);
                self.skipped_build = None;
                self.checked_at = None;
                self.clear_offer(Some(AutoCheck::Off), cx);
            }
        } else {
            let scope = feed_scope(settings);
            if self.feed_scope != scope || self.latest == Some(AutoCheck::Off) {
                self.skipped_build = None;
                self.feed_scope = scope;
                if let Some(scope) = &self.feed_scope {
                    // Compare with the persisted scope, including on a fresh launch.
                    ui_state::remember_update_notice(cx, |saved| saved.use_scope(scope));
                    self.checked_at = self
                        .saved_notice(cx)
                        .and_then(|saved| saved.last_attempt)
                        .map(|attempt| attempt.at.fixed_offset());
                } else {
                    ui_state::remember_update_notice(cx, |saved| saved.outstanding_offer = None);
                }
                // Keep a matching saved offer solely as a scheduling hint.
                self.check_sequence += 1;
                self.latest = None;
                self.verified_release = None;
                cx.notify();
            }
        }
    }

    pub(crate) fn menu_state(&self, recording: bool) -> crate::menu::UpdateMenu {
        use crate::menu::UpdateMenu;
        if let Some(hold) = &self.hold {
            match hold {
                UpdateHold::Waiting(update) => UpdateMenu::Finish(update.version.clone()),
                _ => UpdateMenu::Recover,
            }
        } else if let Some(offer) = self.visible_offer(recording)
            && self
                .skipped_build
                .is_none_or(|build| offer.release.build > build)
        {
            UpdateMenu::Available(offer.release.version.to_string())
        } else {
            UpdateMenu::Check
        }
    }

    pub(crate) fn set_update_state(&mut self, snapshot: &UpdateSnapshot, cx: &mut Context<Self>) {
        let hold = UpdateHold::of(snapshot).or_else(|| {
            // Failed queries and legacy status replies cannot establish release.
            self.hold.clone().filter(|_| !snapshot.admission_known)
        });
        let installed = snapshot.installed.as_ref().map(|release| release.build);
        let staged = match &snapshot.state {
            UpdateState::Staged(update) | UpdateState::AwaitingConfirmation(update) => {
                Some(update.to.build)
            }
            _ => None,
        };
        let build = installed.max(staged);
        if self.hold != hold || self.staged_or_installed_build != build {
            self.hold = hold;
            self.staged_or_installed_build = build;
            cx.notify();
        }
        if installed.is_some_and(|build| {
            self.verified_release
                .as_ref()
                .is_some_and(|release| build >= release.build)
        }) {
            self.set(None, cx);
        } else if build.is_some_and(|build| {
            self.saved_notice(cx)
                .and_then(|saved| saved.outstanding_offer.as_ref())
                .is_some_and(|offer| build >= offer.build)
        }) {
            ui_state::remember_update_notice(cx, |saved| saved.outstanding_offer = None);
        }
    }

    pub(crate) fn holding(&self) -> bool {
        self.hold.is_some()
    }

    pub(crate) fn observe_hold<V: 'static>(cx: &mut Context<V>) -> Subscription {
        let notices = Self::global(cx);
        let holding = std::cell::Cell::new(notices.read(cx).holding());
        cx.observe(&notices, move |_, notices, cx| {
            let held = notices.read(cx).holding();
            if holding.replace(held) != held {
                cx.notify();
            }
        })
    }

    fn clear_offer(&mut self, latest: Option<AutoCheck>, cx: &mut Context<Self>) {
        self.check_sequence += 1;
        self.set(latest, cx);
    }

    fn set(&mut self, latest: Option<AutoCheck>, cx: &mut Context<Self>) {
        let changed = self.latest != latest;
        self.latest = latest;
        if !matches!(self.latest, Some(AutoCheck::Failed(_))) {
            self.verified_release = self.offer().map(|offer| offer.release.clone());
            let outstanding = self
                .eligible_notice(cx)
                .map(|(_, release)| SavedUpdateOffer {
                    version: release.version.clone(),
                    build: release.build,
                });
            ui_state::remember_update_notice(cx, |saved| saved.outstanding_offer = outstanding);
        }
        if changed {
            cx.notify();
        }
    }

    fn begin_check(&mut self, at: DateTime<Utc>, cx: &mut Context<Self>) -> u64 {
        self.check_sequence += 1;
        // An interrupted attempt follows the same retry interval as a failure.
        ui_state::remember_update_notice(cx, |state| {
            state.last_attempt = Some(UpdateCheckAttempt { at, failed: true });
        });
        self.check_sequence
    }

    fn finish_check(
        &mut self,
        sequence: u64,
        at: DateTime<Utc>,
        outcome: Option<AutoCheck>,
        status_failed: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if sequence != self.check_sequence {
            return false;
        }
        if matches!(&outcome, Some(AutoCheck::Failed(error)) if error.code == CONFIG_STALE) {
            self.feed_scope = None;
            self.clear_offer(None, cx);
            ui_state::remember_update_notice(cx, |saved| saved.last_attempt = None);
            self.checked_at = None;
            cx.notify();
            return true;
        }
        let failed = status_failed || !matches!(outcome, Some(AutoCheck::Checked(_)));
        ui_state::remember_update_notice(cx, |state| {
            state.last_attempt = Some(UpdateCheckAttempt { at, failed });
        });
        self.checked_at = Some(at.fixed_offset());
        // A cancelled manual check still counts as an attempt, but leaves the
        // latest result alone.
        if outcome.is_some() {
            self.set(outcome, cx);
        }
        cx.notify();
        true
    }
}

pub(crate) fn admission_changed(held: bool, cx: &mut App) {
    let Some(view) = cx
        .try_global::<SharedUpdateView>()
        .map(|shared| shared.0.clone())
    else {
        return;
    };
    view.update(cx, |view, cx| {
        view.status_valid_since = Instant::now();
        view.notices.update(cx, |notices, cx| {
            notices.invalidate_status(cx);
            // The agent's refusal is authoritative while durable state loads.
            if held && notices.hold.is_none() {
                notices.hold = Some(UpdateHold::Held { handed_off: true });
                cx.notify();
            }
        });
        view.revalidate_notice(cx);
    });
}

/// Whether `settings` let the updater use the network at all: on, with a
/// feed and at least one trusted key. Everything else is validated by the
/// CLI, which refuses a configuration it does not accept.
pub fn checks_allowed(settings: &UpdateSettings) -> bool {
    settings.enabled && settings.effective_keys().next().is_some()
}

fn check_outcome(result: Result<Value, CliError>) -> AutoCheck {
    match result {
        Ok(value) => parse_check(&value).map_or_else(
            || {
                AutoCheck::Failed(CliError::new(
                    "bad_output",
                    "the check's answer couldn't be read",
                ))
            },
            AutoCheck::Checked,
        ),
        Err(error) => AutoCheck::Failed(error),
    }
}

fn feed_scope(settings: &UpdateSettings) -> Option<String> {
    UpdateConfig::from_settings(settings)
        .ok()
        .map(|config| config.feed_scope())
}

fn check_args(scope: &str) -> Vec<OsString> {
    let mut args = Step::Check.args();
    args.extend(["--expect-feed-scope", scope].map(OsString::from));
    args
}

fn automatic_check(settings: &UpdateSettings, cli: &CliRunner) -> AutoCheck {
    if !checks_allowed(settings) {
        return AutoCheck::Off;
    }
    let scope = match UpdateConfig::from_settings(settings) {
        Ok(config) => config.feed_scope(),
        Err(error) => return AutoCheck::Failed(CliError::from_core(&error)),
    };
    check_outcome(cli.run_blocking(&check_args(&scope), ChildKind::Command))
}

/// Polls for due checks after [`FIRST_CHECK_DELAY`], until this task is dropped.
pub fn start_automatic_checks(state: &Entity<AppState>, cx: &mut App) -> Task<()> {
    let notices = UpdateNotices::global(cx).downgrade();
    let view = UpdateView::shared(state, cx).downgrade();
    let state = state.downgrade();
    cx.spawn(async move |cx| {
        let mut delay = FIRST_CHECK_DELAY;
        let mut first_poll = true;
        loop {
            cx.background_executor().timer(delay).await;
            let retrying = delay.is_zero();
            delay = CHECK_TICK;
            let Ok(sequence_before_load) =
                notices.read_with(cx, |notices, _| notices.check_sequence)
            else {
                return;
            };
            let Ok(view_generation) = view.read_with(cx, |view, _| view.generation) else {
                return;
            };
            let Ok((cli, reload_task)) = state.update(cx, |state, cx| {
                (state.cli().clone(), state.reload_disk_config(cx))
            }) else {
                return;
            };
            let config = reload_task.await;
            let Ok((operation_running, retry_status)) = view.read_with(cx, |view, _| {
                (
                    view.operation_running(),
                    view.status_message.is_some()
                        || view.snapshot.as_ref().is_some_and(|snapshot| {
                            snapshot.settings_revision.is_none() || !snapshot.admission_known
                        }),
                )
            }) else {
                return;
            };
            if operation_running
                || view.read_with(cx, |v, _| v.generation).ok() != Some(view_generation)
            {
                continue;
            }
            // A config observer may have changed the feed. Start a fresh poll
            // on the new sequence. Never use a superseded read to check a feed.
            if notices.read_with(cx, |n, _| n.check_sequence).ok() != Some(sequence_before_load) {
                if !retrying {
                    delay = Duration::ZERO;
                }
                continue;
            }
            let Ok(attempt) = state.update(cx, |state, cx| {
                let config = config.as_ref().unwrap_or_else(|_| state.config());
                let settings = &config.updates;
                let attempt = notices.update(cx, |notices, cx| {
                    notices.sync_preferences(settings, &config.update_skips, cx);
                    if retry_status || !checks_allowed(settings) {
                        return None;
                    }
                    let now = Utc::now();
                    let last_attempt =
                        ui_state::current(cx).and_then(|state| state.update_notices.last_attempt);
                    let outstanding = notices
                        .saved_notice(cx)
                        .is_some_and(|saved| saved.outstanding_offer.is_some());
                    let due = (first_poll && outstanding) || check_due(now, last_attempt);
                    first_poll = false;
                    due.then(|| (notices.begin_check(now, cx), now))
                });
                attempt.ok().flatten()
            }) else {
                return;
            };
            let Some((sequence, at)) = attempt else {
                // Repair a failed local read without contacting the feed, and
                // keep the pane in sync with settings changed outside the app.
                view.update(cx, |view, cx| {
                    let preferences_changed = config.as_ref().is_ok_and(|config| {
                        let enabled = config.updates.enabled;
                        let configured = config.updates.effective_keys().next().is_some();
                        let channel = config.updates.channel.as_str();
                        let built_in_source = config.updates.uses_built_in_source();
                        view.snapshot.as_ref().is_some_and(|snapshot| {
                            (
                                snapshot.enabled,
                                snapshot.configured,
                                snapshot.channel.as_str(),
                            ) != (enabled, configured, channel)
                                || (snapshot.source_reported
                                    && snapshot.built_in_source != built_in_source)
                        })
                    });
                    if retry_status || preferences_changed {
                        view.revalidate_notice(cx);
                    }
                })
                .ok();
                continue;
            };
            let outcome = match config {
                Ok(config) => {
                    cx.background_executor()
                        .spawn(async move { automatic_check(&config.updates, &cli) })
                        .await
                }
                Err(error) => {
                    tracing::warn!(code = error.code, "reading the config for an update check");
                    AutoCheck::Failed(error.into_cli_error())
                }
            };
            if view
                .update(cx, |view, cx| {
                    view.finish_automatic_check(sequence, at, outcome, cx)
                })
                .is_err()
            {
                return;
            }
        }
    })
}

/// The newest download progress of the running step, coalesced: the stderr
/// reader overwrites one slot and wakes the view at most once until it
/// reads, so a flood of progress while the UI is parked holds one value and
/// one wake-up, never a queue.
struct DownloadProgress {
    latest: Mutex<Option<(u64, u64)>>,
    /// `None` once the step ended: no more wake-ups.
    wake: Mutex<Option<mpsc::Sender<()>>>,
}

impl DownloadProgress {
    fn new() -> (Arc<Self>, mpsc::Receiver<()>) {
        let (tx, wake) = mpsc::channel(0);
        let progress = Self {
            latest: Mutex::new(None),
            wake: Mutex::new(Some(tx)),
        };
        (Arc::new(progress), wake)
    }

    fn report(&self, bytes: u64, total: u64) {
        *lock(&self.latest) = Some((bytes, total));
        if let Some(wake) = lock(&self.wake).as_mut() {
            // Full: a wake-up is already pending and reads this value.
            let _ = wake.try_send(());
        }
    }

    /// The newest progress not read yet.
    fn take(&self) -> Option<(u64, u64)> {
        lock(&self.latest).take()
    }

    fn close(&self) {
        lock(&self.wake).take();
    }
}

use broscribe_core::lock;

/// Runs one step's `broscribe --json update …` child through the app's
/// shared [`CliRunner`] transport, which drains stdout (up to its limit) and
/// stderr at once so neither pipe can block the child. Blocks.
///
/// Only [`Step::cancellable`] steps run as a contained tree that `cancel`
/// stops; a child that already exited returns its real answer. Every other
/// step is an ordinary command left to its own terminal result, also when
/// the view or the app goes away: it may already have committed. Download
/// progress (stderr lines, [`parse_progress`]) goes to `progress`; other
/// stderr lines are logged, over-long ones skipped whole by the transport.
fn run_step(
    cli: &CliRunner,
    step: Step,
    args: &[OsString],
    stdin: Option<Vec<u8>>,
    cancel: &Arc<AtomicBool>,
    progress: &Arc<DownloadProgress>,
) -> Result<Value, CliError> {
    match (step, stdin) {
        (Step::Download, None) => {
            let reader = Arc::clone(progress);
            cli.run_blocking_cancellable_progress(
                args,
                ChildKind::Command,
                Arc::clone(cancel),
                move |bytes| {
                    let line = String::from_utf8_lossy(bytes);
                    match parse_progress(&line) {
                        Some((bytes, total)) => reader.report(bytes, total),
                        None if !line.trim().is_empty() => tracing::info!("update: {line}"),
                        None => {}
                    }
                },
            )
        }
        (Step::Check, None) => {
            cli.run_blocking_cancellable(args, ChildKind::Command, Arc::clone(cancel))
        }
        (_, Some(input)) => cli.run_blocking_stdin(args, ChildKind::Command, input),
        (_, None) => cli.run_blocking(args, ChildKind::Command),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Phase {
    Loading,
    Ready,
    Running(Step),
    Downloading {
        bytes: u64,
        total: u64,
    },
    /// The view's [`UpdateView::pending`] confirmation is shown.
    Confirming,
}

/// After an install in this session: what the app must do for the new
/// version to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Restart {
    /// Restart this app on the replaced installation.
    Relaunch,
    /// The update runner replaces BroScribe once the app has quit.
    QuitForRunner,
}

struct CompletedCheck {
    sequence: u64,
    at: DateTime<Utc>,
    outcome: Option<AutoCheck>,
    manual: bool,
}

impl CompletedCheck {
    fn finish(
        self,
        status_failed: bool,
        notices: &Entity<UpdateNotices>,
        cx: &mut App,
    ) -> Option<StepMessage> {
        let message = if self.manual && !status_failed {
            match &self.outcome {
                Some(AutoCheck::Checked(CheckResult::UpToDate { installed })) => {
                    Some(StepMessage::UpToDate(installed.clone()))
                }
                Some(AutoCheck::Checked(CheckResult::NoVerifiedUpdate)) => {
                    Some(StepMessage::Success(Key::UpdateDoneNone))
                }
                _ => None,
            }
        } else {
            None
        };
        notices
            .update(cx, |notices, cx| {
                notices.finish_check(self.sequence, self.at, self.outcome, status_failed, cx)
            })
            .then_some(message)
            .flatten()
    }
}

struct SharedUpdateView(Entity<UpdateView>);

impl Global for SharedUpdateView {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UpdatesPrivacyState {
    Loading,
    Unknown,
    Automatic,
    Off,
    NotSetUp,
}

/// Recovery is cleared by an agent status change, independent of the UI language.
enum StepMessage {
    Success(Key),
    UpToDate(Release),
    Kept(String),
    Failed(Key),
    Refused(CliError),
    RecoveryAgentStopped,
}

/// The settings on disk, read through the app's state; without one (tests),
/// from the file.
async fn reload_config(
    state: Option<WeakEntity<AppState>>,
    cli: &CliRunner,
    cx: &mut gpui::AsyncApp,
) -> std::result::Result<Config, crate::state::ConfigReloadError> {
    if let Some(Ok(task)) =
        state.map(|state| state.update(cx, |state, cx| state.reload_disk_config(cx)))
    {
        return task.await;
    }
    let data_dir = cli.admission().data_dir().to_path_buf();
    cli.spawn(cx.background_executor(), async move {
        Config::load_effective(&data_dir)
            .map(|(config, _)| config)
            .map_err(|error| crate::state::ConfigReloadError::from_core(&error))
    })
    .await
}

pub struct UpdateView {
    cli: CliRunner,
    state: Option<WeakEntity<AppState>>,
    deferred_install: Option<Release>,
    skipping: bool,
    skip_failure: Option<(String, u64)>,
    admin_open: bool,
    admin_copied: bool,
    snapshot: Option<UpdateSnapshot>,
    /// The app-wide check results (automatic and from this view).
    notices: Entity<UpdateNotices>,
    check_when_ready: bool,
    _notices: Subscription,
    _recording: Option<Subscription>,
    phase: Phase,
    /// Shown while [`Phase::Confirming`]: exactly the update named.
    pending: Option<Pending>,
    confirmation_window: Option<gpui::AnyWindowHandle>,
    install_focus: gpui::FocusHandle,
    rollback_focus: gpui::FocusHandle,
    banner_rollback_focus: gpui::FocusHandle,
    message: Option<StepMessage>,
    /// A failed foreground status read, cleared when local status recovers.
    status_message: Option<CliError>,
    last_status_failed: bool,
    kept: bool,
    restart: Option<Restart>,
    /// Stops the running step's child; set only for a
    /// [`Step::cancellable`] step.
    cancel: Arc<AtomicBool>,
    /// Stops the state read in flight once a newer one replaces it or the
    /// view goes away (it only reads).
    reading: Arc<AtomicBool>,
    generation: u64,
    /// Reads started before an eligibility change or a newer applied read are stale.
    status_valid_since: Instant,
    _task: Option<Task<()>>,
    _progress: Option<Task<()>>,
    #[cfg(test)]
    on_quit_for_test: Option<std::rc::Rc<dyn Fn()>>,
}

impl UpdateView {
    /// `cli`: the app's shared runner, whose bounded child transport every
    /// `update` command uses.
    pub fn new(cli: CliRunner, cx: &mut Context<Self>) -> Self {
        let notices = UpdateNotices::global(cx);
        let observe = cx.observe(&notices, |_, _, cx| cx.notify());
        let mut this = Self {
            cli,
            state: None,
            deferred_install: None,
            skipping: false,
            skip_failure: None,
            admin_open: false,
            admin_copied: false,
            snapshot: None,
            notices,
            check_when_ready: false,
            _notices: observe,
            _recording: None,
            phase: Phase::Loading,
            pending: None,
            confirmation_window: None,
            install_focus: cx.focus_handle(),
            rollback_focus: cx.focus_handle(),
            banner_rollback_focus: cx.focus_handle(),
            message: None,
            status_message: None,
            last_status_failed: false,
            kept: false,
            restart: None,
            cancel: Arc::default(),
            reading: Arc::default(),
            generation: 0,
            status_valid_since: Instant::now(),
            _task: None,
            _progress: None,
            #[cfg(test)]
            on_quit_for_test: None,
        };
        this.refresh(cx);
        this
    }

    pub(crate) fn shared(state: &Entity<AppState>, cx: &mut App) -> Entity<Self> {
        if let Some(shared) = cx.try_global::<SharedUpdateView>() {
            return shared.0.clone();
        }
        let cli = state.read(cx).cli().clone();
        let daemon = state.read(cx).daemon().cloned();
        let view = cx.new(|cx| {
            let mut view = Self::new(cli, cx);
            view.state = Some(state.downgrade());
            let config = state.read(cx).config();
            let mut settings = config.updates.clone();
            let mut skips = config.update_skips.clone();
            view.notices.update(cx, |notices, cx| {
                notices.sync_preferences(&settings, &skips, cx)
            });
            cx.observe(state, move |view, state, cx| {
                let config = state.read(cx).config();
                if config.updates != settings || config.update_skips != skips {
                    settings.clone_from(&config.updates);
                    skips.clone_from(&config.update_skips);
                    view.notices.update(cx, |notices, cx| {
                        notices.sync_preferences(&settings, &skips, cx)
                    });
                }
            })
            .detach();
            view._recording = daemon.map(|daemon| {
                let recording = std::cell::Cell::new(view.recording(cx));
                cx.observe(&daemon, move |view, daemon, cx| {
                    let daemon = daemon.read(cx);
                    let current = daemon.record_start_pending() || daemon.panel.recording.is_some();
                    if recording.replace(current) != current {
                        view.status_valid_since = Instant::now();
                        view.notices
                            .update(cx, |notices, cx| notices.invalidate_status(cx));
                        if !current && view.notices.read(cx).verified_release.is_some() {
                            view.revalidate_notice(cx);
                        }
                        cx.notify();
                    }
                })
            });
            view
        });
        cx.set_global(SharedUpdateView(view.clone()));
        view
    }

    fn recording(&self, cx: &App) -> bool {
        self.state
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .and_then(|state| state.read(cx).daemon())
            .is_some_and(|daemon| {
                let daemon = daemon.read(cx);
                daemon.record_start_pending() || daemon.panel.recording.is_some()
            })
    }

    #[cfg(test)]
    pub(crate) fn phase(&self) -> &Phase {
        &self.phase
    }

    #[cfg(test)]
    pub(crate) fn snapshot(&self) -> Option<&UpdateSnapshot> {
        self.snapshot.as_ref()
    }

    fn message_in(&self, locale: Locale) -> Option<(bool, String)> {
        if let Some(error) = &self.status_message {
            return Some((true, refusal_text_in(locale, error)));
        }
        Some(match self.message.as_ref()? {
            StepMessage::Success(key) => (false, i18n::t_in(locale, *key).to_owned()),
            StepMessage::UpToDate(release) => (
                false,
                i18n::fmt_in(
                    locale,
                    Key::UpdateDoneCurrent,
                    &[("release", &release.label_in(locale))],
                ),
            ),
            StepMessage::Kept(version) => (
                false,
                i18n::fmt_in(locale, Key::UpdateDoneKeptVersion, &[("version", version)]),
            ),
            StepMessage::Failed(key) => (true, i18n::t_in(locale, *key).to_owned()),
            StepMessage::Refused(error) => (true, refusal_text_in(locale, error)),
            StepMessage::RecoveryAgentStopped => (
                true,
                i18n::t_in(locale, Key::FeedbackSettingsUpdateRecoveryStopped).to_owned(),
            ),
        })
    }

    pub(crate) fn privacy_summary(&self) -> UpdatesPrivacyState {
        if self.last_status_failed {
            return UpdatesPrivacyState::Unknown;
        }
        if let Some(snapshot) = &self.snapshot {
            if !snapshot.configured {
                UpdatesPrivacyState::NotSetUp
            } else if matches!(snapshot.state, UpdateState::Unavailable { .. }) {
                UpdatesPrivacyState::Unknown
            } else if snapshot.enabled && snapshot.state != UpdateState::Off {
                UpdatesPrivacyState::Automatic
            } else {
                UpdatesPrivacyState::Off
            }
        } else if self.phase == Phase::Loading {
            UpdatesPrivacyState::Loading
        } else {
            UpdatesPrivacyState::Unknown
        }
    }

    #[cfg(test)]
    pub(crate) fn restart(&self) -> Option<Restart> {
        self.restart
    }

    fn operation_running(&self) -> bool {
        matches!(self.phase, Phase::Running(_) | Phase::Downloading { .. })
    }

    fn busy(&self) -> bool {
        self.phase == Phase::Loading || self.operation_running()
    }

    fn apply_config(&self, config: Config, cx: &mut Context<Self>) {
        self.notices.update(cx, |notices, cx| {
            notices.sync_preferences(&config.updates, &config.update_skips, cx)
        });
    }

    // Publish only after a read of the local updater. The phase and any
    // confirmation belong to the foreground operation, not the status read.
    fn apply_local_status(
        &mut self,
        started: Instant,
        config: std::result::Result<Config, crate::state::ConfigReloadError>,
        status: Result<UpdateSnapshot, CliError>,
        mut check: Option<CompletedCheck>,
        cx: &mut Context<Self>,
    ) {
        self.status_valid_since = started;
        // A typed refusal first clears the old source, even if the reload fails.
        if check.as_ref().is_some_and(|check| {
            matches!(&check.outcome, Some(AutoCheck::Failed(error)) if error.code == CONFIG_STALE)
        }) && let Some(check) = check.take()
        {
            check.finish(false, &self.notices, cx);
        }
        match config {
            Ok(config) => self.apply_config(config, cx),
            Err(error) => {
                tracing::warn!(code = error.code, "reloading update settings");
                if matches!(&status, Ok(snapshot) if snapshot.state == UpdateState::Off) {
                    self.notices.update(cx, |notices, cx| {
                        notices.set_preferences(
                            &UpdateSettings {
                                enabled: false,
                                ..Default::default()
                            },
                            cx,
                        );
                    });
                }
            }
        }

        let recording = self.recording(cx);
        let failure = match status {
            Ok(snapshot) => {
                self.last_status_failed = false;
                self.status_message = None;
                if snapshot.agent_running == Some(true)
                    && matches!(self.message, Some(StepMessage::RecoveryAgentStopped))
                {
                    self.message = None;
                }
                if snapshot.state == UpdateState::Off {
                    self.notices.update(cx, |notices, cx| {
                        if notices.latest != Some(AutoCheck::Off) {
                            notices.set(None, cx);
                        }
                    });
                }
                let failure = match &snapshot.state {
                    UpdateState::Off => Some(CliError::new("not_configured", "")),
                    UpdateState::Unavailable { code, message } => {
                        Some(CliError::new(code, message.clone()))
                    }
                    _ => None,
                };
                self.notices.update(cx, |notices, cx| {
                    notices.notice_ready = !recording
                        && snapshot.admission_known
                        && !matches!(
                            snapshot.state,
                            UpdateState::Off | UpdateState::Unavailable { .. }
                        );
                    notices.set_update_state(&snapshot, cx);
                    cx.notify();
                });
                self.snapshot = Some(snapshot);
                failure
            }
            Err(error) => {
                self.last_status_failed = true;
                if let Some(snapshot) = self.snapshot.as_mut() {
                    snapshot.settings_revision = None;
                }
                self.notices
                    .update(cx, |notices, cx| notices.invalidate_status(cx));
                Some(error)
            }
        };

        let status_failed = failure.is_some();
        if let Some(mut check) = check {
            // A definitive negative is still valid when the local read fails.
            if let Some(error) = failure
                && matches!(
                    check.outcome,
                    Some(AutoCheck::Checked(CheckResult::Available(_)))
                )
            {
                check.outcome = Some(AutoCheck::Failed(error));
            }
            if let Some(message) = check.finish(status_failed, &self.notices, cx) {
                self.message = Some(message);
            }
        } else if status_failed && self.notices.read(cx).verified_notice(cx).is_some() {
            ui_state::remember_update_notice(cx, |saved| {
                if saved.last_attempt.is_some_and(|attempt| !attempt.failed) {
                    saved.last_attempt = Some(UpdateCheckAttempt {
                        at: Utc::now(),
                        failed: true,
                    });
                }
            });
        }
        if std::mem::take(&mut self.check_when_ready) && self.status_message.is_none() {
            self.check_from_menu(cx);
        }
        cx.notify();
    }

    fn finish_automatic_check(
        &mut self,
        sequence: u64,
        at: DateTime<Utc>,
        outcome: AutoCheck,
        cx: &mut Context<Self>,
    ) {
        let notices = self.notices.read(cx);
        if notices.check_sequence != sequence {
            return;
        }
        // Withdraw a definitive negative before a foreground operation can
        // supersede the local read. No offer is published at this point.
        if matches!(
            outcome,
            AutoCheck::Checked(CheckResult::UpToDate { .. } | CheckResult::NoVerifiedUpdate)
        ) {
            self.notices.update(cx, |notices, cx| notices.set(None, cx));
        }
        if self.operation_running() {
            return;
        }
        let notices = self.notices.read(cx);
        let needs_status = matches!(outcome, AutoCheck::Checked(_))
            || matches!(&outcome, AutoCheck::Failed(error) if error.code == CONFIG_STALE)
            || notices.verified_release.is_some()
            || self
                .snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.state == UpdateState::Off);
        let check = CompletedCheck {
            sequence,
            at,
            outcome: Some(outcome),
            manual: false,
        };
        if needs_status {
            self.read_notice_status(Some(check), cx);
        } else {
            check.finish(false, &self.notices, cx);
        }
    }

    fn revalidate_notice(&mut self, cx: &mut Context<Self>) {
        self.cancel_closed_confirmation(cx);
        if self.phase == Phase::Ready {
            self.refresh(cx);
        } else if self.phase == Phase::Confirming {
            self.read_notice_status(None, cx);
        }
    }

    fn read_notice_status(&self, check: Option<CompletedCheck>, cx: &mut Context<Self>) {
        let notices = self.notices.read(cx);
        let sequence = notices.check_sequence;
        let source = notices.feed_scope.clone();
        let cli = self.cli.clone();
        let reader = cli.clone();
        let state = self.state.clone();
        let generation = self.generation;
        let started = Instant::now();
        let status_task = cx.background_executor().spawn(async move {
            cli.run_blocking(&Step::Status.args(), ChildKind::Command)
                .map(|value| parse_status(&value))
        });
        cx.spawn(async move |this, cx| {
            let status = status_task.await;
            let config = reload_config(state, &reader, cx).await;
            this.update(cx, |this, cx| {
                if this.operation_running() {
                    return;
                }
                if this.notices.read(cx).check_sequence != sequence {
                    // A change of source invalidates the status as well as the offer.
                    if this.generation == generation && this.notices.read(cx).feed_scope != source {
                        this.revalidate_notice(cx);
                    }
                    return;
                }
                if this.generation != generation || started < this.status_valid_since {
                    if check.is_some() {
                        this.read_notice_status(check, cx);
                    }
                    return;
                }
                if this.phase == Phase::Loading {
                    // This result supersedes the earlier foreground read.
                    this.enter(Phase::Ready);
                    this.generation += 1;
                    this.reading.store(true, Ordering::SeqCst);
                    if let Err(error) = &status {
                        this.status_message = Some(error.clone());
                    }
                }
                this.apply_local_status(started, config, status, check, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Reads the status and the settings again. While a step runs this does
    /// nothing: the step keeps its phase until its own child answered, and
    /// its end reads the state again. A newer read replaces (and stops) one
    /// still in flight.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_after_check(None, cx);
    }

    fn refresh_after_check(&mut self, check: Option<CompletedCheck>, cx: &mut Context<Self>) {
        self.cancel_closed_confirmation(cx);
        if check.is_none()
            && matches!(
                self.phase,
                Phase::Confirming | Phase::Running(_) | Phase::Downloading { .. }
            )
        {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        let started = Instant::now();
        if check.is_none() {
            self.enter(Phase::Loading);
        }
        self.reading.store(true, Ordering::SeqCst);
        self.reading = Arc::default();
        let reading = Arc::clone(&self.reading);
        let cli = self.cli.clone();
        let reader = cli.clone();
        let state = self.state.clone();
        let status_task = cx.background_executor().spawn(async move {
            cli.run_blocking_cancellable(&Step::Status.args(), ChildKind::Command, reading)
                .map(|value| parse_status(&value))
        });
        self._task = Some(cx.spawn(async move |this, cx| {
            let status = status_task.await;
            let config = reload_config(state, &reader, cx).await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                if started < this.status_valid_since {
                    this.refresh_after_check(check, cx);
                    return;
                }
                this.enter(Phase::Ready);
                if let Err(error) = &status {
                    this.status_message = Some(error.clone());
                }
                this.apply_local_status(started, config, status, check, cx);
            })
            .ok();
        }));
        cx.notify();
    }

    fn run(&mut self, step: Step, stdin: Option<Vec<u8>>, cx: &mut Context<Self>) {
        if self.phase != Phase::Ready
            || (matches!(
                step,
                Step::Check | Step::Download | Step::Install | Step::Rollback
            ) && self.recording(cx))
        {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        self.enter(Phase::Running(step));
        self.message = None;
        self.status_message = None;
        self.kept = false;
        self.cancel = Arc::default();
        let cancel = Arc::clone(&self.cancel);
        let cli = self.cli.clone();
        let args = step.args();
        let (progress, mut wake) = DownloadProgress::new();
        let reader = Arc::clone(&progress);
        let task = cx.background_executor().spawn(async move {
            let result = run_step(&cli, step, &args, stdin, &cancel, &reader);
            reader.close();
            result
        });
        self._progress = Some(cx.spawn(async move |this, cx| {
            while wake.next().await.is_some() {
                let Some((bytes, total)) = progress.take() else {
                    continue;
                };
                let updated = this.update(cx, |this, cx| {
                    if this.generation == generation
                        && matches!(
                            this.phase,
                            Phase::Running(Step::Download) | Phase::Downloading { .. }
                        )
                    {
                        this.enter(Phase::Downloading { bytes, total });
                        cx.notify();
                    }
                });
                if updated.is_err() {
                    break;
                }
            }
        }));
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.enter(Phase::Ready);
                this.finished(step, result, cx);
            })
            .ok();
        }));
        cx.notify();
    }

    fn finished_check(
        &mut self,
        sequence: u64,
        at: DateTime<Utc>,
        result: Result<Value, CliError>,
        cx: &mut Context<Self>,
    ) {
        let outcome = match result {
            Err(error) if error.code == "cancelled" => {
                self.message = Some(StepMessage::Refused(error));
                None
            }
            result => {
                let outcome = check_outcome(result);
                if let AutoCheck::Failed(error) = &outcome
                    && error.code == CONFIG_STALE
                {
                    self.message = Some(StepMessage::Refused(error.clone()));
                }
                Some(outcome)
            }
        };
        self.refresh_after_check(
            Some(CompletedCheck {
                sequence,
                at,
                outcome,
                manual: true,
            }),
            cx,
        );
    }

    fn finished(&mut self, step: Step, result: Result<Value, CliError>, cx: &mut Context<Self>) {
        match result {
            Ok(value) => match step {
                Step::Download => {
                    let unavailable = matches!(
                        value["state"].as_str(),
                        Some("no_verified_update" | "up_to_date")
                    );
                    if unavailable {
                        self.message = Some(StepMessage::Success(Key::UpdateDoneNone));
                    }
                    self.notices.update(cx, |notices, cx| {
                        if !unavailable {
                            notices.downloaded = notices.offer().cloned();
                            notices.staged_or_installed_build = notices
                                .staged_or_installed_build
                                .max(value["to"]["build"].as_u64());
                        }
                        notices.clear_offer(None, cx);
                    });
                }
                Step::Install => {
                    self.notices
                        .update(cx, |notices, cx| notices.clear_offer(None, cx));
                    let handed_off = value["state"] == "handed_off";
                    self.restart = Some(if handed_off {
                        Restart::QuitForRunner
                    } else {
                        Restart::Relaunch
                    });
                    self.message = Some(StepMessage::Success(if handed_off {
                        Key::UpdateDoneInstallQuit
                    } else {
                        Key::UpdateDoneInstallRestart
                    }));
                }
                Step::Confirm => {
                    self.kept = true;
                    cx.spawn(async move |this, cx| {
                        cx.background_executor().timer(Duration::from_secs(8)).await;
                        let _ = this.update(cx, |view, cx| {
                            if view.kept
                                && view.status_message.is_none()
                                && !view.notices.read(cx).holding()
                            {
                                view.dismiss_kept(cx);
                            }
                        });
                    })
                    .detach();
                    let version =
                        self.snapshot
                            .as_ref()
                            .and_then(|snapshot| match &snapshot.state {
                                UpdateState::AwaitingConfirmation(update) => {
                                    Some(update.to.version.as_str())
                                }
                                _ => None,
                            });
                    self.message = Some(match version {
                        Some(version) => StepMessage::Kept(version.to_owned()),
                        None => StepMessage::Success(Key::UpdateDoneKept),
                    });
                    self.restart = None;
                }
                Step::Rollback => {
                    self.restart = None;
                    self.message = Some(StepMessage::Success(if value["state"] == "handed_off" {
                        Key::UpdateDoneRollbackQuit
                    } else {
                        Key::UpdateDoneRollbackRestart
                    }));
                    if value["state"] == "handed_off" {
                        self.restart = Some(Restart::QuitForRunner);
                    } else {
                        self.restart = Some(Restart::Relaunch);
                    }
                }
                Step::Discard => {
                    self.message = Some(StepMessage::Success(Key::UpdateDoneDiscard));
                }
                Step::Recover => {
                    self.message = Some(if value["admission"]["agent"] == "not_running" {
                        StepMessage::RecoveryAgentStopped
                    } else {
                        StepMessage::Success(Key::UpdateDoneRecover)
                    });
                }
                Step::SettingsSet { enabled, .. } => {
                    self.message = Some(StepMessage::Success(Key::UpdateDoneAutomatic));
                    if !enabled {
                        self.notices.update(cx, |notices, cx| {
                            notices.set_preferences(
                                &UpdateSettings {
                                    enabled: false,
                                    ..Default::default()
                                },
                                cx,
                            );
                        });
                    }
                }
                Step::ChannelSet { channel, .. } => {
                    self.message = Some(StepMessage::Success(Key::UpdateDoneChannel));
                    let enabled = self.snapshot.as_ref().is_none_or(|s| s.enabled);
                    let settings = self
                        .state
                        .as_ref()
                        .and_then(|state| state.upgrade())
                        .map(|state| state.read(cx).config().updates.clone())
                        .unwrap_or_default();
                    self.notices.update(cx, |notices, cx| {
                        notices.set_preferences(
                            &UpdateSettings {
                                enabled,
                                channel: channel.as_str().into(),
                                ..settings
                            },
                            cx,
                        );
                    });
                }
                Step::Status | Step::Check => {}
            },
            Err(e) => {
                let message = match (step, e.code.as_str()) {
                    (Step::Confirm, "update_agent_registration_required") => {
                        StepMessage::Failed(Key::FeedbackSettingsUpdateKeepRegister)
                    }
                    (Step::Confirm, "update_agent_unproven") => {
                        StepMessage::Failed(Key::FeedbackSettingsUpdateKeepUnproven)
                    }
                    (Step::Rollback | Step::Recover, "update_restored_agent_start_required") => {
                        self.restart = Some(Restart::Relaunch);
                        self.notices.update(cx, |notices, cx| {
                            // The restored build is in place and its admission is still held.
                            notices.hold = Some(UpdateHold::Held { handed_off: false });
                            cx.notify();
                        });
                        StepMessage::Failed(Key::FeedbackSettingsUpdateRecovered)
                    }
                    _ => StepMessage::Refused(e),
                };
                self.message = Some(message);
            }
        }
        self.refresh(cx);
    }

    pub fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Ready || self.recording(cx) {
            return;
        }
        self.generation += 1;
        self.enter(Phase::Running(Step::Check));
        self.message = None;
        self.status_message = None;
        self.kept = false;
        self.cancel = Arc::default();
        let cancel = Arc::clone(&self.cancel);
        let cli = self.cli.clone();
        let state = self.state.clone();
        self._task = Some(cx.spawn(async move |this, cx| {
            let config = reload_config(state, &cli, cx).await;
            let Ok(Some((at, sequence, scope))) = this.update(cx, |this, cx| {
                let scope = (|| {
                    if cancel.load(Ordering::SeqCst) {
                        return Err(CliError::new("cancelled", ""));
                    }
                    if this.recording(cx) {
                        return Err(CliError::new("recording_active", ""));
                    }
                    let config = config.map_err(crate::state::ConfigReloadError::into_cli_error)?;
                    let scope = UpdateConfig::from_settings(&config.updates)
                        .map(|config| config.feed_scope())
                        .map_err(|error| CliError::from_core(&error));
                    this.apply_config(config, cx);
                    scope
                })();
                match scope {
                    Ok(scope) => {
                        let at = Utc::now();
                        let sequence = this
                            .notices
                            .update(cx, |notices, cx| notices.begin_check(at, cx));
                        Some((at, sequence, scope))
                    }
                    Err(error) => {
                        this.enter(Phase::Ready);
                        this.message = Some(StepMessage::Refused(error.clone()));
                        if error.code == "not_configured" {
                            this.refresh(cx);
                        }
                        cx.notify();
                        None
                    }
                }
            }) else {
                return;
            };
            let result = cx
                .background_executor()
                .spawn(async move {
                    cli.run_blocking_cancellable(&check_args(&scope), ChildKind::Command, cancel)
                })
                .await;
            this.update(cx, |this, cx| {
                this.finished_check(sequence, at, result, cx);
            })
            .ok();
        }));
        cx.notify();
    }

    pub(crate) fn check_from_menu(&mut self, cx: &mut Context<Self>) {
        if self.phase == Phase::Loading {
            self.check_when_ready = true;
        } else if self.phase == Phase::Ready
            && !self.recording(cx)
            && !self.notices.read(cx).holding()
            && self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| matches!(snapshot.state, UpdateState::Idle))
        {
            self.check_for_updates(cx);
        }
    }

    pub fn download(&mut self, cx: &mut Context<Self>) {
        self.run(Step::Download, None, cx);
    }

    /// Stops a check or a download (nothing is replaced by either): their
    /// contained child is stopped, unless it already answered, whose real
    /// answer then stands. Any other step keeps running to its own result.
    pub fn cancel(&mut self, _cx: &mut Context<Self>) {
        if self.cancellable() {
            self.cancel.store(true, Ordering::SeqCst);
        }
    }

    pub fn discard(&mut self, cx: &mut Context<Self>) {
        self.run(Step::Discard, None, cx);
    }

    /// The replacement awaiting confirmation: set only together with
    /// [`Phase::Confirming`], cleared by every other phase.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> Option<&Pending> {
        self.pending.as_ref()
    }

    /// Every phase change but showing a confirmation; a shown confirmation
    /// ends with it.
    fn enter(&mut self, phase: Phase) {
        self.pending = None;
        self.confirmation_window = None;
        self.phase = phase;
    }

    fn ask(&mut self, pending: Pending, cx: &mut Context<Self>) {
        self.pending = Some(pending);
        self.phase = Phase::Confirming;
        cx.notify();
    }

    /// Settings and the main card require fresh evidence that the agent can admit an install.
    fn installable_update(&self, cx: &App) -> Option<&Expectation> {
        let snapshot = self.snapshot.as_ref()?;
        if self.phase != Phase::Ready
            || self.last_status_failed
            || !snapshot.admission_known
            || snapshot.admission_held
            || snapshot.agent_running != Some(true)
            || self.recording(cx)
        {
            return None;
        }
        match &snapshot.state {
            UpdateState::Staged(update) => Some(update),
            _ => None,
        }
    }

    /// Shows the install confirmation for exactly the staged update the
    /// last status reported; nothing is sent yet.
    pub fn request_install(&mut self, cx: &mut Context<Self>) {
        if let Some(update) = self.installable_update(cx) {
            self.ask(Pending::Install(update.clone()), cx);
        }
    }

    /// Shows the rollback confirmation for exactly the installed update the
    /// last status reported; nothing is sent yet.
    pub fn request_rollback(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Ready || self.recording(cx) {
            return;
        }
        let Some(UpdateState::AwaitingConfirmation(update)) =
            self.snapshot.as_ref().map(|s| &s.state)
        else {
            return;
        };
        self.ask(Pending::Rollback(update.clone()), cx);
    }

    fn open_replacement(
        &mut self,
        install: bool,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.phase != Phase::Ready || window.has_active_dialog(cx) {
            return;
        }
        if install {
            self.request_install(cx);
        } else {
            self.request_rollback(cx);
        }
        let Some(pending) = self.pending.clone() else {
            return;
        };
        self.confirmation_window = Some(window.window_handle());
        let cancel = cx.weak_entity();
        let confirm = cancel.clone();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| Some(replacement_spec_in(i18n::locale(cx), &pending)),
            move |_, cx| {
                let _ = cancel.update(cx, |this, cx| this.cancel_pending(cx));
                true
            },
            move |_, cx| {
                let _ = confirm.update(cx, |this, cx| this.confirm_pending(cx));
                true
            },
        );
    }

    fn replacement_button(
        &self,
        install: bool,
        id: &'static str,
        disabled: bool,
        reason: &'static str,
        cx: &Context<Self>,
    ) -> Button {
        let focus = match id {
            "updates-install" => &self.install_focus,
            "updates-rollback" => &self.rollback_focus,
            _ => &self.banner_rollback_focus,
        }
        .clone();
        Button::new(id)
            .debug_selector(move || id.to_owned())
            .label(i18n::t(
                if install {
                    Key::UpdateActionInstall
                } else {
                    Key::UpdateActionRollback
                },
                cx,
            ))
            .outline()
            .track_focus(&focus)
            .map(|button| kit::disable_with_reason(button, disabled, reason, cx))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_replacement(install, focus.clone(), window, cx)
            }))
    }

    /// Runs the confirmed replacement for exactly the update confirmed
    /// (`--expectation-stdin`). A refusal because the pending update changed
    /// (`update_changed`) only reloads the state: the user confirms again.
    pub fn confirm_pending(&mut self, cx: &mut Context<Self>) {
        if self.phase != Phase::Confirming {
            return;
        }
        let Some(pending) = self.pending.take() else {
            return;
        };
        self.enter(Phase::Ready);
        if self.recording(cx) {
            self.message = Some(StepMessage::Failed(
                Key::FeedbackSettingsUpdateFinishRecording,
            ));
            cx.notify();
            return;
        }
        if self.refuse_exit_for_drafts(cx) {
            return;
        }
        let (step, expected) = pending.step();
        match serde_json::to_vec(expected) {
            Ok(expected) => self.run(step, Some(expected), cx),
            Err(e) => {
                tracing::warn!(error = %e, "writing the confirmed update");
                self.message = Some(StepMessage::Refused(CliError::new("internal", "")));
                cx.notify();
            }
        }
    }

    fn cancel_closed_confirmation(&mut self, cx: &mut Context<Self>) {
        if self
            .confirmation_window
            .is_some_and(|handle| !cx.windows().contains(&handle))
        {
            self.cancel_pending(cx);
        }
    }

    pub fn cancel_pending(&mut self, cx: &mut Context<Self>) {
        if self.phase == Phase::Confirming {
            self.enter(Phase::Ready);
            cx.notify();
        }
    }

    pub fn keep(&mut self, cx: &mut Context<Self>) {
        // The CLI and agent on disk can already be new while this UI is still old.
        if self.restart.is_some() {
            return;
        }
        if self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| matches!(snapshot.state, UpdateState::AwaitingConfirmation(_)))
        {
            self.run(Step::Confirm, None, cx);
        }
    }

    pub fn recover(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.notices.read(cx).hold,
            Some(UpdateHold::Interrupted(_) | UpdateHold::Held { handed_off: false })
        ) {
            self.run(Step::Recover, None, cx);
        }
    }

    /// Saves the check preference only if the shown revision still applies.
    pub fn set_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let Some(expect_revision) = self.snapshot.as_ref().and_then(|s| s.settings_revision) else {
            return;
        };
        self.run(
            Step::SettingsSet {
                enabled,
                expect_revision,
            },
            None,
            cx,
        );
    }

    /// Saves the built-in release channel (`stable` or `nightly`) only if the
    /// shown revision still applies and no update is pending.
    pub fn set_channel(&mut self, channel: UpdateChannel, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return;
        };
        if !snapshot.built_in_source
            || snapshot.channel == channel.as_str()
            || !matches!(snapshot.state, UpdateState::Idle | UpdateState::Off)
            || self.notices.read(cx).holding()
        {
            return;
        }
        let Some(expect_revision) = snapshot.settings_revision else {
            return;
        };
        self.run(
            Step::ChannelSet {
                channel,
                expect_revision,
            },
            None,
            cx,
        );
    }
}

impl Drop for UpdateView {
    fn drop(&mut self) {
        // A state read, a check or a download stops with the view; anything
        // else finishes.
        self.reading.store(true, Ordering::SeqCst);
        if self.cancellable() {
            self.cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// The download's fraction and its words.
fn download_progress_in(locale: Locale, bytes: u64, total: u64) -> (f32, String) {
    let fraction = if total == 0 {
        0.0
    } else {
        (bytes as f64 / total as f64) as f32
    };
    let text = if total == 0 {
        i18n::t_in(locale, Key::UpdateRunningDownload).to_owned()
    } else {
        let percent = crate::ui::format::progress_percent_in(locale, f64::from(fraction))
            .expect("a ratio between two byte counts is finite");
        i18n::fmt_in(locale, Key::UpdateRunningProgress, &[("percent", &percent)])
    };
    (fraction, text)
}

/// One piece of the view, top to bottom.
#[allow(
    clippy::large_enum_variant,
    reason = "Each part moves straight into this render's element tree; boxing would allocate \
              every line on every render."
)]
enum Part {
    /// An identified accessible node labelled with what it shows: a line of
    /// text, the download's progress, or the confirmation naming the update
    /// (its description the whole disclosure).
    Node(Stateful<Div>),
    /// A button or a row of them.
    Control(AnyElement),
}

impl Part {
    fn control(element: impl IntoElement) -> Self {
        Part::Control(element.into_any_element())
    }
}

impl UpdateView {
    fn release_notes(locale: Locale, notes: Option<&str>) -> Part {
        Part::Node(
            text_line(
                "updates-release-notes",
                Role::Label,
                notes
                    .unwrap_or_else(|| i18n::t_in(locale, Key::UpdateNotesMissing))
                    .to_owned(),
            )
            .text_role(TextRole::Body),
        )
    }

    fn facts(&self, cx: &Context<Self>) -> Vec<Part> {
        let Some(snapshot) = &self.snapshot else {
            return Vec::new();
        };
        let notices = self.notices.read(cx);
        let locale = i18n::locale(cx);
        let auto_label = i18n::t_in(locale, Key::UpdateAutoLabel);
        let channel_label = i18n::t_in(locale, Key::UpdateChannelLabel);
        let checked = notices
            .checked_at
            .as_ref()
            .map(|at| crate::ui::format::local_date_time_in(locale, at))
            .unwrap_or_else(|| i18n::t_in(locale, Key::UpdateNeverChecked).into());
        let installed = snapshot
            .installed
            .as_ref()
            .map(|release| {
                i18n::fmt_in(
                    locale,
                    Key::UpdateInstalled,
                    &[("release", &release.label_in(locale))],
                )
            })
            .unwrap_or_else(|| i18n::t_in(locale, Key::UpdateUnsupported).into());
        let idle = self.phase == Phase::Ready;
        let recording = self.recording(cx);
        let can_check =
            matches!(snapshot.state, UpdateState::Idle) && idle && !recording && !notices.holding();
        let mut parts = vec![
            Part::Node(kit::fact_row(
                "updates-version",
                i18n::t(Key::UpdateVersion, cx),
                installed,
                cx,
            )),
            Part::control(
                crate::views::settings::row()
                    .child(kit::fact_row(
                        "updates-last-checked",
                        i18n::t(Key::UpdateLastChecked, cx),
                        checked,
                        cx,
                    ))
                    .child(kit::disable_with_reason(
                        kit::wrapping_action(
                            Button::new("updates-check")
                                .debug_selector(|| "updates-check".into())
                                .outline(),
                            i18n::t_menu_in(locale, MenuKey::MenuUpdateCheck, false),
                            kit::CONTROL_MD,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.check_for_updates(cx))),
                        !can_check,
                        if recording {
                            i18n::t(Key::UpdateWaitRecording, cx)
                        } else if !snapshot.configured {
                            i18n::t(Key::UpdateWaitSetup, cx)
                        } else if !snapshot.enabled {
                            i18n::t(Key::UpdateWaitAutomatic, cx)
                        } else {
                            i18n::t(Key::UpdateWaitStep, cx)
                        },
                        cx,
                    )),
            ),
            Part::control(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        crate::views::settings::row()
                            .child(
                                text_line("updates-auto-label", Role::Label, auto_label)
                                    .min_w_0()
                                    .max_w_full()
                                    .whitespace_normal(),
                            )
                            .child(super::render::switch_with_words(
                                "updates-auto-state",
                                auto_label,
                                snapshot.enabled,
                                div().debug_selector(|| "updates-auto".into()).child(
                                    Switch::new("updates-auto")
                                        .accessibility_label(auto_label)
                                        .small()
                                        .checked(snapshot.enabled)
                                        .disabled(
                                            !snapshot.configured
                                                || snapshot.settings_revision.is_none()
                                                || !idle,
                                        )
                                        .on_click(cx.listener(|this, enabled: &bool, _, cx| {
                                            this.set_enabled(*enabled, cx)
                                        })),
                                ),
                                cx,
                            )),
                    )
                    .child(
                        text_line(
                            "updates-auto-help",
                            Role::Label,
                            i18n::t_in(locale, Key::UpdateAutoHelp),
                        )
                        .text_role(TextRole::Caption),
                    ),
            ),
            Part::control({
                let pending_update =
                    !matches!(snapshot.state, UpdateState::Idle | UpdateState::Off)
                        || notices.holding();
                let can_change_channel = snapshot.configured
                    && snapshot.built_in_source
                    && snapshot.settings_revision.is_some()
                    && idle
                    && !pending_update;
                let mut group = ChoiceGroup::new(
                    kit::choice_row().debug_selector(|| "updates-channel".into()),
                    "updates-channel",
                    channel_label,
                );
                for choice in UpdateChannel::ALL {
                    group = group.option(kit::radio_option(
                        choice.id(),
                        choice.label_in(locale),
                        snapshot.channel == choice.as_str(),
                        can_change_channel,
                        cx,
                        move |this, _, cx| this.set_channel(choice, cx),
                    ));
                }
                let note = if !snapshot.built_in_source {
                    Key::UpdateChannelCustom
                } else if pending_update {
                    Key::UpdateChannelPending
                } else {
                    Key::UpdateChannelHelp
                };
                kit::field_heading(
                    "updates-channel-title",
                    channel_label,
                    Some((
                        "updates-channel-help".into(),
                        i18n::t_in(locale, note).into(),
                    )),
                    |_| group,
                    cx,
                )
            }),
        ];
        if let Some(AutoCheck::Failed(error)) = notices.latest() {
            parts.push(Part::Node(kit::status_line(
                "updates-last-check",
                StatusKind::Failed,
                last_check_failure_in(locale, error),
                cx,
            )));
        }
        if !snapshot.configured {
            parts.push(Part::Node(kit::status_line(
                "updates-not-configured",
                StatusKind::Info,
                i18n::t(Key::UpdateNotConfigured, cx),
                cx,
            )));
            parts.push(Part::control(
                kit::disclosure(
                    "updates-admin",
                    i18n::t(Key::UpdateAdminLabel, cx),
                    self.admin_open,
                    cx,
                    |this, _, cx| {
                        this.admin_open = !this.admin_open;
                        this.admin_copied = false;
                        cx.notify();
                    },
                )
                .debug_selector(|| "updates-admin".into()),
            ));
            if self.admin_open {
                parts.push(Part::Node(text_line(
                    "updates-admin-help",
                    Role::Label,
                    i18n::t(Key::UpdateAdminHelp, cx),
                )));
                parts.push(Part::control(
                    crate::views::settings::row()
                        .child(
                            text_line("updates-admin-command", Role::Code, ADMIN_COMMAND)
                                .min_w_0()
                                .max_w_full()
                                .whitespace_normal()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_role(TextRole::Mono),
                        )
                        .child(
                            kit::button(
                                "updates-admin-copy",
                                i18n::t(Key::MenuEditCopy, cx),
                                true,
                                cx,
                                |this, _, cx| {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                        ADMIN_COMMAND.into(),
                                    ));
                                    this.admin_copied = true;
                                    cx.notify();
                                },
                            )
                            .debug_selector(|| "updates-admin-copy".into())
                            .outline(),
                        ),
                ));
                if self.admin_copied {
                    parts.push(Part::Node(kit::status_line(
                        "updates-admin-copied",
                        StatusKind::Done,
                        i18n::t(Key::TemplatesCopied, cx),
                        cx,
                    )));
                }
            }
        }
        parts
    }

    fn visible_hold<'a>(&'a self, cx: &'a App) -> Option<&'a UpdateHold> {
        self.notices
            .read(cx)
            .hold
            .as_ref()
            .filter(|hold| self.restart.is_none() || !matches!(hold, UpdateHold::Waiting(_)))
    }

    fn install_wait_reason(&self, cx: &App) -> &'static str {
        let reason = match self.snapshot.as_ref() {
            Some(s) if self.last_status_failed || !s.admission_known => Key::UpdateWaitStatus,
            Some(s) if s.agent_running != Some(true) => Key::UpdateWaitAgent,
            Some(s) if s.admission_held => Key::UpdateWaitRecovery,
            _ if self.recording(cx) => Key::UpdateWaitInstall,
            _ => Key::UpdateWaitBusy,
        };
        i18n::t(reason, cx)
    }

    fn hold_banner(&self, hold: &UpdateHold, id: &'static str, cx: &Context<Self>) -> Div {
        let idle = self.phase == Phase::Ready && !self.recording(cx);
        kit::banner(
            id,
            StatusKind::Attention,
            Role::Status,
            hold.words_in(i18n::locale(cx)),
            cx,
        )
        .child(
            crate::views::settings::row()
                .min_w_0()
                .max_w_full()
                .map(|row| match hold {
                    UpdateHold::Waiting(_) => row
                        .child(
                            kit::button(
                                "updates-keep",
                                i18n::t(Key::UpdateActionKeep, cx),
                                idle,
                                cx,
                                |this, _, cx| this.keep(cx),
                            )
                            .debug_selector(|| "updates-keep".into())
                            .map(|button| kit::primary(button, !idle, cx)),
                        )
                        .child(self.replacement_button(
                            false,
                            if id == "main-update-hold" {
                                "main-update-rollback"
                            } else {
                                "updates-rollback"
                            },
                            !idle,
                            i18n::t(Key::UpdateWaitStep, cx),
                            cx,
                        )),
                    UpdateHold::Interrupted(_) => row.child(
                        kit::button(
                            "updates-recover",
                            i18n::t(Key::UpdateActionRecover, cx),
                            idle,
                            cx,
                            |this, _, cx| this.recover(cx),
                        )
                        .map(|button| kit::primary(button, !idle, cx)),
                    ),
                    UpdateHold::Held { handed_off: false } => row.child(
                        kit::button(
                            "updates-release",
                            i18n::t(Key::UpdateActionFinish, cx),
                            idle,
                            cx,
                            |this, _, cx| this.recover(cx),
                        )
                        .debug_selector(|| "updates-release".into())
                        .outline(),
                    ),
                    UpdateHold::Held { handed_off: true } => row,
                }),
        )
    }

    /// The running step can be stopped: a check or a download.
    fn cancellable(&self) -> bool {
        match self.phase {
            Phase::Running(step) => step.cancellable(),
            Phase::Downloading { .. } => true,
            _ => false,
        }
    }

    /// Everything the view shows, in order. Every text, status, alert and
    /// the confirmation is a [`Part::Node`] carrying its actual words.
    fn refuse_exit_for_drafts(&mut self, cx: &mut Context<Self>) -> bool {
        if !super::exit_drafts_pending(cx) {
            return false;
        }
        self.message = Some(StepMessage::Failed(Key::FeedbackSettingsExitDrafts));
        cx.notify();
        true
    }

    fn trigger_restart(&mut self, restart: Restart, cx: &mut Context<Self>) {
        if self.restart == Some(restart)
            && !self.busy()
            && !self.recording(cx)
            && !self.refuse_exit_for_drafts(cx)
        {
            match restart {
                Restart::Relaunch => cx.restart(),
                Restart::QuitForRunner => {
                    #[cfg(test)]
                    if let Some(on_quit) = &self.on_quit_for_test {
                        on_quit();
                    }
                    cx.quit();
                }
            }
        }
    }

    fn parts(&self, cx: &Context<Self>) -> Vec<Part> {
        use crate::ui::kit::{StatusKind, status_line, status_without_wait_clock};
        let busy = self.busy();
        let locale = i18n::locale(cx);
        let mut parts = vec![Part::Node(
            title("updates-title", i18n::t(Key::SettingsPageUpdatesTitle, cx)).aria_level(2),
        )];
        parts.extend(self.facts(cx));
        match (&self.phase, &self.pending) {
            (Phase::Loading, _) => parts.push(Part::Node(status_line(
                "updates-status",
                StatusKind::Pending,
                i18n::t(Key::UpdateRunningStatus, cx),
                cx,
            ))),
            (Phase::Running(step), _) => parts.push(Part::Node(status_line(
                "updates-status",
                StatusKind::Pending,
                i18n::t_in(locale, step.running_key()),
                cx,
            ))),
            (Phase::Downloading { bytes, total }, _) => {
                let (fraction, label) = download_progress_in(locale, *bytes, *total);
                let status = if *total > 0 {
                    status_without_wait_clock(
                        "updates-status",
                        StatusKind::Pending,
                        label.clone(),
                        cx,
                    )
                } else {
                    status_line("updates-status", StatusKind::Pending, label.clone(), cx)
                };
                parts.push(Part::Node(status));
                if *total > 0 {
                    parts.push(Part::control(crate::ui::kit::progress(
                        "updates-progress",
                        label,
                        fraction,
                    )));
                }
            }
            (Phase::Ready | Phase::Confirming, _) => {}
        }
        if let Some((error, text)) = self.message_in(locale) {
            parts.push(Part::Node(status_line(
                "updates-message",
                if error {
                    StatusKind::Failed
                } else {
                    StatusKind::Done
                },
                text,
                cx,
            )));
        }
        if self.cancellable() {
            parts.push(Part::control(
                Button::new("updates-cancel")
                    .label(i18n::t(Key::CommonCancel, cx))
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
            ));
        }
        if let Some(restart) = self.restart {
            let recording = self.recording(cx);
            let reason = if recording {
                i18n::t(Key::UpdateWaitRecording, cx)
            } else {
                i18n::t(Key::UpdateWaitBusy, cx)
            };
            parts.push(Part::control(match restart {
                Restart::Relaunch => Button::new("updates-restart")
                    .label(i18n::t(Key::UpdateActionRestart, cx))
                    .map(|button| {
                        crate::ui::kit::disable_with_reason(button, busy || recording, reason, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.trigger_restart(restart, cx))),
                Restart::QuitForRunner => Button::new("updates-quit")
                    .label(i18n::t(Key::CommonQuitBroscribe, cx))
                    .map(|button| {
                        crate::ui::kit::disable_with_reason(button, busy || recording, reason, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.trigger_restart(restart, cx))),
            }));
        }
        let Some(snapshot) = &self.snapshot else {
            return parts;
        };
        let note = |id: &'static str, role: Role, text: String| {
            Part::Node(match role {
                Role::Alert => status_line(id, StatusKind::Failed, text, cx),
                Role::Status => status_line(id, StatusKind::Info, text, cx),
                _ => text_line(id, role, text).text_role(TextRole::Caption),
            })
        };
        if let Some(runner) = &snapshot.runner {
            parts.push(note("updates-runner", Role::Status, runner.text_in(locale)));
        }
        if snapshot.handed_off {
            parts.push(note(
                "updates-handed-off",
                Role::Status,
                i18n::t(Key::UpdateHandedOff, cx).into(),
            ));
        }
        let confirming = self.phase == Phase::Confirming;
        let idle = !busy && !confirming;
        match &snapshot.state {
            UpdateState::Off => {}
            UpdateState::Unavailable { code, message } => {
                parts.push(note(
                    "updates-state",
                    Role::Alert,
                    refusal_text_in(locale, &CliError::new(code, message.clone())),
                ));
                parts.push(Part::control(
                    Button::new("updates-retry")
                        .label(i18n::t(Key::CommonTryAgain, cx))
                        .map(|button| {
                            crate::ui::kit::disable_with_reason(
                                button,
                                !idle,
                                i18n::t(Key::UpdateWaitBusy, cx),
                                cx,
                            )
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                ));
            }
            UpdateState::Idle => {
                if let Some(offer) = self.notices.read(cx).visible_offer(self.recording(cx)) {
                    parts.push(note(
                        "updates-offer",
                        Role::Status,
                        i18n::fmt(
                            Key::UpdateOffer,
                            &[
                                ("version", &offer.release.version),
                                ("size", &crate::ui::format::bytes_in(locale, offer.size)),
                                ("installed", &offer.installed.version),
                            ],
                            cx,
                        ),
                    ));
                    parts.push(Self::release_notes(locale, offer.localized_body(locale)));
                    parts.push(Part::control(
                        Button::new("updates-download")
                            .label(i18n::t(Key::CommonDownload, cx))
                            .map(|button| {
                                crate::ui::kit::disable_with_reason(
                                    button,
                                    !idle || self.recording(cx),
                                    i18n::t(Key::UpdateWaitBusy, cx),
                                    cx,
                                )
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.download(cx))),
                    ));
                }
            }
            UpdateState::Staged(update) => {
                parts.push(note(
                    "updates-state",
                    Role::Label,
                    i18n::fmt_in(
                        locale,
                        Key::UpdateStaged,
                        &[("release", &Release::from(&update.to).label_in(locale))],
                    ),
                ));
                let notes = self
                    .notices
                    .read(cx)
                    .downloaded
                    .as_ref()
                    .filter(|offer| offer.release == Release::from(&update.to))
                    .and_then(|offer| offer.localized_body(locale));
                parts.push(Self::release_notes(locale, notes));
                parts.push(Part::control(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(self.replacement_button(
                            true,
                            "updates-install",
                            self.installable_update(cx).is_none(),
                            self.install_wait_reason(cx),
                            cx,
                        ))
                        .child(
                            kit::wrapping_action(
                                Button::new("updates-discard"),
                                i18n::t_in(locale, Key::UpdateActionDiscard),
                                kit::CONTROL_MD,
                            )
                            .map(|button| {
                                crate::ui::kit::disable_with_reason(
                                    button,
                                    !idle,
                                    i18n::t(Key::UpdateWaitBusy, cx),
                                    cx,
                                )
                            })
                            .on_click(cx.listener(|this, _, _, cx| this.discard(cx))),
                        ),
                ));
                if snapshot.agent_running != Some(true) {
                    parts.push(note(
                        "updates-agent-needed",
                        Role::Status,
                        i18n::t_in(locale, Key::UpdateAgentNeeded).into(),
                    ));
                }
            }
            UpdateState::AwaitingConfirmation(_) | UpdateState::Interrupted { .. } => {}
        }
        if let Some(hold) = self.visible_hold(cx) {
            parts.push(Part::control(self.hold_banner(hold, "updates-hold", cx)));
        }
        parts
    }
}

impl Render for UpdateView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut parts = self.parts(cx).into_iter();
        let title = parts.next().map(|part| match part {
            Part::Node(title) => super::search::landing_heading("updates-title", title, cx),
            Part::Control(control) => control,
        });
        let parts = parts.map(|part| match part {
            Part::Node(node) => node.into_any_element(),
            Part::Control(control) => control,
        });
        let page = crate::state::SettingsPage::Updates;
        let intro = super::muted(
            "settings-page-description",
            super::render::pane_intro_in(crate::i18n::locale(cx), page),
            cx,
        )
        .text_role(TextRole::Body);
        div()
            .id("updates")
            .min_w_0()
            .role(Role::Group)
            .aria_label(i18n::t(Key::UpdateSettings, cx))
            .flex()
            .flex_col()
            .gap(crate::ui::kit::SPACE_6)
            .child(
                crate::ui::kit::stack()
                    .items_stretch()
                    .gap(crate::ui::kit::SPACE_1)
                    .children(title)
                    .child(intro),
            )
            .child(super::render::settings_group(cx).children(parts))
    }
}

/// What the main window draws, so unrelated changes do not repaint the shell.
#[derive(Default, PartialEq, Eq)]
pub(crate) struct UpdateBannerState {
    available: Option<Release>,
    details: Option<String>,
    staged: Option<Release>,
    downloading: Option<(u64, u64)>,
    restart: Option<Restart>,
    skip_failed: bool,
    skipping: bool,
    highlights: Vec<String>,
    hold: Option<UpdateHold>,
    enabled: bool,
    pending: Option<Key>,
    message: Option<(bool, String)>,
    /// The kept confirmation is all that is left: the person may close it.
    dismissible: bool,
}

impl UpdateBannerState {
    pub(crate) fn has_controls(&self) -> bool {
        self.available.is_some()
            || self.staged.is_some()
            || self.downloading.is_some()
            || self.restart.is_some()
            || matches!(self.hold, Some(UpdateHold::Waiting(_)))
            || (self.enabled
                && matches!(
                    self.hold,
                    Some(UpdateHold::Interrupted(_) | UpdateHold::Held { handed_off: false })
                ))
            || (self.message.is_some() && self.dismissible)
    }
}

impl UpdateView {
    pub(crate) fn postponed_version(&self, cx: &App) -> Option<String> {
        if self.restart.is_some() || self.recording(cx) || self.notices.read(cx).holding() {
            return None;
        }
        if let Some(release) = self.staged_release()
            && self.deferred_install.as_ref() == Some(&release)
        {
            return Some(release.version);
        }
        self.notices.read(cx).postponed_version(false, cx)
    }

    fn staged_release(&self) -> Option<Release> {
        match &self.snapshot.as_ref()?.state {
            UpdateState::Staged(update) => Some(Release::from(&update.to)),
            _ => None,
        }
    }

    pub(crate) fn main_card(updates: &Entity<Self>, cx: &App) -> Option<gpui::AnyElement> {
        let state = updates.read(cx).card_state(cx)?;
        let theme = cx.theme();
        Some(
            kit::scroll_y("main-update-card")
                .tab_index(2)
                .tab_stop(false)
                .tab_group()
                .debug_selector(|| "main-update-card".into())
                // Reserve its own row so controls at the foot of the page
                // remain reachable during downloads and recovery.
                .flex_none()
                .ml(kit::SPACE_3)
                .mb(kit::SPACE_3)
                .w(gpui::rems(24.))
                .max_w(gpui::relative(0.9))
                .max_h(gpui::relative(0.35))
                .when(!state.has_controls(), |el| {
                    el.text_region(i18n::t(Key::SettingsPageUpdatesTitle, cx))
                })
                .occlude()
                .bg(theme.popover)
                .rounded(kit::RADIUS_INSET)
                .border_1()
                .border_color(theme.border)
                .shadow_lg()
                .p(kit::SPACE_3)
                .child(UpdateBanner(updates.clone()))
                .into_any_element(),
        )
    }

    pub(crate) fn card_state(&self, cx: &App) -> Option<UpdateBannerState> {
        if self.recording(cx) {
            return None;
        }
        let message = self.message_in(i18n::locale(cx));
        let notices = self.notices.read(cx);
        if self.restart.is_some() || notices.holding() || self.kept {
            let mut state = self.banner_state(cx).unwrap_or_default();
            state.restart = self.restart;
            state.message = message;
            return Some(state);
        }
        let mut state = UpdateBannerState::default();
        match self.phase {
            Phase::Running(Step::Download) => state.downloading = Some((0, 0)),
            Phase::Downloading { bytes, total } => state.downloading = Some((bytes, total)),
            Phase::Running(step @ (Step::Install | Step::Rollback | Step::Recover)) => {
                state.pending = Some(step.running_key());
            }
            _ => {
                if let Some(release) = self.staged_release() {
                    if self.deferred_install.as_ref() == Some(&release) {
                        return None;
                    }
                    state.staged = Some(release);
                    state.enabled = self.installable_update(cx).is_some();
                } else {
                    state = self.banner_state(cx)?;
                    state.enabled = self.phase == Phase::Ready && !state.skipping;
                    if let Some(offer) = notices.visible_offer(false)
                        && state.available.as_ref() == Some(&offer.release)
                    {
                        state.details = Some(i18n::fmt(
                            Key::UpdateOffer,
                            &[
                                ("version", &offer.release.version),
                                ("installed", &offer.installed.version),
                                (
                                    "size",
                                    &crate::ui::format::bytes_in(i18n::locale(cx), offer.size),
                                ),
                            ],
                            cx,
                        ));
                    }
                }
                state.message = message.filter(|(failed, _)| *failed);
            }
        }
        Some(state)
    }

    pub(crate) fn banner_state(&self, cx: &App) -> Option<UpdateBannerState> {
        let notices = self.notices.read(cx);
        let recording = self.recording(cx);
        let available = notices
            .verified_notice(cx)
            .filter(|_| self.restart.is_none() && !notices.notice_deferred(recording))
            .map(|(_, release)| release.clone());
        let hold = self.visible_hold(cx).cloned();
        if hold.is_none() && !self.kept {
            return available.map(|release| UpdateBannerState {
                skip_failed: self.skip_failure.as_ref().is_some_and(|(scope, build)| {
                    notices.feed_scope.as_ref() == Some(scope) && *build == release.build
                }),
                skipping: self.skipping,
                highlights: notices
                    .offer()
                    .filter(|offer| offer.release == release)
                    .map(|offer| {
                        offer
                            .localized_highlights(i18n::locale(cx))
                            .iter()
                            .take(3)
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default(),
                available: Some(release),
                ..Default::default()
            });
        }
        let pending = match self.phase {
            Phase::Running(step) => Some(step.running_key()),
            Phase::Loading => Some(Step::Status.running_key()),
            _ => None,
        };
        let dismissible = hold.is_none() && self.kept && self.status_message.is_none();
        Some(UpdateBannerState {
            available,
            hold,
            enabled: self.phase == Phase::Ready && !recording,
            pending,
            message: self.message_in(i18n::locale(cx)),
            dismissible,
            ..Default::default()
        })
    }

    /// Closes the kept confirmation; nothing is left to act on.
    fn dismiss_kept(&mut self, cx: &mut Context<Self>) {
        if self.kept {
            self.kept = false;
            self.message = None;
            cx.notify();
        }
    }

    fn skip_offer(&mut self, scope: String, build: u64, cx: &mut Context<Self>) {
        let Some(state) = self.state.as_ref().and_then(WeakEntity::upgrade) else {
            return;
        };
        let notices = self.notices.read(cx);
        if self.skipping
            || notices.notice_deferred(self.recording(cx))
            || !notices
                .verified_notice(cx)
                .is_some_and(|(current, release)| current == scope && release.build == build)
        {
            return;
        }
        let expected = scope.clone();
        let save = super::try_update_config_result(
            &state,
            move |config| {
                if feed_scope(&config.updates).as_deref() != Some(expected.as_str())
                    || !checks_allowed(&config.updates)
                {
                    return Err(broscribe_core::Error::InvalidInput(CONFIG_STALE.into()));
                }
                let skipped = config.update_skips.entry(expected).or_default();
                *skipped = (*skipped).max(build);
                Ok(())
            },
            cx,
        );
        self.skipping = true;
        self.skip_failure = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let failed = save.await.is_err();
            let _ = this.update(cx, |this, cx| {
                this.skipping = false;
                this.skip_failure = failed.then_some((scope, build));
                cx.notify();
            });
        })
        .detach();
    }

    fn available_banner(
        &self,
        release: Release,
        highlights: Vec<String>,
        details: Option<String>,
        skip_failed: bool,
        retry: bool,
        cx: &Context<Self>,
    ) -> Div {
        let scope = self.notices.read(cx).feed_scope.clone();
        let skip_scope = scope.clone();
        let download_scope = scope.clone();
        let offered = release.clone();
        let direct = details.is_some();
        kit::banner(
            "main-update-available",
            StatusKind::Info,
            Role::Note,
            i18n::fmt(
                Key::UpdateBannerAvailable,
                &[("version", &release.version)],
                cx,
            ),
            cx,
        )
        .when_some(details, |el, details| {
            el.child(
                text_line("main-update-details", Role::Label, details).text_role(TextRole::Caption),
            )
        })
        .when(!highlights.is_empty(), |banner| {
            banner.child(div().flex().flex_col().min_w_0().children(
                highlights.into_iter().enumerate().map(|(index, text)| {
                    text_line(("main-update-highlight", index), Role::Note, text)
                        .text_role(TextRole::Caption)
                }),
            ))
        })
        .when(skip_failed, |banner| {
            banner.child(kit::status_line(
                "main-update-skip-error",
                StatusKind::Failed,
                i18n::t(Key::SettingsSaveFailed, cx),
                cx,
            ))
        })
        .child(
            div()
                .flex()
                .flex_wrap()
                .min_w_0()
                .max_w_full()
                .items_center()
                .gap_2()
                .when(direct, |row| {
                    row.child(
                        Button::new("main-update-download")
                            .debug_selector(|| "main-update-download".into())
                            .label(i18n::t(
                                if retry {
                                    Key::CommonTryAgain
                                } else {
                                    Key::CommonDownload
                                },
                                cx,
                            ))
                            .tab_stop(true)
                            .disabled(self.phase != Phase::Ready || self.skipping)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let n = this.notices.read(cx);
                                if !this.skipping
                                    && n.feed_scope == download_scope
                                    && n.verified_notice(cx).is_some_and(|(_, r)| r == &offered)
                                    && n.visible_offer(this.recording(cx))
                                        .is_some_and(|o| o.release == offered)
                                {
                                    this.download(cx);
                                }
                            })),
                    )
                })
                .child(
                    Button::new("main-update-open")
                        .debug_selector(|| "main-update-open".into())
                        .label(i18n::t(
                            if direct && self.snapshot.is_some() {
                                Key::UpdateCardDetails
                            } else {
                                Key::UpdateBannerAction
                            },
                            cx,
                        ))
                        .tab_stop(true)
                        .outline()
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(crate::menu::CheckForUpdates), cx)
                        }),
                )
                .when_some(skip_scope, |row, skip_scope| {
                    row.child(
                        Button::new("main-update-skip")
                            .debug_selector(|| "main-update-skip".into())
                            .label(i18n::t(Key::UpdateBannerSkip, cx))
                            .tab_stop(true)
                            .ghost()
                            .disabled(self.skipping)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.skip_offer(skip_scope.clone(), release.build, cx);
                            })),
                    )
                })
                .child(
                    Button::new("main-update-later")
                        .debug_selector(|| "main-update-later".into())
                        .label(i18n::t(Key::UpdateBannerLater, cx))
                        .tab_stop(true)
                        .ghost()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let current = this.notices.read(cx).verified_notice(cx);
                            if current.is_some_and(|(current_scope, current)| {
                                Some(current_scope) == scope.as_deref()
                                    && current.build == release.build
                            }) {
                                this.notices.update(cx, |notices, cx| {
                                    if let Some(scope) = &notices.feed_scope {
                                        notices.later.insert(scope.clone(), release.build);
                                        cx.notify();
                                    }
                                });
                            }
                        })),
                ),
        )
    }
}

/// The main window's controls use the same entity and admission workflow as Settings.
#[derive(gpui::IntoElement)]
pub(crate) struct UpdateBanner(pub Entity<UpdateView>);

impl gpui::RenderOnce for UpdateBanner {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        self.0.update(cx, |this, cx| {
            div().when_some(this.card_state(cx), |el, state| {
                let retry = state.message.as_ref().is_some_and(|(failed, _)| *failed);
                let el = el
                    .when_some(state.downloading, |el, (bytes, total)| {
                        let (fraction, label) =
                            download_progress_in(i18n::locale(cx), bytes, total);
                        el.child(kit::status_line(
                            "main-update-download-status",
                            StatusKind::Pending,
                            label.clone(),
                            cx,
                        ))
                        .when(total > 0, |el| {
                            el.child(kit::progress("main-update-progress", label, fraction))
                        })
                        .child(kit::button(
                            "main-update-cancel",
                            i18n::t(Key::CommonCancel, cx),
                            true,
                            cx,
                            |view, _, cx| view.cancel(cx),
                        ))
                    })
                    .when_some(state.staged, |el, release| {
                        let warning = i18n::t(Key::UpdateConfirmInstallWarning, cx);
                        el.child(text_line(
                            "main-update-ready",
                            Role::Status,
                            i18n::fmt(
                                Key::UpdateStaged,
                                &[("release", &release.label_in(i18n::locale(cx)))],
                                cx,
                            ),
                        ))
                        .child(
                            text_line("main-update-warning", Role::Note, warning)
                                .text_role(TextRole::Caption),
                        )
                        .child(
                            super::row()
                                .child(this.replacement_button(
                                    true,
                                    "main-update-install",
                                    !state.enabled,
                                    this.install_wait_reason(cx),
                                    cx,
                                ))
                                .child(
                                    Button::new("main-update-next")
                                        .label(i18n::t(Key::UpdateCardNextLaunch, cx))
                                        .tab_stop(true)
                                        .ghost()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            if this.staged_release().as_ref() == Some(&release)
                                                && this.phase == Phase::Ready
                                            {
                                                this.deferred_install = Some(release.clone());
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                    })
                    .when_some(state.restart, |el, restart| {
                        el.child(kit::button(
                            "main-update-restart",
                            i18n::t(
                                match restart {
                                    Restart::Relaunch => Key::UpdateActionRestart,
                                    Restart::QuitForRunner => Key::CommonQuitBroscribe,
                                },
                                cx,
                            ),
                            !this.busy() && !this.recording(cx),
                            cx,
                            move |view, _, cx| view.trigger_restart(restart, cx),
                        ))
                    });
                el.when_some(state.available, |el, release| {
                    el.child(this.available_banner(
                        release,
                        state.highlights,
                        state.details,
                        state.skip_failed,
                        retry,
                        cx,
                    ))
                })
                .when_some(state.hold, |el, hold| {
                    el.child(this.hold_banner(&hold, "main-update-hold", cx))
                })
                .when_some(state.message, |el, (error, text)| {
                    let line = kit::status_line(
                        "main-update-message",
                        if error {
                            StatusKind::Failed
                        } else {
                            StatusKind::Done
                        },
                        text,
                        cx,
                    );
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .min_w_0()
                            .items_center()
                            .gap_2()
                            .child(line)
                            .when(state.dismissible, |el| {
                                el.child(
                                    Button::new("main-update-dismiss")
                                        .debug_selector(|| "main-update-dismiss".into())
                                        .label(i18n::t(Key::CommonDismiss, cx))
                                        .tab_stop(true)
                                        .ghost()
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.dismiss_kept(cx)),
                                        ),
                                )
                            }),
                    )
                })
                .when_some(state.pending, |el, key| {
                    el.child(kit::status_line(
                        "main-update-pending",
                        StatusKind::Pending,
                        i18n::t(key, cx),
                        cx,
                    ))
                })
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::daemon::DaemonClient;
    use crate::notify::{NotificationEvent, NotificationHost};
    use crate::views::person_picker::fixtures;
    use broscribe_ipc::{Call, RecordingState};
    use broscribe_platform::fakes::FakeNotifier;
    use broscribe_platform::system::NotificationDelivery;

    fn notice_test_agent() -> Arc<crate::test_support::FakeTransport> {
        crate::test_support::FakeTransport::with_handler(|call| {
            assert!(matches!(call, Call::RecordStart(_)));
            Ok(Value::Null)
        })
    }

    fn synthetic_recording() -> RecordingState {
        serde_json::from_value(json!({
            "session_id": "synthetic",
            "status": "recording",
            "started_at": "2026-11-14T10:00:00Z",
            "elapsed_s": 1.0,
            "health": broscribe_ipc::capture::CaptureHealth::starting(),
        }))
        .unwrap()
    }

    fn set_recording(
        daemon: &Entity<DaemonClient>,
        recording: bool,
        cx: &mut gpui::TestAppContext,
    ) {
        daemon.update(cx, |daemon, cx| {
            daemon.panel.recording = recording.then(synthetic_recording);
            cx.notify();
        });
    }

    fn attach_notifications(
        state: &Entity<AppState>,
        daemon: &Entity<DaemonClient>,
        notifier: &FakeNotifier,
        data: &std::path::Path,
        cx: &mut App,
    ) -> Entity<NotificationHost> {
        let host =
            NotificationHost::attach(daemon.clone(), Box::new(notifier.clone()), data.into(), cx);
        host.update(cx, |host, cx| host.follow_update_offers(state, cx));
        host
    }

    fn test_notice_state(
        state: &Entity<AppState>,
        cx: &mut App,
    ) -> (
        Entity<DaemonClient>,
        Entity<UpdateView>,
        Entity<UpdateNotices>,
    ) {
        let daemon = DaemonClient::detached(notice_test_agent(), cx);
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        (
            daemon,
            UpdateView::shared(state, cx),
            UpdateNotices::global(cx),
        )
    }

    #[test]
    fn checks_are_due_on_first_launch_after_six_hours_or_when_the_clock_moves_back() {
        let at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let last = Some(UpdateCheckAttempt { at, failed: false });
        assert!(check_due(at, None));
        assert!(!check_due(at, last));
        assert!(!check_due(at + TimeDelta::minutes(359), last));
        assert!(check_due(at + TimeDelta::hours(6), last));
        assert!(check_due(at - TimeDelta::seconds(1), last));
    }

    #[test]
    fn failed_checks_are_due_after_one_hour() {
        let at = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let last = Some(UpdateCheckAttempt { at, failed: true });
        assert!(!check_due(at + TimeDelta::minutes(59), last));
        assert!(check_due(at + TimeDelta::hours(1), last));
    }

    fn publish_offer(notices: &Entity<UpdateNotices>, build: u64, cx: &mut gpui::TestAppContext) {
        notices.update(cx, |notices, cx| {
            notices.notice_ready = true;
            notices.set(Some(available_outcome(build)), cx);
        });
    }

    #[gpui::test]
    fn notifications_wait_for_recording_and_holds_then_persist_by_build(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::{cell::Cell, rc::Rc};

        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (daemon, _, notices) = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            test_notice_state(&state, cx)
        });
        let attach = |notifier: &FakeNotifier, cx: &mut App| {
            attach_notifications(&state, &daemon, notifier, dir.path(), cx)
        };
        let host = cx.update(|cx| attach(&notifier, cx));
        let opened = Rc::new(Cell::new(false));
        let subscription = cx.update(|cx| {
            let opened = opened.clone();
            cx.subscribe(&host, move |_, event, _| {
                if matches!(event, NotificationEvent::OpenUpdates) {
                    opened.set(true);
                }
            })
        });
        set_recording(&daemon, true, cx);
        publish_offer(&notices, 11, cx);
        assert!(notifier.actions.lock().unwrap().is_empty());
        notices.update(cx, |notices, cx| {
            notices.set(
                Some(AutoCheck::Failed(CliError::new(
                    "network",
                    "synthetic outage",
                ))),
                cx,
            );
        });
        set_recording(&daemon, false, cx);
        cx.run_until_parked();
        let notice = notifier.actions.lock().unwrap()[0].clone();
        assert_eq!(
            notice.title,
            broscribe_platform_native::NativePlatform::notification_title(
                "BroScribe 1.2.0 Is Available",
                "BroScribe 1.2.0 is available"
            )
        );
        assert_eq!(
            notice.body,
            "Open Settings to download it. Installation needs your confirmation."
        );
        assert!(notice.opens_on_click);
        assert!(notifier.act(&notice.id, "open"));
        cx.run_until_parked();
        assert!(opened.get());

        let saved = || ui_state::UiState::load(&dir.path().join("ui-state.json")).update_notices;
        assert_eq!(saved().notified_build, Some(11));
        drop(subscription);
        drop(host);
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let _host = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            attach(&notifier, cx)
        });
        publish_offer(&notices, 11, cx);
        assert!(notifier.actions.lock().unwrap().is_empty());
        publish_offer(&notices, 12, cx);
        cx.run_until_parked();
        publish_offer(&notices, 11, cx);
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);

        notices.update(cx, |notices, cx| {
            notices.hold = Some(UpdateHold::Held { handed_off: true });
            cx.notify();
        });
        publish_offer(&notices, 13, cx);
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);
        notices.update(cx, |notices, cx| {
            notices.hold = None;
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 2);
        assert_eq!(saved().notified_build, Some(13));
    }

    #[gpui::test]
    fn update_delivery_waits_for_a_durable_claim_and_retries_after_withdrawal(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Pending);
        let (daemon, _, notices, _host) = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, dir.path(), cx);
            (daemon, view, notices, host)
        });
        let path = dir.path().join("ui-state.json");
        publish_offer(&notices, 11, cx);
        assert!(notifier.actions.lock().unwrap().is_empty());
        // Recording starts before the application resumes from the claim write.
        set_recording(&daemon, true, cx);
        cx.run_until_parked();
        let saved = ui_state::UiState::load(&path).update_notices;
        assert_eq!(saved.notified_build, None);
        assert_eq!(saved.claimed_build, Some(11));
        assert!(notifier.actions.lock().unwrap().is_empty());

        set_recording(&daemon, false, cx);
        cx.run_until_parked();
        let id = notifier.actions.lock().unwrap()[0].id.clone();
        set_recording(&daemon, true, cx);
        assert!(
            !notifier.act(&id, "__delivered"),
            "withdraw cancelled its callback"
        );
        set_recording(&daemon, false, cx);
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 2);
        assert!(notifier.act(&id, "__delivered"));
        cx.run_until_parked();

        publish_offer(&notices, 12, cx);
        cx.run_until_parked();
        let pending = notifier.actions.lock().unwrap()[2].id.clone();
        notices.update(cx, |notices, cx| {
            notices.set_preferences(
                &UpdateSettings {
                    enabled: false,
                    ..Default::default()
                },
                cx,
            );
        });
        assert!(
            !notifier.act(&pending, "__delivered"),
            "Off withdrew the pending notice"
        );
        set_recording(&daemon, false, cx);
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 3);
        notices.update(cx, |notices, cx| {
            notices.set_preferences(&UpdateSettings::default(), cx)
        });
        assert_eq!(
            notifier.actions.lock().unwrap().len(),
            3,
            "Off cleared the verified offer"
        );
        publish_offer(&notices, 12, cx);
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 4);
    }

    #[gpui::test]
    fn fresh_hosts_retry_the_same_unsubmitted_or_withdrawn_build(cx: &mut gpui::TestAppContext) {
        for case in ["before-submission", "after-withdrawal"] {
            let dir = tempfile::tempdir().unwrap();
            let mut original = cx.new_app();
            let (state, _, _) = fixtures::state(&mut original, dir.path());
            let notifier = FakeNotifier::default();
            *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Pending);
            let (daemon, notices, _host) = original.update(|cx| {
                ui_state::install(dir.path(), cx);
                let (daemon, _, notices) = test_notice_state(&state, cx);
                let host = attach_notifications(&state, &daemon, &notifier, dir.path(), cx);
                (daemon, notices, host)
            });
            original.run_until_parked();
            publish_offer(&notices, 11, &mut original);
            if case == "after-withdrawal" {
                original.run_until_parked();
                assert_eq!(notifier.actions.lock().unwrap().len(), 1);
            }
            set_recording(&daemon, true, &mut original);
            original.run_until_parked();
            if case == "after-withdrawal" {
                let id = notifier.actions.lock().unwrap()[0].id.clone();
                assert!(!notifier.act(&id, "__delivered"));
            } else {
                assert!(notifier.actions.lock().unwrap().is_empty());
            }
            let path = dir.path().join("ui-state.json");
            let saved = ui_state::UiState::load(&path).update_notices;
            assert_eq!(saved.claimed_build, Some(11), "{case}");
            assert_eq!(saved.notified_build, None, "{case}");
            original.quit();

            let mut fresh = cx.new_app();
            let (state, _, _) = fixtures::state(&mut fresh, dir.path());
            let notifier = FakeNotifier::default();
            *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
            let (notices, _host) = fresh.update(|cx| {
                ui_state::install(dir.path(), cx);
                let (daemon, _, notices) = test_notice_state(&state, cx);
                let host = attach_notifications(&state, &daemon, &notifier, dir.path(), cx);
                (notices, host)
            });
            fresh.run_until_parked();
            publish_offer(&notices, 11, &mut fresh);
            fresh.run_until_parked();
            publish_offer(&notices, 11, &mut fresh);
            fresh.run_until_parked();
            assert_eq!(notifier.actions.lock().unwrap().len(), 1, "{case}");
            let saved = ui_state::UiState::load(&path).update_notices;
            assert_eq!(saved.claimed_build, None, "{case}");
            assert_eq!(saved.notified_build, Some(11), "{case}");
            fresh.quit();
        }
    }

    #[gpui::test]
    fn failed_claim_retries_only_on_the_next_verified_check(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(data.join("ui-state.json")).unwrap();
        write_check_offer(dir.path(), 11);
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (view, notices, _host) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (view, notices, host)
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        assert!(notifier.actions.lock().unwrap().is_empty());
        notices.read_with(cx, |notices, cx| {
            let saved = notices.saved_notice(cx).unwrap();
            assert_eq!(saved.claimed_build, None);
            assert_eq!(saved.notified_build, None);
        });
        assert!(view.read_with(cx, |view, cx| {
            view.banner_state(cx).unwrap().available.is_some()
        }));

        std::fs::remove_dir(data.join("ui-state.json")).unwrap();
        notices.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert!(notifier.actions.lock().unwrap().is_empty());

        set_step_error(dir.path(), "check", "cancelled", "synthetic cancellation");
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        assert!(notifier.actions.lock().unwrap().is_empty());

        write_check_offer(dir.path(), 11);
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 3);
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);
        assert_eq!(
            ui_state::UiState::load(&data.join("ui-state.json"))
                .update_notices
                .notified_build,
            Some(11),
        );
    }

    #[gpui::test]
    fn update_notifications_respect_update_skips_and_gate_on_main_window_closed(
        cx: &mut gpui::TestAppContext,
    ) {
        use broscribe_platform::fakes::{FakeMicCapture, FakeSystemInfo};

        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let scope = UpdateConfig::from_settings(&UpdateSettings::default())
            .unwrap()
            .feed_scope();

        // 1. Skip build 11 on disk via Config::update before publishing build 11:
        //    native OS update notification MUST be suppressed.
        Config::update(&data, |cfg| {
            cfg.update_skips.insert(scope.clone(), 11);
            Ok(())
        })
        .unwrap();

        let (daemon, _, notices) = cx.update(|cx| {
            crate::ui::theme::init(cx);
            ui_state::install(&data, cx);
            test_notice_state(&state, cx)
        });
        let _host = cx.update(|cx| attach_notifications(&state, &daemon, &notifier, &data, cx));
        cx.run_until_parked();

        publish_offer(&notices, 11, cx);
        cx.run_until_parked();
        assert!(
            notifier.actions.lock().unwrap().is_empty(),
            "build <= skipped_build must not fire OS update notification"
        );
        assert_eq!(
            ui_state::UiState::load(&data.join("ui-state.json"))
                .update_notices
                .notified_build,
            None
        );

        // 2. Open the main window and publish a newer build 12 (> skipped 11):
        //    OS update notification MUST stay suppressed while the main window is open.
        let deps = crate::views::setup::SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let window = cx
            .update(|cx| crate::ui::open_main_window(&state, &deps, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(cx.update(|cx| crate::ui::main_window_is_open(cx)));

        publish_offer(&notices, 12, cx);
        cx.run_until_parked();
        assert!(
            notifier.actions.lock().unwrap().is_empty(),
            "OS update notification must not fire while the main window is open"
        );

        // 3. Close the main window: build 12 (> skipped 11) now fires its OS notification.
        //    Another writer first saves a newer revision that keeps a retired speaker
        //    model; the notice's disk read must apply it migrated, not raw.
        Config::update(&data, |cfg| {
            cfg.profile.speaker_embedding = "nemo-titanet-small".into();
            Ok(())
        })
        .unwrap();
        cx.update(|cx| {
            let _ = window.update(cx, |_, window, _| window.remove_window());
        });
        cx.run_until_parked();
        let disk_revision = Config::load(&data).unwrap().revision();
        state.read_with(cx, |state, _| {
            assert_eq!(state.config().revision(), disk_revision);
            assert_eq!(
                state.config().profile.speaker_embedding,
                "nemo-titanet-large"
            );
        });
        assert_eq!(
            Config::load(&data).unwrap().profile.speaker_embedding,
            "nemo-titanet-small"
        );
        assert!(!cx.update(|cx| crate::ui::main_window_is_open(cx)));
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);
        let posted_id = notifier.actions.lock().unwrap()[0].id.clone();
        assert_eq!(
            ui_state::UiState::load(&data.join("ui-state.json"))
                .update_notices
                .notified_build,
            Some(12)
        );

        // 4. Re-opening the main window withdraws the already-posted OS update
        //    notification so it does not linger beside the in-window offer;
        //    closing the window again does not re-post build 12.
        let reopened = cx
            .update(|cx| crate::ui::open_main_window(&state, &deps, cx))
            .unwrap();
        cx.run_until_parked();
        assert!(
            !notifier.act(&posted_id, "open"),
            "opening the main window must withdraw an already-posted OS update notification"
        );
        cx.update(|cx| {
            let _ = reopened.update(cx, |_, window, _| window.remove_window());
        });
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);
    }

    #[gpui::test]
    fn a_pending_post_error_retries_the_same_build_on_the_next_verified_check(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Pending);
        let (view, notices, _host) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (view, notices, host)
        });
        cx.run_until_parked();

        let check = |cx: &mut gpui::TestAppContext| {
            view.update(cx, |view, cx| view.check_for_updates(cx));
            cx.run_until_parked();
        };
        let saved = || ui_state::UiState::load(&data.join("ui-state.json")).update_notices;
        write_check_offer(dir.path(), 11);
        check(cx);
        let id = notifier.actions.lock().unwrap()[0].id.clone();
        assert_eq!(saved().claimed_build, Some(11));
        cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
        {
            let posts = notifier.actions.lock().unwrap();
            assert_eq!(posts.len(), 1);
            assert_eq!(posts[0].id, id);
            assert_eq!(posts[0].title, "BroScribe 1.2.0 est disponible");
            assert_eq!(
                posts[0].body,
                i18n::t_in(Locale::FrFr, Key::NotifyUpdateAvailableBody)
            );
        }
        assert_eq!(saved().claimed_build, Some(11));
        assert!(notifier.act(&id, "__post_failed"));
        cx.run_until_parked();
        assert_eq!(saved().claimed_build, None);
        assert_eq!(saved().notified_build, None);
        notices.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);

        check(cx);
        let actions = notifier.actions.lock().unwrap().clone();
        assert_eq!(actions.len(), 2);
        assert_eq!(actions[1].id, id);
        assert!(notifier.act(&id, "__delivered"));
        cx.run_until_parked();
        assert_eq!(saved().notified_build, Some(11));
        cx.update(|cx| i18n::apply_locale(Locale::PtBr, cx));
        assert_eq!(*notifier.actions.lock().unwrap(), actions);
    }

    #[gpui::test]
    fn visible_delivery_without_open_deduplicates_after_relaunch(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Pending);
        let (notices, host) = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            let (daemon, _, notices) = test_notice_state(&state, cx);
            (
                notices,
                attach_notifications(&state, &daemon, &notifier, dir.path(), cx),
            )
        });
        cx.run_until_parked();
        publish_offer(&notices, 11, cx);
        cx.run_until_parked();
        let id = notifier.actions.lock().unwrap()[0].id.clone();
        assert!(notifier.act(&id, "__delivered_without_open"));
        cx.run_until_parked();
        assert_eq!(
            ui_state::UiState::load(&dir.path().join("ui-state.json"))
                .update_notices
                .notified_build,
            Some(11)
        );

        drop(host);
        let mut reopened = cx.new_app();
        let (state, _, _) = state_with_synthetic_cli(&mut reopened, dir.path());
        let (notices, _host) = reopened.update(|cx| {
            ui_state::install(dir.path(), cx);
            let (daemon, _, notices) = test_notice_state(&state, cx);
            (
                notices,
                attach_notifications(&state, &daemon, &notifier, dir.path(), cx),
            )
        });
        reopened.run_until_parked();
        publish_offer(&notices, 11, &mut reopened);
        reopened.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);
    }

    #[gpui::test]
    fn late_failures_restore_the_surviving_notification_and_allow_a_recheck(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (notices, _host) = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            let (daemon, _, notices) = test_notice_state(&state, cx);
            (
                notices,
                attach_notifications(&state, &daemon, &notifier, dir.path(), cx),
            )
        });
        cx.run_until_parked();
        let at = Utc::now();
        let check = |build, seconds, cx: &mut gpui::TestAppContext| {
            notices.update(cx, |notices, cx| {
                let at = at + TimeDelta::seconds(seconds);
                let sequence = notices.begin_check(at, cx);
                notices.finish_check(sequence, at, Some(available_outcome(build)), false, cx);
            });
            cx.run_until_parked();
        };
        let saved = || ui_state::UiState::load(&dir.path().join("ui-state.json")).update_notices;
        check(11, 0, cx);
        check(12, 1, cx);
        check(13, 2, cx);
        let actions = notifier.actions.lock().unwrap().clone();
        assert_eq!(actions.len(), 3);
        assert_eq!(saved().notified_build, Some(13));
        assert!(notifier.act(&actions[1].id, "__denied"));
        cx.run_until_parked();
        assert_eq!(saved().notified_build, Some(13));
        assert!(notifier.act(&actions[2].id, "__denied"));
        cx.run_until_parked();
        assert_eq!(saved().notified_build, Some(11));
        notices.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 3);
        check(13, 3, cx);
        assert_eq!(notifier.actions.lock().unwrap().len(), 4);
        assert_eq!(saved().notified_build, Some(13));
    }

    #[gpui::test]
    fn a_retained_update_notice_opens_settings_in_a_fresh_host(cx: &mut gpui::TestAppContext) {
        use std::{cell::Cell, rc::Rc};
        let dir = tempfile::tempdir().unwrap();
        let notifier = FakeNotifier::default();
        let opened = Rc::new(Cell::new(0));
        let (_host, _events) = cx.update(|cx| {
            let daemon = DaemonClient::detached(notice_test_agent(), cx);
            let host =
                NotificationHost::attach(daemon, Box::new(notifier.clone()), dir.path().into(), cx);
            let opened = opened.clone();
            let events = cx.subscribe(&host, move |_, event, _| {
                if matches!(event, NotificationEvent::OpenUpdates) {
                    opened.set(opened.get() + 1);
                }
            });
            (host, events)
        });
        let scope = feed_scope(&UpdateSettings::default()).unwrap();
        assert!(notifier.act_on_retained("update-available-11", "open"));
        assert!(notifier.act_on_retained(&format!("update-available-{scope}-11"), "open"));
        assert!(notifier.act_on_retained("update-available-bogus", "open"));
        assert!(notifier.act_on_retained("update-available-12", "dismiss"));
        cx.run_until_parked();
        assert_eq!(opened.get(), 2);
        assert!(notifier.actions.lock().unwrap().is_empty());
    }

    #[gpui::test]
    fn same_build_surfaces_once_per_feed_even_when_switching_back(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state(cx, dir.path());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (view, notices, _host) = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, dir.path(), cx);
            (view, notices, host)
        });
        cx.run_until_parked();
        publish_offer(&notices, 11, cx);
        cx.run_until_parked();
        let id = notifier.actions.lock().unwrap()[0].id.clone();
        notices.update(cx, |_, cx| {
            ui_state::remember_update_notice(cx, |saved| {
                saved.dismissed_build = Some(11);
                saved.outstanding_offer = None;
            });
        });
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));

        let settings = UpdateSettings {
            channel: "preview".into(),
            ..Default::default()
        };
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.updates = settings.clone();
            state.set_config(config, cx);
        });
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        publish_offer(&notices, 11, cx);
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, cx| {
            view.banner_state(cx).unwrap().available.is_some()
        }));
        let actions = notifier.actions.lock().unwrap();
        assert_eq!(actions.len(), 2);
        assert_ne!(actions[1].id, id);
        drop(actions);
        let saved = ui_state::UiState::load(&dir.path().join("ui-state.json")).update_notices;
        assert_eq!(saved.feed_scope, feed_scope(&settings));
        assert_eq!(saved.notified_build, Some(11));
        assert_eq!(saved.dismissed_build, None);
        assert_eq!(saved.outstanding_offer.unwrap().build, 11);

        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.updates = UpdateSettings::default();
            state.set_config(config, cx);
        });
        publish_offer(&notices, 11, cx);
        cx.run_until_parked();
        assert_eq!(notifier.actions.lock().unwrap().len(), 2);
    }

    #[gpui::test]
    fn main_card_keyboard_reaches_controls_and_installation_status(cx: &mut gpui::TestAppContext) {
        struct Host(Entity<UpdateView>);
        impl Render for Host {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .relative()
                    .size_full()
                    .children(UpdateView::main_card(&self.0, cx))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (_daemon, view, notices) = cx.update(|cx| {
            ui_state::install(&data, cx);
            test_notice_state(&state, cx)
        });
        cx.run_until_parked();
        publish_offer(&notices, 11, cx);
        let (host, visual) =
            kit::root_window(cx, 600., 480., |_, cx| cx.new(|_| Host(view.clone())));
        kit::assert_tab_region(
            visual,
            "Update offer",
            "main-update-card",
            &["Later", "Skip this version"],
        );
        view.update(visual, |view, _| view.phase = Phase::Running(Step::Install));
        host.update(visual, |_, cx| cx.notify());
        kit::assert_text_region(visual, "Installation", "main-update-card", "Updates");
    }

    #[gpui::test]
    fn card_tracks_download_and_defers_only_the_staged_release(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (_daemon, view, notices) = cx.update(|cx| {
            ui_state::install(&data, cx);
            test_notice_state(&state, cx)
        });
        cx.run_until_parked();
        publish_offer(&notices, 11, cx);
        view.update(cx, |view, cx| {
            assert!(view.card_state(cx).unwrap().details.is_some());
            view.phase = Phase::Downloading {
                bytes: 42,
                total: 100,
            };
            assert_eq!(view.card_state(cx).unwrap().downloading, Some((42, 100)));
            view.phase = Phase::Ready;
            view.snapshot = Some(parse_status(&json!({"update":staged(10,11)})));
            let card = view.card_state(cx).unwrap();
            assert!(!card.enabled, "an unknown agent cannot install");
            view.deferred_install = Some(card.staged.unwrap());
            assert!(view.card_state(cx).is_none());
            view.snapshot = Some(parse_status(&json!({"update":staged(10,12)})));
            assert!(view.card_state(cx).unwrap().staged.is_some());
        });
    }

    #[gpui::test]
    fn skipping_an_offer_is_persistent_scoped_and_leaves_manual_download_available(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (daemon, view, notices) = cx.update(|cx| {
            ui_state::install(&data, cx);
            test_notice_state(&state, cx)
        });
        cx.run_until_parked();
        let scope = notices.read_with(cx, |notices, _| notices.feed_scope.clone().unwrap());
        publish_offer(&notices, 11, cx);
        view.update(cx, |view, cx| view.skip_offer(scope.clone(), 10, cx));
        cx.run_until_parked();
        assert!(Config::load(&data).unwrap().update_skips.is_empty());
        view.update(cx, |view, cx| view.skip_offer(scope.clone(), 11, cx));
        cx.run_until_parked();
        assert_eq!(
            Config::load(&data).unwrap().update_skips.get(&scope),
            Some(&11)
        );
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        notices.read_with(cx, |notices, cx| {
            assert!(notices.verified_notice(cx).is_none());
            assert!(notices.postponed_version(false, cx).is_none());
            assert!(notices.visible_offer(false).is_some());
            assert!(matches!(
                notices.menu_state(false),
                crate::menu::UpdateMenu::Check
            ));
        });
        publish_offer(&notices, 12, cx);
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_some()));

        // A feed change on disk between display and click cannot skip a build on another feed.
        Config::update(&data, |config| {
            config.updates.channel = "nightly".into();
            Ok(())
        })
        .unwrap();
        view.update(cx, |view, cx| view.skip_offer(scope.clone(), 12, cx));
        cx.run_until_parked();
        let saved = Config::load(&data).unwrap();
        assert_eq!(saved.update_skips.len(), 1);
        assert_eq!(saved.update_skips.get(&scope), Some(&11));
        assert!(view.read_with(cx, |view, _| view.skip_failure.is_some()));
        drop(daemon);
    }

    #[gpui::test]
    fn banner_actions_are_named_and_later_dismisses_only_through_that_build(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::ui::a11y_tree::draw_and_read;
        use crate::views::person_picker::fixtures;
        use std::{cell::Cell, rc::Rc};

        struct BannerHost(Entity<UpdateView>);
        impl Render for BannerHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                UpdateBanner(self.0.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = fixtures::state(cx, dir.path());
        let opened = Rc::new(Cell::new(false));
        let (view, notices) = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            let opened = opened.clone();
            cx.on_action(move |_: &crate::menu::CheckForUpdates, _| opened.set(true));
            (UpdateView::shared(&state, cx), UpdateNotices::global(cx))
        });
        cx.run_until_parked();
        publish_offer(&notices, 11, cx);
        let (_, cx) = cx.add_window_view(move |_, cx| {
            cx.observe(&view, |_, _, cx| cx.notify()).detach();
            BannerHost(view)
        });
        let tree = cx.update(draw_and_read);
        for (id, role, words) in [
            (
                "main-update-available",
                "Note",
                "BroScribe 1.2.0 is available.",
            ),
            ("main-update-open", "Button", "Update"),
            ("main-update-later", "Button", "Later"),
            ("main-update-skip", "Button", "Skip this version"),
        ] {
            let node = &tree.nodes[tree.find(id)];
            assert_eq!(node.role, role);
            assert_eq!(node.name, words);
        }
        for id in ["main-update-open", "main-update-later"] {
            let button = cx.debug_bounds(id).unwrap();
            cx.simulate_click(button.center(), gpui::Modifiers::none());
        }
        assert!(opened.get());
        cx.run_until_parked();
        assert_eq!(
            ui_state::UiState::load(&dir.path().join("ui-state.json"))
                .update_notices
                .dismissed_build,
            None,
            "Later must not persist a skipped build"
        );
        cx.update(|_, cx| ui_state::install(dir.path(), cx));
        cx.update(draw_and_read);
        assert!(cx.debug_bounds("main-update-later").is_none());
        notices.update(cx, |notices, cx| {
            assert_eq!(
                notices.postponed_version(false, cx).as_deref(),
                Some("1.2.0")
            );
            assert!(notices.postponed_version(true, cx).is_none());
            notices.set(
                Some(AutoCheck::Checked(CheckResult::Available(Offer {
                    release: release(12),
                    installed: release(10),
                    size: 1024,
                    release_notes: None,
                    release_notes_i18n: None,
                    signer_pin: None,
                }))),
                cx,
            );
            assert!(notices.postponed_version(false, cx).is_none());
        });
        cx.update(draw_and_read);
        assert!(cx.debug_bounds("main-update-later").is_some());
    }

    #[test]
    fn main_menu_update_label_follows_offer_recording_and_confirmation() {
        let release = Release {
            version: "0.11.0".into(),
            build: 11,
            target: "synthetic-target".into(),
        };
        let installed = Release {
            version: "0.10.0".into(),
            build: 10,
            target: "synthetic-target".into(),
        };
        let mut notices = UpdateNotices {
            notice_ready: true,
            ..Default::default()
        };
        assert_eq!(
            notices.menu_state(false).label(false, false).as_deref(),
            Some("Check for updates")
        );
        notices.latest = Some(AutoCheck::Checked(CheckResult::Available(Offer {
            release,
            installed,
            size: 1024,
            release_notes: None,
            release_notes_i18n: None,
            signer_pin: None,
        })));
        assert_eq!(
            notices.menu_state(false).label(false, false).as_deref(),
            Some("Update available · 0.11.0")
        );
        assert_eq!(
            notices.menu_state(false).label(true, false).as_deref(),
            Some("Update Available")
        );
        assert_eq!(
            notices.menu_state(false).label(false, true).as_deref(),
            Some("Update available · 0.11.0")
        );
        assert_eq!(
            notices.menu_state(true).label(false, false).as_deref(),
            Some("Check for updates")
        );
        assert_eq!(notices.menu_state(true).label(false, true), None);
        let mut update = exact(10, 11);
        update.to.version = "0.11.0".into();
        notices.hold = Some(UpdateHold::Waiting(Release::from(&update.to)));
        assert_eq!(
            notices.menu_state(false).label(false, false).as_deref(),
            Some("Finish updating")
        );
        assert_eq!(
            notices.menu_state(true).label(false, true).as_deref(),
            Some("Keep BroScribe 0.11.0")
        );
    }

    use super::*;
    use serde_json::json;
    fn release(build: u64) -> Release {
        Release {
            version: "1.2.0".into(),
            build,
            target: "aarch64-apple-darwin".into(),
        }
    }

    fn identity(build: u64) -> Value {
        json!({ "product": "BroScribe", "app_id": "org.broscribe.BroScribe", "version": "1.2.0",
                "build": build, "target": "aarch64-apple-darwin" })
    }

    fn signer() -> Value {
        json!({ "facility": "simulated", "signer": "TEAMID1234", "requirement": null })
    }

    /// `from` → `to` as `update status` reports a pending update.
    fn exact(from: u64, to: u64) -> Expectation {
        serde_json::from_value(json!({ "from": identity(from), "to": identity(to),
                                       "signer": signer() }))
        .unwrap()
    }

    #[test]
    fn update_location_recovery_follows_the_host() {
        assert!(
            update_location_instructions_in(Locale::EnUs, HostPlatform::MacOs)
                .contains("Move it to Applications")
        );
        for host in [HostPlatform::Windows, HostPlatform::Linux] {
            assert_eq!(
                update_location_instructions_in(Locale::EnUs, host),
                "BroScribe can't update itself where it's installed. Reinstall it in a folder you can write to, then try again."
            );
        }
    }

    #[test]
    fn failed_runner_and_agent_restart_keep_raw_service_details_out_of_the_ui() {
        let runner = RunnerResult::parse(&json!({
            "outcome": { "state": "failed", "message": "/synthetic/private" },
            "agent_start_error": "service details"
        }));
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            let text = runner.text_in(locale);
            assert!(text.contains(i18n::t_in(locale, Key::FeedbackSettingsUpdateRestartFailed)));
            assert!(!text.contains("private") && !text.contains("service details"));
        }
    }

    #[test]
    fn status_reports_state_admission_and_runner_without_feed_or_keys() {
        let value = json!({
            "settings": { "enabled": true, "feed_configured": true, "channel": "stable",
                          "trusted_keys": 1, "signer": "TEAMID1234" },
            "update": { "state": "awaiting_confirmation", "from": identity(10), "to": identity(11),
                        "signer": signer() },
            "agent": { "running": true, "pid": 9, "version": "1.2.0",
                       "install": { "fence": 4, "durable": true } },
            "handed_off": null,
            "runner": { "schema": 1, "fence": 4, "finished_at": "2026-11-17T00:00:00Z",
                        "outcome": { "state": "installed", "from": identity(10), "to": identity(11) },
                        "agent_start_error": "service refused" },
        });
        let snapshot = parse_status(&value);
        assert_eq!(
            snapshot.state,
            UpdateState::AwaitingConfirmation(exact(10, 11))
        );
        assert!(snapshot.enabled && snapshot.configured && snapshot.admission_held);
        assert!(!snapshot.handed_off);
        assert_eq!(snapshot.signer_pin.as_deref(), Some("TEAMID1234"));
        let runner = snapshot.runner.unwrap().text_in(Locale::EnUs);
        assert!(runner.contains("1.2.0 (build 11) was installed"));
        assert!(runner.contains("BroScribe Agent didn't restart"));

        let off = parse_status(&json!({
            "settings": { "enabled": false, "feed_configured": false, "trusted_keys": 0 },
            "update": { "state": "off" }, "agent": { "running": false },
            "handed_off": { "kind": "recover" }, "runner": null,
        }));
        assert_eq!(off.state, UpdateState::Off);
        assert!(!off.configured && off.agent_running != Some(true) && off.handed_off);
        // A pending update without its exact identities or signer can never
        // be confirmed.
        for update in [
            json!({ "state": "staged" }),
            json!({ "state": "staged", "from": identity(10), "to": identity(11) }),
            json!({ "state": "awaiting_confirmation", "from": identity(10), "to": identity(11) }),
        ] {
            assert!(matches!(
                parse_status(&json!({ "update": update })).state,
                UpdateState::Unavailable { .. }
            ));
        }
    }

    #[test]
    fn checks_and_progress_lines_parse() {
        let available = json!({
            "state": "available", "version": "1.2.0", "build": 11,
            "target": "aarch64-apple-darwin", "size": 3_145_728, "installed": identity(10),
            "signer_pin": "TEAMID1234",
        });
        assert_eq!(
            parse_check(&available),
            Some(CheckResult::Available(Offer {
                release: release(11),
                size: 3_145_728,
                release_notes: None,
                release_notes_i18n: None,
                installed: release(10),
                signer_pin: Some("TEAMID1234".into()),
            }))
        );
        assert_eq!(
            parse_check(&json!({ "state": "up_to_date", "installed": identity(11) })),
            Some(CheckResult::UpToDate {
                installed: release(11)
            })
        );
        assert_eq!(
            parse_progress(r#"{"progress":{"step":"download","bytes":512,"total":1024}}"#),
            Some((512, 1024))
        );
        assert_eq!(parse_progress("downloading: 50%"), None);
        assert_eq!(
            parse_progress(r#"{"progress":{"step":"other","bytes":1,"total":2}}"#),
            None
        );
    }

    #[test]
    fn parse_check_preserves_localized_release_notes_and_falls_back_cleanly() {
        let available = json!({
            "state": "available",
            "version": "1.2.0",
            "build": 11,
            "target": "aarch64-apple-darwin",
            "size": 3_145_728,
            "release_notes": "- English flat fallback.",
            "release_notes_i18n": {
                "en": {
                    "highlights": ["Faster transcription"],
                    "body": "- Faster transcription\n\nEnglish details."
                },
                "pt-BR": {
                    "highlights": ["Transcrição mais rápida"],
                    "body": "- Transcrição mais rápida\n\nDetalhes em português."
                }
            },
            "installed": identity(10),
        });
        let Some(CheckResult::Available(offer)) = parse_check(&available) else {
            panic!("expected available offer");
        };
        assert_eq!(
            offer.localized_highlights(i18n::Locale::EnUs),
            &["Faster transcription".to_owned()]
        );
        assert_eq!(
            offer.localized_highlights(i18n::Locale::PtBr),
            &["Transcrição mais rápida".to_owned()]
        );
        // Missing French entry falls back to English.
        assert_eq!(
            offer.localized_highlights(i18n::Locale::FrFr),
            &["Faster transcription".to_owned()]
        );
        assert_eq!(
            offer.localized_body(i18n::Locale::PtBr),
            Some("- Transcrição mais rápida\n\nDetalhes em português.")
        );
        assert_eq!(
            offer.localized_body(i18n::Locale::FrFr),
            Some("- Faster transcription\n\nEnglish details.")
        );

        // When release_notes_i18n is absent (e.g. nightly), fall back to flat release_notes.
        let nightly = json!({
            "state": "available",
            "version": "1.2.0",
            "build": 12,
            "target": "aarch64-apple-darwin",
            "size": 3_145_728,
            "release_notes": "Nightly build 12.",
            "installed": identity(10),
        });
        let Some(CheckResult::Available(nightly_offer)) = parse_check(&nightly) else {
            panic!("expected nightly offer");
        };
        assert!(nightly_offer.release_notes_i18n.is_none());
        assert!(
            nightly_offer
                .localized_highlights(i18n::Locale::PtBr)
                .is_empty()
        );
        assert_eq!(
            nightly_offer.localized_body(i18n::Locale::PtBr),
            Some("Nightly build 12.")
        );
    }

    #[test]
    fn translated_replacements_keep_the_build_numbers_architectures_and_signer() {
        let mut update = exact(10000, 10001);
        update.to.target = "x86_64-apple-darwin".into();
        let install = Pending::Install(update.clone());
        let rollback = Pending::Rollback(update.clone());
        for (locale, title, source, destination) in [
            (
                Locale::PtBr,
                "Instalar o BroScribe 1.2.0 (compilação 10001) para Macs com processador Intel?",
                "Macs com chip da Apple",
                "Macs com processador Intel",
            ),
            (
                Locale::FrFr,
                "Installer BroScribe 1.2.0 (compilation 10001) pour Mac avec processeur Intel\u{00a0}?",
                "Mac avec puce Apple",
                "Mac avec processeur Intel",
            ),
        ] {
            let spec = replacement_spec_in(locale, &install);
            assert_eq!(spec.title.1.as_ref(), title);
            assert!(spec.changes[0].1.contains("10000"));
            assert!(spec.changes[0].1.contains(source));
            assert!(spec.changes[0].1.contains("TEAMID1234"));
            let spec = replacement_spec_in(locale, &rollback);
            assert!(spec.title.1.contains("10000"));
            assert!(spec.title.1.contains(source));
            assert!(spec.changes[0].1.contains("10001"));
            assert!(spec.changes[0].1.contains(destination));
            assert!(spec.changes[0].1.contains("TEAMID1234"));
        }
    }

    #[test]
    fn replacements_name_their_exact_target_and_signer() {
        let mut update = exact(10, 11);
        update.to.version = "1.3.0".into();
        let install = replacement_spec_in(Locale::EnUs, &Pending::Install(update));
        assert_eq!(
            install.title.1.as_ref(),
            "Install BroScribe 1.3.0 (build 11) for Apple silicon?"
        );
        assert!(install.warning.unwrap().1.contains("Recording stays off"));
        assert!(
            install.changes[0]
                .1
                .contains("Replaces 1.2.0 (build 10) for Apple silicon. Signed by TEAMID1234.")
        );
        let rollback = replacement_spec_in(Locale::EnUs, &Pending::Rollback(exact(10, 11)));
        assert_eq!(
            rollback.title.1.as_ref(),
            "Roll back to BroScribe 1.2.0 (build 10) for Apple silicon?"
        );
        assert!(
            rollback
                .warning
                .unwrap()
                .1
                .contains("BroScribe Agent restarts")
        );

        assert_eq!(
            Step::Install.args(),
            ["update", "install", "--expectation-stdin"].map(OsString::from)
        );
        assert_eq!(
            Step::Rollback.args(),
            ["update", "rollback", "--expectation-stdin"].map(OsString::from)
        );
        assert_eq!(
            Step::SettingsSet {
                enabled: true,
                expect_revision: 7
            }
            .args(),
            [
                "update",
                "settings",
                "set",
                "--enabled",
                "true",
                "--expect-revision",
                "7"
            ]
            .map(OsString::from)
        );
        assert!(Step::Download.cancellable() && Step::Check.cancellable());
        for step in [Step::Install, Step::Rollback, Step::Recover, Step::Confirm] {
            assert!(
                !step.cancellable(),
                "{step:?} replaces files: never cancelled midway"
            );
        }
        let refusal = |code: &str, message: &str| refusal_text(&CliError::new(code, message));
        assert!(refusal("recording_active", "").contains("after it is saved"));
        assert!(
            refusal(
                "update_installation_contents",
                "Unexpected installation entries: meeting-library. Move them out before retrying."
            )
            .contains("meeting-library. Move them out")
        );
        assert!(
            refusal(
                "update_restart_library_mismatch",
                "Restart BroScribe Agent first so it uses the configured library, then update."
            )
            .contains("Restart BroScribe Agent first")
        );
        assert!(refusal("update_signer_mismatch", "").contains("Nothing was installed"));
        assert_eq!(
            refusal("update_hash_mismatch", "bad hash"),
            "Couldn't continue the update. Bad hash."
        );
        assert_eq!(
            last_check_failure_in(
                Locale::EnUs,
                &CliError::new("spawn", "/x/broscribe: not found")
            ),
            "Couldn't check for updates. BroScribe's command-line tool couldn't start."
        );
        assert!(
            last_check_failure_in(Locale::EnUs, &CliError::new("trust_store_unavailable", "x"))
                .starts_with("The last check didn't finish. ")
        );
    }

    /// Automatic checks start no child (and so use no network) while
    /// updates are off or not set up, and publish the offer when on.
    #[test]
    fn automatic_checks_run_nothing_while_off_and_report_offers_when_on() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let log = dir.path().join("args.log");
        let offer = json!({
            "state": "available", "version": "1.2.0", "build": 11,
            "target": "aarch64-apple-darwin", "size": 1024, "installed": identity(10),
            "signer_pin": "TEAMID1234",
        });
        let cli = {
            let log = log.clone();
            let offer = offer.clone();
            crate::test_support::fake_runner(dir.path().join("lib"), move |req, _| {
                crate::test_support::append_log_line(&log, &req.full_joined());
                crate::test_support::cli_result_json(offer.clone())
            })
        };
        let check = || automatic_check(&Config::load(&data).unwrap().updates, &cli);

        assert_eq!(
            check(),
            AutoCheck::Checked(parse_check(&offer).unwrap()),
            "the built-in source is on by default"
        );
        std::fs::remove_file(&log).unwrap();
        let config = data.join("config.toml");
        std::fs::write(&config, "[updates]\nenabled = false\n").unwrap();
        assert_eq!(check(), AutoCheck::Off);
        std::fs::write(
            &config,
            "[updates]\nenabled = true\nfeed_url = 'https://updates.example/feed.json'\n",
        )
        .unwrap();
        assert_eq!(check(), AutoCheck::Off, "no trusted key");
        assert!(!log.exists(), "nothing ran while off");

        std::fs::write(
            &config,
            format!(
                "[updates]\nenabled = true\nfeed_url = 'https://updates.example/feed.json'\n\
                 trusted_keys = ['{}']\n",
                "ab".repeat(32)
            ),
        )
        .unwrap();
        assert_eq!(
            check(),
            AutoCheck::Checked(CheckResult::Available(Offer {
                release: release(11),
                size: 1024,
                release_notes: None,
                release_notes_i18n: None,
                installed: release(10),
                signer_pin: Some("TEAMID1234".into()),
            }))
        );
        let ran = std::fs::read_to_string(&log).unwrap();
        assert!(ran.contains("--json update check"), "{ran}");
        assert!(!ran.contains("download") && !ran.contains("install"));
    }

    #[gpui::test]
    fn automatic_check_ticks_use_the_saved_wall_clock_and_reread_preferences(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        Config::default().save(&data_dir).unwrap();
        let recent = UpdateCheckAttempt {
            at: Utc::now(),
            failed: false,
        };
        let _checks = cx.update(|cx| {
            ui_state::UiState {
                update_notices: ui_state::UpdateNoticeState {
                    last_attempt: Some(recent),
                    feed_scope: feed_scope(&UpdateSettings::default()),
                    ..Default::default()
                },
                ..Default::default()
            }
            .save(&data_dir.join("ui-state.json"))
            .unwrap();
            ui_state::install(&data_dir, cx);
            start_automatic_checks(&state, cx)
        });
        cx.run_until_parked();
        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 0);

        let offer = json!({
            "state": "available", "version": "1.2.0", "build": 11,
            "size": 1024, "installed": identity(10),
        });
        set_step_json(dir.path(), "check", &offer);
        let overdue = UpdateCheckAttempt {
            at: recent.at - CHECK_PERIOD,
            failed: false,
        };
        let make_due = |cx: &mut App| {
            ui_state::remember_update_notice(cx, |state| state.last_attempt = Some(overdue));
        };
        cx.update(make_due);
        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 1);
        let saved = || ui_state::UiState::load(&data_dir.join("ui-state.json")).update_notices;
        let attempt = saved().last_attempt.unwrap();
        assert!(attempt.at >= recent.at);
        assert!(!attempt.failed);

        // Replacing the file directly can reset its revision. The scheduler
        // still uses the preferences it read from disk.
        std::fs::write(data_dir.join("config.toml"), "[updates]\nenabled = false\n").unwrap();
        cx.update(make_due);
        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 1);
        assert_eq!(saved().last_attempt, None);
        assert_eq!(
            cx.read(|cx| UpdateNotices::current(cx).unwrap().latest().cloned()),
            Some(AutoCheck::Off)
        );
    }

    #[gpui::test]
    fn the_first_poll_checks_a_source_changed_while_the_app_was_closed(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let mut config = Config::default();
        let original_scope = feed_scope(&config.updates);
        config.updates.channel = "preview".into();
        config.save(&data).unwrap();
        let current_scope = feed_scope(&config.updates).unwrap();
        write_check_offer(dir.path(), 11);
        ui_state::UiState {
            update_notices: ui_state::UpdateNoticeState {
                last_attempt: Some(UpdateCheckAttempt {
                    at: Utc::now(),
                    failed: false,
                }),
                feed_scope: original_scope,
                notified_build: Some(11),
                ..Default::default()
            },
            ..Default::default()
        }
        .save(&data.join("ui-state.json"))
        .unwrap();
        let _checks = cx.update(|cx| {
            ui_state::install(&data, cx);
            start_automatic_checks(&state, cx)
        });
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 0);
        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        assert_eq!(
            ran(
                dir.path(),
                &format!("update check --expect-feed-scope {current_scope}")
            ),
            1
        );
        let saved = ui_state::UiState::load(&data.join("ui-state.json")).update_notices;
        assert_eq!(saved.feed_scope.as_deref(), Some(current_scope.as_str()));
        assert!(!saved.last_attempt.unwrap().failed);
        assert_eq!(saved.notified_build, None);
    }

    #[gpui::test]
    fn a_manual_check_loads_an_external_source_change_before_running(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let mut config = Config::default();
        config.updates.enabled = false;
        config.save(&data).unwrap();
        state.update(cx, |state, cx| state.set_config(config.clone(), cx));
        let (view, notices) = cx.update(|cx| {
            ui_state::install(&data, cx);
            (UpdateView::shared(&state, cx), UpdateNotices::global(cx))
        });
        cx.run_until_parked();
        assert_eq!(
            notices.read_with(cx, |notices, _| notices.feed_scope.clone()),
            None
        );

        config.updates.enabled = true;
        config.updates.channel = "preview".into();
        config.save(&data).unwrap();
        write_check_offer(dir.path(), 11);
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        let scope = feed_scope(&config.updates).unwrap();
        assert_eq!(
            ran(
                dir.path(),
                &format!("update check --expect-feed-scope {scope}")
            ),
            1
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.config().clone()),
            config
        );
        assert!(view.read_with(cx, |view, cx| {
            view.banner_state(cx).unwrap().available.is_some()
        }));
    }

    #[gpui::test]
    fn config_stale_clears_the_old_offer_and_a_manual_retry_uses_the_new_source(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (view, notices) = cx.update(|cx| {
            ui_state::install(&data, cx);
            (UpdateView::shared(&state, cx), UpdateNotices::global(cx))
        });
        cx.run_until_parked();
        publish_offer(&notices, 11, cx);
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_some()));
        let old_scope = feed_scope(&UpdateSettings::default()).unwrap();

        set_step_reply(
            dir.path(),
            "check",
            &FakeStepReply {
                exit: 1,
                stdout:
                    json!({"error": {"code": "config_stale", "message": "synthetic source change"}})
                        .to_string(),
                writes: vec![(
                    data.join("config.toml"),
                    "[updates]\nchannel = 'preview'\n".into(),
                )],
                ..FakeStepReply::default()
            },
        );
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        assert_eq!(
            ran(
                dir.path(),
                &format!("update check --expect-feed-scope {old_scope}")
            ),
            1
        );
        assert!(view.read_with(cx, |view, cx| {
            view.banner_state(cx).is_none()
                && view
                    .message_in(i18n::locale(cx))
                    .as_ref()
                    .is_some_and(|(error, text)| *error && text.contains("Try again"))
        }));
        let config = Config::load(&data).unwrap();
        assert_eq!(config.updates.channel, "preview");
        let scope = feed_scope(&config.updates).unwrap();
        assert_eq!(
            state.read_with(cx, |state, _| state.config().clone()),
            config
        );
        assert_eq!(
            notices.read_with(cx, |notices, _| notices.menu_state(false)),
            crate::menu::UpdateMenu::Check
        );

        write_check_offer(dir.path(), 11);
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        assert_eq!(
            ran(
                dir.path(),
                &format!("update check --expect-feed-scope {scope}")
            ),
            1
        );
        assert!(view.read_with(cx, |view, cx| {
            view.banner_state(cx).unwrap().available.is_some()
        }));
    }

    #[gpui::test]
    fn a_background_check_suppresses_a_build_staged_by_the_cli(cx: &mut gpui::TestAppContext) {
        use crate::ui::a11y_tree::draw_and_read;
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let notifier = FakeNotifier::default();
        let (view, notices, _host, _checks) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (view, notices, host, start_automatic_checks(&state, cx))
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| matches!(
            view.snapshot().unwrap().state,
            UpdateState::Idle
        )));
        // The previous offer had already been announced.
        cx.update(|cx| {
            ui_state::remember_update_notice(cx, |saved| saved.notified_build = Some(11))
        });
        publish_offer(&notices, 11, cx);
        let executor = cx.executor().clone();
        let cx = render_updates(&view, cx);
        let before = cx.update(draw_and_read);
        assert_eq!(
            before.nodes[before.find("updates-download")].name,
            "Download"
        );
        let status_reads = ran(dir.path(), "update status");
        set_pending(dir.path(), staged(10, 11), "11");
        write_check_offer(dir.path(), 11);
        executor.advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 1);
        assert_eq!(ran(dir.path(), "update status"), status_reads + 1);
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        assert_eq!(
            notices.read_with(cx, |notices, _| notices.menu_state(false)),
            crate::menu::UpdateMenu::Check
        );
        let after = cx.update(draw_and_read);
        assert_eq!(after.nodes[after.find("updates-install")].name, "Install");
        assert!(
            after
                .nodes
                .iter()
                .all(|node| node.element_id.as_deref() != Some("updates-download"))
        );
        assert!(notifier.actions.lock().unwrap().is_empty());
    }

    fn render_updates<'a>(
        view: &Entity<UpdateView>,
        cx: &'a mut gpui::TestAppContext,
    ) -> &'a mut gpui::VisualTestContext {
        let view = view.clone();
        let (_, cx) = cx.add_window_view(|window, cx| gpui::component::Root::new(view, window, cx));
        cx.simulate_resize(gpui::size(gpui::px(770.), gpui::px(960.)));
        cx
    }

    fn rendered_update_switch(window: &mut Window, cx: &mut App) -> String {
        crate::ui::a11y_tree::draw_and_read(window, cx);
        let tree: Value = serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
        tree["nodes"]
            .as_object()
            .unwrap()
            .values()
            .find(|node| node["element_id"] == r#"Name("updates-auto")"#)
            .and_then(|node| node["aria"]["toggled"].as_str())
            .expect("the rendered switch has a toggled state")
            .to_owned()
    }

    #[gpui::test]
    fn rendered_controls_follow_external_enable_and_disable(cx: &mut gpui::TestAppContext) {
        use crate::ui::a11y_tree::draw_and_read;
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let mut config = Config::default();
        config.updates.enabled = false;
        config.save(&data).unwrap();
        set_pending(dir.path(), json!({"state": "off"}), "");
        let (view, _checks) = cx.update(|cx| {
            ui_state::install(&data, cx);
            (
                UpdateView::shared(&state, cx),
                start_automatic_checks(&state, cx),
            )
        });
        cx.run_until_parked();
        let executor = cx.executor().clone();
        let cx = render_updates(&view, cx);
        assert_eq!(cx.update(rendered_update_switch), "False");
        let click_check = |cx: &mut gpui::VisualTestContext| {
            cx.update(draw_and_read);
            let check = cx.debug_bounds("updates-check").unwrap();
            cx.simulate_click(check.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        click_check(cx);
        assert_eq!(ran(dir.path(), "update check"), 0);

        config.updates.enabled = true;
        config.save(&data).unwrap();
        set_pending(dir.path(), json!({"state": "idle"}), "");
        write_check_offer(dir.path(), 11);
        executor.advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        assert_eq!(cx.update(rendered_update_switch), "True");
        assert_eq!(ran(dir.path(), "update check"), 1);
        click_check(cx);
        assert_eq!(
            ran(dir.path(), "update check"),
            2,
            "rendered Check is enabled"
        );

        config.updates.enabled = false;
        config.save(&data).unwrap();
        set_pending(dir.path(), json!({"state": "off"}), "");
        // The still-enabled control discovers the refusal and reloads status.
        click_check(cx);
        assert_eq!(cx.update(rendered_update_switch), "False");
        let tree = cx.update(draw_and_read);
        assert_eq!(tree.nodes[tree.find("updates-message")].role, "Alert");
        let status_reads = ran(dir.path(), "update status");
        click_check(cx);
        assert_eq!(ran(dir.path(), "update check"), 2);
        assert_eq!(
            ran(dir.path(), "update status"),
            status_reads,
            "rendered Check is disabled"
        );
    }

    #[gpui::test]
    fn polling_restores_the_off_switch_after_a_transient_status_failure(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let mut config = Config::default();
        config.updates.enabled = false;
        config.save(&data).unwrap();
        set_pending(dir.path(), json!({"state": "off"}), "");
        let (view, _checks) = cx.update(|cx| {
            (
                UpdateView::shared(&state, cx),
                start_automatic_checks(&state, cx),
            )
        });
        cx.run_until_parked();
        let executor = cx.executor().clone();
        let cx = render_updates(&view, cx);
        set_step_error(dir.path(), "status", "io", "synthetic");
        view.update(cx, |view, cx| view.refresh(cx));
        cx.run_until_parked();
        assert_eq!(cx.update(rendered_update_switch), "False");
        let click_switch = |cx: &mut gpui::VisualTestContext| {
            let switch = cx.debug_bounds("updates-auto").unwrap();
            cx.simulate_click(switch.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        click_switch(cx);
        assert_eq!(ran(dir.path(), "settings set"), 0);

        let reads = ran(dir.path(), "update status");
        executor.advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 1);
        clear_step_reply(dir.path(), "status");
        for _ in 0..2 {
            executor.advance_clock(CHECK_TICK);
            cx.run_until_parked();
        }
        assert_eq!(ran(dir.path(), "update status"), reads + 2);
        assert_eq!(ran(dir.path(), "update check"), 0);
        view.read_with(cx, |view, _| {
            assert_eq!(view.message_in(Locale::EnUs).as_ref(), None)
        });

        assert_eq!(cx.update(rendered_update_switch), "False");
        click_switch(cx);
        assert_eq!(
            ran(
                dir.path(),
                "settings set --enabled true --expect-revision 3"
            ),
            1,
        );
    }

    #[gpui::test]
    fn off_or_unavailable_status_blocks_automatic_publication(cx: &mut gpui::TestAppContext) {
        for local_state in [
            json!({"state": "off"}),
            json!({"state": "unavailable", "code": "busy", "message": "synthetic error"}),
        ] {
            let mut app = cx.new_app();
            let dir = tempfile::tempdir().unwrap();
            let (state, _, _) = state_with_synthetic_cli(&mut app, dir.path());
            let data = state.read_with(&app, |state, _| state.paths().data_dir.clone());
            let notifier = FakeNotifier::default();
            *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
            let (view, notices, _host, _checks) = app.update(|cx| {
                ui_state::install(&data, cx);
                let (daemon, view, notices) = test_notice_state(&state, cx);
                let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
                (view, notices, host, start_automatic_checks(&state, cx))
            });
            app.run_until_parked();
            write_check_offer(dir.path(), 11);
            set_pending(dir.path(), local_state.clone(), "");
            if local_state["state"] == "off" {
                let mut config = Config::load(&data).unwrap();
                config.updates.enabled = false;
                let child_dir = dir.path().join("child");
                config.save(&child_dir).unwrap();
                let mut reply = read_step_reply(dir.path(), "check").unwrap();
                reply
                    .copies
                    .push((child_dir.join("config.toml"), data.join("config.toml")));
                set_step_reply(dir.path(), "check", &reply);
            }
            app.executor().advance_clock(FIRST_CHECK_DELAY);
            app.run_until_parked();
            assert_eq!(ran(dir.path(), "update check"), 1);
            assert!(view.read_with(&app, |view, cx| view.banner_state(cx).is_none()));
            assert!(notifier.actions.lock().unwrap().is_empty());
            let saved = ui_state::UiState::load(&data.join("ui-state.json")).update_notices;
            assert_eq!(saved.outstanding_offer, None);
            if local_state["state"] == "off" {
                assert_eq!(saved.last_attempt, None);
                assert_eq!(
                    notices.read_with(&app, |notices, _| notices.latest.clone()),
                    Some(AutoCheck::Off)
                );
                assert!(!view.read_with(&app, |view, _| view.snapshot().unwrap().enabled));
            } else {
                let attempt = saved.last_attempt.unwrap();
                assert!(attempt.failed);
                assert!(check_due(attempt.at + TimeDelta::hours(1), Some(attempt)));
                assert!(notices.read_with(&app, |notices, _| {
                    matches!(notices.latest(), Some(AutoCheck::Failed(error)) if error.code == "busy")
                }));
            }
            app.quit();
        }
    }

    #[gpui::test]
    fn definitive_negative_clears_offers_even_if_local_status_fails(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (view, notices) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (_, view, notices) = test_notice_state(&state, cx);
            (view, notices)
        });
        cx.run_until_parked();
        for result in [
            CheckResult::NoVerifiedUpdate,
            CheckResult::UpToDate {
                installed: release(10),
            },
        ] {
            publish_offer(&notices, 11, cx);
            assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_some()));
            set_step_exit(dir.path(), "status", 1);
            let at = Utc::now();
            let sequence = notices.update(cx, |notices, cx| notices.begin_check(at, cx));
            let outcome = AutoCheck::Checked(result);
            view.update(cx, |view, cx| {
                view.finish_automatic_check(sequence, at, outcome.clone(), cx)
            });
            cx.run_until_parked();
            notices.read_with(cx, |notices, cx| {
                assert_eq!(notices.latest(), Some(&outcome));
                assert!(notices.verified_notice(cx).is_none());
            });
            let saved = ui_state::UiState::load(&data.join("ui-state.json")).update_notices;
            assert_eq!(saved.outstanding_offer, None);
            assert_eq!(
                saved.last_attempt,
                Some(UpdateCheckAttempt { at, failed: true })
            );
            clear_step_reply(dir.path(), "status");
            view.update(cx, |view, cx| view.refresh(cx));
            cx.run_until_parked();
            assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        }
    }

    #[gpui::test]
    fn failed_deferred_revalidation_retries_after_an_hour_without_a_window(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (daemon, view, _checks) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, _) = test_notice_state(&state, cx);
            (daemon, view, start_automatic_checks(&state, cx))
        });
        cx.run_until_parked();
        set_recording(&daemon, true, cx);
        write_check_offer(dir.path(), 11);
        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        let saved = || ui_state::UiState::load(&data.join("ui-state.json")).update_notices;
        assert!(!saved().last_attempt.unwrap().failed);
        set_step_exit(dir.path(), "status", 1);
        set_recording(&daemon, false, cx);
        cx.run_until_parked();
        let attempt = saved().last_attempt.unwrap();
        assert!(attempt.failed);
        assert!(!check_due(
            attempt.at + TimeDelta::minutes(59),
            Some(attempt)
        ));
        assert!(check_due(attempt.at + TimeDelta::hours(1), Some(attempt)));
        assert_eq!(saved().outstanding_offer.unwrap().build, 11);
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        assert_eq!(ran(dir.path(), "update check"), 1);
    }

    #[gpui::test]
    fn offline_automatic_checks_refresh_cli_staging_and_keep_only_eligible_banners(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (view, notices) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (_, view, notices) = test_notice_state(&state, cx);
            (view, notices)
        });
        cx.run_until_parked();
        publish_offer(&notices, 11, cx);
        for update in [json!({"state": "idle"}), staged(10, 11)] {
            let staged = update["state"] == "staged";
            set_pending(dir.path(), update, "11");
            let at = Utc::now();
            let sequence = notices.update(cx, |notices, cx| notices.begin_check(at, cx));
            view.update(cx, |view, cx| {
                view.finish_automatic_check(
                    sequence,
                    at,
                    AutoCheck::Failed(CliError::new("offline", "")),
                    cx,
                );
            });
            cx.run_until_parked();
            view.read_with(cx, |view, cx| {
                assert_eq!(view.banner_state(cx).is_some(), !staged)
            });
        }
        view.update(cx, |view, cx| {
            view.request_install(cx);
            assert!(
                matches!(view.pending(), Some(Pending::Install(update)) if update.to.build == 11)
            );
        });
        assert_eq!(ran(dir.path(), "update install"), 0);
    }

    #[gpui::test]
    fn installing_waits_for_a_fresh_admission_read(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        set_pending(dir.path(), staged(10, 11), "11");
        let view = cx.new(|cx| UpdateView::new(synthetic_cli(dir.path()), cx));
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, cx| view.card_state(cx).unwrap().enabled));

        set_step_error(dir.path(), "status", "io", "synthetic");
        for failed in [true, false] {
            if !failed {
                set_step_json(
                    dir.path(),
                    "status",
                    &json!({
                        "update": staged(10, 11), "agent": {"running": true}
                    }),
                );
            }
            view.update(cx, |view, cx| view.refresh(cx));
            cx.run_until_parked();
            view.update(cx, |view, cx| {
                assert_eq!(view.last_status_failed, failed);
                assert!(view.staged_release().is_some());
                assert!(!view.card_state(cx).unwrap().enabled);
                view.request_install(cx);
                assert!(view.pending().is_none());
            });
        }
        clear_step_reply(dir.path(), "status");
        view.update(cx, |view, cx| view.refresh(cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.request_install(cx);
            assert_eq!(view.pending(), Some(&Pending::Install(exact(10, 11))));
        });
    }

    #[gpui::test]
    fn an_observed_hold_survives_an_unavailable_agent_until_status_confirms_release(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let view = cx.new(|cx| UpdateView::new(cli, cx));
        for (agent, held) in [
            (
                json!({"running": true, "install": {"fence": 4, "durable": true}}),
                true,
            ),
            (json!({"running": null, "code": "timeout"}), true),
            (
                json!({"running": false, "install": {"fence": 4, "durable": true}}),
                true,
            ),
            (
                json!({"running": true, "install": {"fence": 4, "durable": true}}),
                true,
            ),
            (json!({"running": true, "install": null}), false),
        ] {
            status["agent"] = agent;
            std::fs::write(&path, status.to_string()).unwrap();
            view.update(cx, |view, cx| view.refresh(cx));
            cx.run_until_parked();
            view.read_with(cx, |view, cx| {
                assert_eq!(view.notices.read(cx).holding(), held);
                assert_eq!(view.banner_state(cx).is_some(), held);
            });
        }
    }

    #[gpui::test]
    fn agent_refusals_keep_recovery_visible_after_a_legacy_rollback(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        status["update"] = staged(10, 11);
        status["update"]["state"] = json!("awaiting_confirmation");
        status["agent"] = json!({"running": false, "install": {"fence": 4, "durable": true}});
        std::fs::write(&path, status.to_string()).unwrap();
        write_check_offer(dir.path(), 12);
        let view = cx.new(|cx| UpdateView::new(cli, cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        let recovery = "The previous version is back. Restart BroScribe, start its agent, then choose Finish recovery before recording.";
        for (step, code, expected, refusal, restart) in [
            (
                Step::Confirm,
                "update_agent_registration_required",
                "Recording stays off. Start or set up BroScribe Agent from the installed copy, approve it in System Settings if asked, then choose Keep this version again.",
                Some("Approve it in System Settings"),
                None,
            ),
            (
                Step::Confirm,
                "update_agent_unproven",
                "Couldn't keep this version. BroScribe Agent didn't confirm the installed build. Recording stays off.",
                Some("Restart the installed BroScribe and choose Finish recovery."),
                None,
            ),
            (
                Step::Rollback,
                "update_restored_agent_start_required",
                recovery,
                None,
                Some(Restart::Relaunch),
            ),
        ] {
            let error = CliError::answered(code, "The agent did not prove its build.");
            if let Some(refusal) = refusal {
                assert!(refusal_text(&error).contains(refusal));
            } else {
                // The restored 0.2.0 CLI now answers the post-rollback refresh.
                status["agent"] = json!({"running": false});
                status["update"] = json!({"state": "idle"});
                status["settings"]
                    .as_object_mut()
                    .unwrap()
                    .remove("revision");
                status["installed"]["version"] = json!("0.2.0");
                std::fs::write(&path, status.to_string()).unwrap();
            }
            view.update(cx, |view, cx| view.finished(step, Err(error), cx));
            cx.run_until_parked();
            view.read_with(cx, |view, cx| {
                assert_eq!(
                    view.message_in(Locale::EnUs).as_ref(),
                    Some(&(true, expected.into()))
                );
                assert_eq!(view.restart(), restart);
                let notices = view.notices.read(cx);
                assert!(notices.holding());
                assert_eq!(notices.offer().unwrap().release.build, 12);
                assert!(notices.visible_offer(false).is_none());
                assert!(view.banner_state(cx).unwrap().available.is_none());
            });
        }

        view.read_with(cx, |view, cx| {
            let snapshot = view.snapshot().unwrap();
            assert_eq!(snapshot.agent_running, Some(false));
            assert_eq!(snapshot.state, UpdateState::Idle);
            assert!(!snapshot.admission_known);
            assert_eq!(
                view.message_in(Locale::EnUs).as_ref(),
                Some(&(true, recovery.into()))
            );
            assert_eq!(view.restart(), Some(Restart::Relaunch));
            assert!(view.notices.read(cx).notice_deferred(false));
            assert!(view.notices.read(cx).visible_offer(false).is_none());
            let banner = view.banner_state(cx).unwrap();
            assert_eq!(banner.hold, Some(UpdateHold::Held { handed_off: false }));
            assert_eq!(
                banner.message.as_ref(),
                view.message_in(Locale::EnUs).as_ref()
            );
            assert!(banner.available.is_none());
        });
    }

    #[gpui::test]
    fn background_controls_keep_the_status_revision_across_external_enable(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (view, notices) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (_, view, notices) = test_notice_state(&state, cx);
            (view, notices)
        });
        cx.run_until_parked();
        let mut config = Config::load(&data).unwrap();
        config.updates.enabled = false;
        config.save(&data).unwrap();
        let old_revision = config.revision();
        set_pending(dir.path(), json!({"state": "off"}), "");
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        status["settings"]["revision"] = json!(old_revision);
        std::fs::write(&path, status.to_string()).unwrap();
        config.updates.enabled = true;
        config.consent_reminder = true;
        config.save(&data).unwrap();

        let at = Utc::now();
        let sequence = notices.update(cx, |notices, cx| notices.begin_check(at, cx));
        view.update(cx, |view, cx| {
            view.finish_automatic_check(sequence, at, available_outcome(11), cx)
        });
        cx.run_until_parked();
        assert_eq!(
            state.read_with(cx, |state, _| state.config().clone()),
            config
        );
        view.read_with(cx, |view, cx| {
            let snapshot = view.snapshot().unwrap();
            assert!(!snapshot.enabled);
            assert_eq!(snapshot.settings_revision, Some(old_revision));
            assert!(view.banner_state(cx).is_none());
        });
        assert_eq!(ran(dir.path(), "settings show"), 0);
    }

    #[gpui::test]
    fn superseded_automatic_status_cannot_overwrite_a_new_check(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let view = cx.new(|cx| UpdateView::new(cli, cx));
        cx.run_until_parked();
        set_pending(dir.path(), json!({"state": "off"}), "");
        let original = view.update(cx, |view, cx| {
            let at = Utc::now();
            let sequence = view
                .notices
                .update(cx, |notices, cx| notices.begin_check(at, cx));
            view.finish_automatic_check(sequence, at, available_outcome(11), cx);
            view.notices.update(cx, |notices, cx| {
                let next = notices.begin_check(at, cx);
                notices.finish_check(next, at, Some(available_outcome(12)), false, cx);
            });
            view.snapshot.clone()
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.snapshot, original);
            assert_eq!(view.notices.read(cx).offer().unwrap().release.build, 12);
        });
    }

    #[gpui::test]
    fn automatic_status_does_not_retry_or_publish_during_an_explicit_step(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let view = cx.new(|cx| UpdateView::new(cli, cx));
        cx.run_until_parked();
        for phase in [
            Phase::Running(Step::Download),
            Phase::Downloading {
                bytes: 1,
                total: 10,
            },
            Phase::Running(Step::SettingsSet {
                enabled: false,
                expect_revision: 3,
            }),
        ] {
            let reads = ran(dir.path(), "update status");
            view.update(cx, |view, cx| {
                view.enter(Phase::Ready);
                let at = Utc::now();
                let sequence = view.notices.update(cx, |notices, cx| {
                    notices.set_preferences(&UpdateSettings::default(), cx);
                    notices.begin_check(at, cx)
                });
                view.finish_automatic_check(sequence, at, available_outcome(11), cx);
                // The explicit step supersedes the read before its result is applied.
                view.generation += 1;
                view.enter(phase.clone());
            });
            cx.run_until_parked();
            assert_eq!(ran(dir.path(), "update status"), reads + 1);
            view.read_with(cx, |view, cx| {
                assert_eq!(view.phase(), &phase);
                assert!(view.notices.read(cx).latest().is_none());
            });
        }
    }

    #[gpui::test]
    fn an_unconfigured_updates_pane_refreshes_once_when_turned_off(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(
            Config::path(&data),
            "[updates]\nenabled = true\nfeed_url = \"https://updates.example/feed.json\"\n",
        )
        .unwrap();
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        status["settings"]["trusted_keys"] = json!(0);
        status["settings"]["source"] = json!("overridden");
        status["update"] = json!({"state": "unavailable", "code": "not_configured"});
        std::fs::write(&path, status.to_string()).unwrap();
        let (view, _checks) = cx.update(|cx| {
            (
                UpdateView::shared(&state, cx),
                start_automatic_checks(&state, cx),
            )
        });
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, _| {
            let snapshot = view.snapshot().unwrap();
            snapshot.enabled && !snapshot.configured
        }));
        let reads = ran(dir.path(), "update status");
        for delay in [FIRST_CHECK_DELAY, CHECK_TICK] {
            cx.executor().advance_clock(delay);
            cx.run_until_parked();
        }
        assert_eq!(ran(dir.path(), "update status"), reads);

        std::fs::write(
            Config::path(&data),
            "[updates]\nenabled = false\nfeed_url = \"https://updates.example/feed.json\"\n",
        )
        .unwrap();
        status["settings"]["enabled"] = json!(false);
        status["update"] = json!({"state": "off"});
        std::fs::write(path, status.to_string()).unwrap();
        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 1);
        assert!(view.read_with(cx, |view, _| !view.snapshot().unwrap().enabled));
        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 1);
        assert_eq!(ran(dir.path(), "update check"), 0);
    }

    #[gpui::test]
    fn a_superseded_manual_check_cannot_display_a_definitive_result(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let view = cx.new(|cx| UpdateView::new(cli, cx));
        cx.run_until_parked();
        for result in [
            CheckResult::NoVerifiedUpdate,
            CheckResult::UpToDate {
                installed: release(10),
            },
        ] {
            view.update(cx, |view, cx| {
                let at = Utc::now();
                let sequence = view
                    .notices
                    .update(cx, |notices, cx| notices.begin_check(at, cx));
                let mut config = Config::default();
                config.updates.channel = "beta".into();
                let status = view.snapshot().unwrap().clone();
                view.apply_local_status(
                    Instant::now(),
                    Ok(config),
                    Ok(status),
                    Some(CompletedCheck {
                        sequence,
                        at,
                        outcome: Some(AutoCheck::Checked(result)),
                        manual: true,
                    }),
                    cx,
                );
                assert_eq!(view.message_in(Locale::EnUs).as_ref(), None);
                assert!(view.notices.read(cx).latest().is_none());
            });
            view.update(cx, |view, cx| view.apply_config(Config::default(), cx));
        }
    }

    #[gpui::test]
    fn ending_capture_revalidates_a_deferred_offer_without_a_window(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (daemon, view, _host, _checks) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, _) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (daemon, view, host, start_automatic_checks(&state, cx))
        });
        cx.run_until_parked();
        set_recording(&daemon, true, cx);
        write_check_offer(dir.path(), 11);
        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        let saved = || ui_state::UiState::load(&data.join("ui-state.json")).update_notices;
        assert_eq!(saved().outstanding_offer.unwrap().build, 11);
        assert!(notifier.actions.lock().unwrap().is_empty());
        let status_reads = ran(dir.path(), "update status");

        set_pending(dir.path(), staged(10, 11), "11");
        set_recording(&daemon, false, cx);
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), status_reads + 1);
        assert_eq!(ran(dir.path(), "update check"), 1);
        assert!(notifier.actions.lock().unwrap().is_empty());
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        assert_eq!(saved().outstanding_offer, None);
    }

    #[gpui::test]
    fn releasing_an_update_hold_refreshes_status_before_announcing(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (view, notices, _host, _checks) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (view, notices, host, start_automatic_checks(&state, cx))
        });
        cx.run_until_parked();
        let status = dir.path().join("status.json");
        let mut held: Value = serde_json::from_slice(&std::fs::read(&status).unwrap()).unwrap();
        held["agent"]["install"] = json!({"fence": 4, "durable": true});
        std::fs::write(status, held.to_string()).unwrap();
        cx.update(|cx| admission_changed(true, cx));
        cx.run_until_parked();
        write_check_offer(dir.path(), 11);
        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        notices.read_with(cx, |notices, cx| {
            assert!(notices.holding());
            assert_eq!(notices.verified_notice(cx).unwrap().1.build, 11);
        });
        assert!(notifier.actions.lock().unwrap().is_empty());

        set_pending(dir.path(), staged(10, 11), "11");
        cx.update(|cx| admission_changed(false, cx));
        cx.run_until_parked();
        assert!(!notices.read_with(cx, |notices, _| notices.holding()));
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        assert!(notifier.actions.lock().unwrap().is_empty());
    }

    fn assert_cold_start_defers_offers_until_agent_status_recovers(
        cx: &mut gpui::TestAppContext,
        durable_hold: bool,
    ) {
        let dir = tempfile::tempdir().unwrap();
        init_synthetic_dir(dir.path());
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        status["agent"] = json!({"running": null, "code": "busy"});
        if durable_hold {
            status["agent"]["install"] = json!({"fence": 4, "durable": true});
        }
        std::fs::write(&path, status.to_string()).unwrap();
        write_check_offer(dir.path(), 11);

        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (view, _host, _checks) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, _) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (view, host, start_automatic_checks(&state, cx))
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let notices = view.notices.read(cx);
            assert_eq!(notices.holding(), durable_hold);
            assert!(notices.notice_deferred(false));
            assert_eq!(notices.verified_notice(cx).unwrap().1.build, 11);
            assert!(notices.visible_offer(false).is_none());
            assert!(
                view.banner_state(cx)
                    .and_then(|banner| banner.available)
                    .is_none()
            );
        });
        assert!(notifier.actions.lock().unwrap().is_empty());
        let reads = ran(dir.path(), "update status");

        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 1);
        assert!(notifier.actions.lock().unwrap().is_empty());

        status["agent"] = json!({"running": true, "install": null});
        std::fs::write(&path, status.to_string()).unwrap();
        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 2);
        assert_eq!(ran(dir.path(), "update check"), 1);
        assert_eq!(
            view.read_with(cx, |view, cx| view
                .banner_state(cx)
                .unwrap()
                .available
                .unwrap()
                .build),
            11
        );
        let posted = notifier.actions.lock().unwrap();
        assert_eq!(posted.len(), 1);
        assert!(posted[0].id.ends_with("-11"));
    }

    #[gpui::test]
    fn cold_start_defers_offers_when_a_failed_agent_query_reports_a_durable_hold(
        cx: &mut gpui::TestAppContext,
    ) {
        assert_cold_start_defers_offers_until_agent_status_recovers(cx, true);
    }

    #[gpui::test]
    fn cold_start_defers_offers_when_a_failed_agent_query_reports_no_hold(
        cx: &mut gpui::TestAppContext,
    ) {
        assert_cold_start_defers_offers_until_agent_status_recovers(cx, false);
    }

    #[gpui::test]
    fn the_first_agent_state_revalidates_a_disk_only_hold_without_a_window(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::menu::{self, StatusSources, tray_record_start_enabled};
        use broscribe_platform::fakes::FakeStatusItem;

        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let mut config = Config::default();
        config.updates.enabled = false;
        config.save(&data).unwrap();
        set_pending(dir.path(), json!({"state": "off"}), "");
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        status["agent"] = json!({"running": false, "install": {"fence": 4, "durable": true}});
        std::fs::write(&path, status.to_string()).unwrap();
        let (daemon, view, notices, _checks) = cx.update(|cx| {
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let notifications = NotificationHost::attach(
                daemon.clone(),
                Box::new(FakeNotifier::default()),
                data,
                cx,
            );
            let agent =
                cx.new(|cx| crate::launch::AgentStarter::new(state.clone(), daemon.clone(), cx));
            let (tx, clicks) = mpsc::unbounded();
            menu::install(
                Some(Box::new(FakeStatusItem::new(tx))),
                clicks,
                StatusSources {
                    state: state.clone(),
                    daemon: daemon.clone(),
                    notifications,
                    agent,
                },
                None,
                cx,
            );
            (daemon, view, notices, start_automatic_checks(&state, cx))
        });
        cx.run_until_parked();
        assert_eq!(
            notices.read_with(cx, |notices, _| notices.menu_state(false)),
            crate::menu::UpdateMenu::Recover,
        );
        let reads = ran(dir.path(), "update status");

        status["agent"] = json!({"running": null, "code": "timeout"});
        std::fs::write(&path, status.to_string()).unwrap();
        daemon.update(cx, |daemon, cx| {
            daemon.received(broscribe_ipc::Event::Lagged { dropped: 1 }, cx)
        });
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads);

        let state = serde_json::from_value(json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": "/synthetic/library",
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" },
            "install": null
        }))
        .unwrap();
        let event = broscribe_ipc::Event::State(Box::new(state));
        daemon.update(cx, |daemon, cx| daemon.received(event.clone(), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            let snapshot = view.snapshot().unwrap();
            assert_eq!(snapshot.settings_revision, Some(3));
            assert_eq!(snapshot.agent_running, None);
        });
        assert!(!cx.update(|cx| tray_record_start_enabled(cx)));
        daemon.update(cx, |daemon, cx| daemon.received(event, cx));
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 1);

        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 2);
        assert!(!cx.update(|cx| tray_record_start_enabled(cx)));

        status["agent"] = json!({"running": true, "install": null});
        std::fs::write(&path, status.to_string()).unwrap();
        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert!(cx.update(|cx| tray_record_start_enabled(cx)));
        assert!(!notices.read_with(cx, |notices, _| notices.holding()));

        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 3);
        assert_eq!(ran(dir.path(), "update check"), 0);
    }

    #[gpui::test]
    fn an_automatic_status_read_preserves_the_named_confirmation(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        set_pending(dir.path(), staged(10, 11), "11");
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (view, _checks) = cx.update(|cx| {
            ui_state::install(&data, cx);
            (
                UpdateView::shared(&state, cx),
                start_automatic_checks(&state, cx),
            )
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| view.request_install(cx));
        set_pending(dir.path(), staged(10, 12), "12");
        write_check_offer(dir.path(), 12);
        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.phase(), &Phase::Confirming);
            assert!(matches!(view.pending(), Some(Pending::Install(update)) if update.to.build == 11));
            assert!(
                matches!(&view.snapshot().unwrap().state, UpdateState::Staged(update) if update.to.build == 12)
            );
        });
        let reads = ran(dir.path(), "update status");
        let mut config = Config::load(&data).unwrap();
        config.updates.enabled = false;
        config.save(&data).unwrap();
        set_pending(dir.path(), json!({"state": "off"}), "");
        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update status"), reads + 1);
        assert_eq!(ran(dir.path(), "update check"), 1);
        view.update(cx, |view, cx| {
            assert_eq!(view.phase(), &Phase::Confirming);
            assert!(
                matches!(view.pending(), Some(Pending::Install(update)) if update.to.build == 11)
            );
            view.cancel_pending(cx);
            assert_eq!(view.phase(), &Phase::Ready);
            assert!(matches!(view.snapshot().unwrap().state, UpdateState::Off));
        });
        let cx = render_updates(&view, cx);
        assert_eq!(cx.update(rendered_update_switch), "False");
        assert_eq!(ran(dir.path(), "update install"), 0);
    }

    #[gpui::test]
    fn manual_check_never_publishes_a_build_already_staged(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (view, notices, _host) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (view, notices, host)
        });
        cx.run_until_parked();
        let _observe = cx.update(|cx| {
            let view = view.clone();
            cx.observe(&notices, move |_, cx| {
                assert!(view.read(cx).banner_state(cx).is_none())
            })
        });
        let status_reads = ran(dir.path(), "update status");
        set_pending(dir.path(), staged(10, 11), "11");
        write_check_offer(dir.path(), 11);
        view.update(cx, |view, cx| view.check_for_updates(cx));
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 1);
        assert_eq!(ran(dir.path(), "update status"), status_reads + 1);
        assert!(notifier.actions.lock().unwrap().is_empty());
        view.read_with(cx, |view, _| {
            assert!(matches!(
                view.snapshot().unwrap().state,
                UpdateState::Staged(_)
            ))
        });
    }

    fn available_outcome(build: u64) -> AutoCheck {
        AutoCheck::Checked(CheckResult::Available(Offer {
            release: release(build),
            installed: release(10),
            size: 1024,
            release_notes: None,
            release_notes_i18n: None,
            signer_pin: None,
        }))
    }

    fn write_check_offer(dir: &Path, build: u64) {
        let offer = json!({
            "state": "available", "version": "1.2.0", "build": build,
            "size": 1024, "installed": identity(10),
        });
        set_step_json(dir, "check", &offer);
    }

    #[gpui::test]
    fn a_fresh_app_reverifies_an_offer_deferred_before_relaunch(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        set_pending(dir.path(), json!({"state": "idle"}), "");
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let notifier = FakeNotifier::default();
        let (daemon, _, notices, host) = cx.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (daemon, view, notices, host)
        });
        set_recording(&daemon, true, cx);
        let at = Utc::now();
        notices.update(cx, |notices, cx| {
            let sequence = notices.begin_check(at, cx);
            notices.finish_check(sequence, at, Some(available_outcome(11)), false, cx);
        });
        cx.run_until_parked();
        let saved = ui_state::UiState::load(&data.join("ui-state.json")).update_notices;
        assert_eq!(
            saved.outstanding_offer,
            Some(SavedUpdateOffer {
                version: "1.2.0".into(),
                build: 11
            })
        );
        assert_eq!(
            saved.last_attempt,
            Some(UpdateCheckAttempt { at, failed: false })
        );
        assert_eq!(saved.notified_build, None);
        assert!(notifier.actions.lock().unwrap().is_empty());
        drop(host);
        cx.quit();

        // On disk the hint is for build 11, but the feed now offers build 12.
        write_check_offer(dir.path(), 12);
        let mut fresh = cx.new_app();
        let (state, _, _) = state_with_synthetic_cli(&mut fresh, dir.path());
        let notifier = FakeNotifier::default();
        *notifier.delivery.lock().unwrap() = Some(NotificationDelivery::Delivered);
        let (view, _host, _checks) = fresh.update(|cx| {
            ui_state::install(&data, cx);
            let (daemon, view, _) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, &data, cx);
            (view, host, start_automatic_checks(&state, cx))
        });
        fresh.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 0);
        assert!(view.read_with(&fresh, |view, cx| view.banner_state(cx).is_none()));
        fresh.executor().advance_clock(FIRST_CHECK_DELAY);
        fresh.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 1);
        assert!(view.read_with(&fresh, |view, cx| {
            view.banner_state(cx).unwrap().available.unwrap().build == 12
        }));
        let posted = notifier.actions.lock().unwrap();
        assert_eq!(posted.len(), 1);
        assert!(posted[0].id.ends_with("-12"));
    }

    #[gpui::test]
    fn a_revision_reset_enables_checks_and_a_damaged_off_config_does_not_record_attempts(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let mut disabled = Config::default();
        disabled.updates.enabled = false;
        disabled.save(&data).unwrap();
        assert!(disabled.revision() > 0);
        state.update(cx, |state, cx| state.set_config(disabled, cx));
        let config_path = data.join("config.toml");
        std::fs::write(&config_path, "[updates").unwrap();
        let (notices, _checks) = cx.update(|cx| {
            ui_state::install(&data, cx);
            (
                UpdateNotices::global(cx),
                start_automatic_checks(&state, cx),
            )
        });
        cx.run_until_parked();
        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 0);
        assert_eq!(
            ui_state::UiState::load(&data.join("ui-state.json"))
                .update_notices
                .last_attempt,
            None
        );
        assert_eq!(
            notices.read_with(cx, |notices, _| notices.latest().cloned()),
            Some(AutoCheck::Off)
        );

        std::fs::write(&config_path, "[updates]\nenabled = true\n").unwrap();
        write_check_offer(dir.path(), 11);
        cx.executor().advance_clock(CHECK_TICK);
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 1);
        assert!(!state.read_with(cx, |state, _| state.config().updates.enabled));
        notices.read_with(cx, |notices, cx| {
            assert!(matches!(notices.latest(), Some(AutoCheck::Checked(_))));
            assert_eq!(notices.verified_notice(cx).unwrap().1.build, 11);
        });
    }

    #[gpui::test]
    fn banner_waits_for_capture_and_hold_and_settings_off_rejects_the_in_flight_check(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        set_pending(dir.path(), json!({"state": "idle"}), "");
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let notifier = FakeNotifier::default(); // Native denial leaves the banner in charge.
        let (daemon, view, notices, _host) = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, dir.path(), cx);
            (daemon, view, notices, host)
        });
        let available = |cx: &gpui::TestAppContext| {
            view.read_with(cx, |view, cx| {
                view.banner_state(cx)
                    .is_some_and(|banner| banner.available.is_some())
            })
        };
        cx.run_until_parked();
        set_recording(&daemon, true, cx);
        publish_offer(&notices, 11, cx);
        assert!(!available(cx));
        notices.update(cx, |notices, cx| {
            notices.set(
                Some(AutoCheck::Failed(CliError::new(
                    "network",
                    "synthetic outage",
                ))),
                cx,
            );
        });
        assert!(!available(cx));
        set_recording(&daemon, false, cx);
        cx.run_until_parked();
        assert!(available(cx));
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);

        let _start = cx.update(|cx| {
            daemon
                .read(cx)
                .request(Call::RecordStart(Default::default()), cx)
        });
        assert!(daemon.read_with(cx, |daemon, _| daemon.record_start_pending()));
        assert!(!available(cx));
        cx.run_until_parked();
        assert!(available(cx));
        // After an in-place rollback an offer may arrive before relaunch.
        view.update(cx, |view, cx| {
            view.restart = Some(Restart::Relaunch);
            let card = view.card_state(cx).unwrap();
            assert!(card.available.is_none());
            assert_eq!(card.restart, Some(Restart::Relaunch));
            view.restart = None;
        });
        notices.update(cx, |notices, cx| {
            notices.hold = Some(UpdateHold::Held { handed_off: true });
            cx.notify();
        });
        assert!(!available(cx));
        notices.update(cx, |notices, cx| {
            notices.hold = None;
            cx.notify();
        });
        assert!(available(cx));

        let at = Utc::now();
        let sequence = notices.update(cx, |notices, cx| notices.begin_check(at, cx));
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        std::fs::write(data.join("config.toml"), "[updates]\nenabled = false\n").unwrap();
        view.update(cx, |view, cx| view.set_enabled(false, cx));
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "settings set --enabled false"), 1);
        assert!(!available(cx));
        notices.update(cx, |notices, cx| {
            notices.finish_check(sequence, at, Some(available_outcome(12)), false, cx);
            assert_eq!(notices.latest(), Some(&AutoCheck::Off));
        });
        cx.run_until_parked();
        assert!(!available(cx));
        assert_eq!(notifier.actions.lock().unwrap().len(), 1);
    }

    #[gpui::test]
    fn download_invalidates_earlier_checks_and_staged_or_installed_builds_hide_notices(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        set_pending(dir.path(), json!({"state": "idle"}), "");
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let notifier = FakeNotifier::default();
        let (view, notices, _host) = cx.update(|cx| {
            ui_state::install(dir.path(), cx);
            let (daemon, view, notices) = test_notice_state(&state, cx);
            let host = attach_notifications(&state, &daemon, &notifier, dir.path(), cx);
            (view, notices, host)
        });
        cx.run_until_parked();
        let at = Utc::now();
        let sequence = notices.update(cx, |notices, cx| notices.begin_check(at, cx));
        view.update(cx, |view, cx| {
            view.finished(Step::Download, Ok(staged(10, 12)), cx)
        });
        notices.update(cx, |notices, cx| {
            notices.finish_check(sequence, at, Some(available_outcome(13)), false, cx);
            assert!(
                notices.latest().is_none(),
                "the old check was invalidated, even for a newer build"
            );
        });
        set_pending(dir.path(), staged(10, 12), "12");
        view.update(cx, |view, cx| view.refresh(cx));
        cx.run_until_parked();
        publish_offer(&notices, 12, cx);
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        assert!(notifier.actions.lock().unwrap().is_empty());

        let installed =
            parse_status(&json!({"update": {"state": "idle"}, "installed": identity(13)}));
        notices.update(cx, |notices, cx| notices.set_update_state(&installed, cx));
        publish_offer(&notices, 13, cx);
        cx.run_until_parked();
        assert!(view.read_with(cx, |view, cx| view.banner_state(cx).is_none()));
        assert!(notifier.actions.lock().unwrap().is_empty());
        assert!(
            ui_state::UiState::load(&dir.path().join("ui-state.json"))
                .update_notices
                .outstanding_offer
                .is_none()
        );
    }

    /// Scripted reply for one update subcommand (`dir/<step>.reply.json`),
    /// consumed by [`fake_update_handler`].
    #[derive(serde::Serialize, serde::Deserialize, Default)]
    struct FakeStepReply {
        #[serde(default)]
        exit: i32,
        #[serde(default)]
        stdout: String,
        #[serde(default)]
        copies: Vec<(std::path::PathBuf, std::path::PathBuf)>,
        #[serde(default)]
        writes: Vec<(std::path::PathBuf, String)>,
    }

    fn init_synthetic_dir(dir: &Path) {
        if !dir.join("status.json").exists() {
            set_pending(dir, json!({"state": "idle"}), "");
        }
    }

    fn step_reply_path(dir: &Path, step: &str) -> std::path::PathBuf {
        dir.join(format!("{step}.reply.json"))
    }

    fn set_step_reply(dir: &Path, step: &str, reply: &FakeStepReply) {
        std::fs::write(
            step_reply_path(dir, step),
            serde_json::to_vec(reply).unwrap(),
        )
        .unwrap();
    }

    fn read_step_reply(dir: &Path, step: &str) -> Option<FakeStepReply> {
        let bytes = std::fs::read(step_reply_path(dir, step)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn clear_step_reply(dir: &Path, step: &str) {
        let _ = std::fs::remove_file(step_reply_path(dir, step));
    }

    fn set_step_json(dir: &Path, step: &str, value: &Value) {
        set_step_reply(
            dir,
            step,
            &FakeStepReply {
                stdout: value.to_string(),
                ..FakeStepReply::default()
            },
        );
    }

    fn set_step_error(dir: &Path, step: &str, code: &str, message: &str) {
        set_step_reply(
            dir,
            step,
            &FakeStepReply {
                exit: 1,
                stdout: json!({"error": {"code": code, "message": message}}).to_string(),
                ..FakeStepReply::default()
            },
        );
    }

    fn set_step_exit(dir: &Path, step: &str, exit: i32) {
        set_step_reply(
            dir,
            step,
            &FakeStepReply {
                exit,
                ..FakeStepReply::default()
            },
        );
    }

    fn run_step_reply(dir: &Path, step: &str) -> std::result::Result<Value, CliError> {
        let Some(reply) = read_step_reply(dir, step) else {
            return Err(CliError::new(
                "exit",
                format!("no synthetic reply configured for {step}"),
            ));
        };
        for (from, to) in &reply.copies {
            std::fs::copy(from, to).map_err(|e| CliError::new("io", e.to_string()))?;
        }
        for (path, content) in &reply.writes {
            std::fs::write(path, content).map_err(|e| CliError::new("io", e.to_string()))?;
        }
        crate::test_support::cli_result_raw(reply.exit, reply.stdout.as_bytes())
    }

    /// An in-process fake `broscribe` backed by `dir`, run through the app's
    /// shared [`CliRunner`] as the view runs it: logs argv to `dir/args.log`,
    /// answers `update status` from `dir/status.reply.json` or `dir/status.json`
    /// (emitting `"status shown"` to stderr on success), answers `update check`,
    /// `confirm`, `download`, and `recover` from `dir/<step>.reply.json`, and
    /// accepts an install or rollback only when the expectation on stdin (saved
    /// in `dir/stdin.json`) names the pending build in `dir/pending`; anything
    /// else is refused with `update_changed`.
    fn fake_update_handler(dir: &Path) -> impl crate::test_support::FakeCliFn {
        init_synthetic_dir(dir);
        let dir = dir.to_path_buf();
        move |req, on_stderr| {
            crate::test_support::append_log_line(&dir.join("args.log"), &req.full_joined());
            let joined = req.joined();
            if joined.contains("update status") {
                let result = if read_step_reply(&dir, "status").is_some() {
                    run_step_reply(&dir, "status")
                } else {
                    let bytes = std::fs::read(dir.join("status.json"))
                        .map_err(|e| CliError::new("io", e.to_string()))?;
                    crate::test_support::cli_result_raw(0, &bytes)
                };
                if result.is_ok() {
                    on_stderr(b"status shown");
                }
                result
            } else if joined.contains("update check") {
                run_step_reply(&dir, "check")
            } else if joined.contains("update confirm") {
                run_step_reply(&dir, "confirm")
            } else if joined.contains("settings set") {
                if read_step_reply(&dir, "settings").is_some() {
                    run_step_reply(&dir, "settings")
                } else {
                    Ok(json!({"revision": 4}))
                }
            } else if joined.contains("update download") {
                run_step_reply(&dir, "download")
            } else if joined.contains("update recover") {
                run_step_reply(&dir, "recover")
            } else if joined.contains("update install --expectation-stdin")
                || joined.contains("update rollback --expectation-stdin")
            {
                let stdin = req.stdin.unwrap_or_default();
                std::fs::write(dir.join("stdin.json"), stdin)
                    .map_err(|e| CliError::new("io", e.to_string()))?;
                let pending = std::fs::read_to_string(dir.join("pending")).unwrap_or_default();
                let pending = pending.trim();
                let matches = serde_json::from_slice::<Value>(stdin)
                    .ok()
                    .is_some_and(|v| {
                        v["to"]["build"]
                            .as_u64()
                            .is_some_and(|build| build.to_string() == pending)
                    });
                if matches {
                    Ok(json!({"state": "awaiting_confirmation", "fence": 4}))
                } else {
                    Err(CliError::answered(
                        "update_changed",
                        "the pending update changed",
                    ))
                }
            } else {
                Err(CliError::answered("internal", "unexpected"))
            }
        }
    }

    fn synthetic_cli(dir: &Path) -> CliRunner {
        crate::test_support::fake_runner(dir.join("library"), fake_update_handler(dir))
    }

    fn state_with_synthetic_cli(
        cx: &mut gpui::TestAppContext,
        dir: &Path,
    ) -> (
        Entity<crate::state::AppState>,
        broscribe_core::Library,
        crate::views::person_picker::fixtures::Synthetic,
    ) {
        crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir,
            fake_update_handler(dir),
        )
    }

    /// Real OS child runner for the process-tree cancellation test.
    #[cfg(unix)]
    fn os_download_cancel_cli(dir: &Path) -> CliRunner {
        let cli = dir.join("synthetic-cancel-cli");
        let script = r#"#!/bin/sh
echo '{"progress":{"step":"download","bytes":1,"total":2}}' >&2
exec sleep 60
"#;
        broscribe_platform::fakes::write_script(&cli, script);
        crate::test_support::runner(cli, dir.join("library"))
    }

    /// How many times the synthetic CLI was asked for `what`.
    fn ran(dir: &Path, what: &str) -> usize {
        std::fs::read_to_string(dir.join("args.log"))
            .unwrap_or_default()
            .matches(what)
            .count()
    }

    /// What the synthetic updater has pending: `update` as `update status`
    /// reports it, and the build an expectation must name.
    fn set_pending(dir: &Path, update: Value, build: &str) {
        let status = json!({
            "settings": { "enabled": update["state"] != "off", "feed_configured": true,
                          "source": "built_in", "channel": "stable",
                          "revision": 3, "trusted_keys": 1, "signer": "TEAMID1234" },
            "update": update,
            "agent": { "running": true, "install": null }, "handed_off": null, "runner": null,
            "installed": identity(10),
        });
        std::fs::write(dir.join("status.json"), status.to_string()).unwrap();
        std::fs::write(dir.join("pending"), build).unwrap();
    }

    fn staged(from: u64, to: u64) -> Value {
        json!({ "state": "staged", "from": identity(from), "to": identity(to), "signer": signer() })
    }

    fn sent_expectation(dir: &Path) -> Expectation {
        serde_json::from_slice(&std::fs::read(dir.join("stdin.json")).unwrap()).unwrap()
    }

    /// Build 11 is confirmed, then another process stages build 12 before
    /// the click: the confirmation carries exactly 11, is refused, the view
    /// reloads and nothing is retried; build 12 installs only after its own
    /// confirmation. `--yes` is never sent.
    #[gpui::test]
    fn a_confirmation_installs_only_the_update_it_named(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        set_pending(dir.path(), staged(10, 11), "11");
        cx.update(gpui::init);
        let window = cx.add_window(|_, cx| UpdateView::new(cli.clone(), cx));
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                this.request_install(cx);
                assert_eq!(this.phase(), &Phase::Confirming);
                assert_eq!(this.pending(), Some(&Pending::Install(exact(10, 11))));
            })
            .unwrap();
        cx.run_until_parked();
        let log = dir.path().join("args.log");
        assert!(
            !std::fs::read_to_string(&log).unwrap().contains("install"),
            "nothing is installed before confirming"
        );

        set_pending(dir.path(), staged(10, 12), "12");
        window
            .update(cx, |this, _, cx| this.confirm_pending(cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(sent_expectation(dir.path()), exact(10, 11));
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.phase(), &Phase::Ready, "no confirmation is reused");
                assert_eq!(this.pending(), None);
                assert_eq!(
                    this.message_in(Locale::EnUs).as_ref(),
                    Some(&(true, refusal_text(&CliError::new("update_changed", ""))))
                );
                assert_eq!(this.restart(), None, "nothing was installed");
                assert_eq!(
                    this.snapshot().map(|s| &s.state),
                    Some(&UpdateState::Staged(exact(10, 12))),
                    "reloaded"
                );
            })
            .unwrap();
        let sent = std::fs::read_to_string(&log).unwrap();
        assert_eq!(sent.matches("update install").count(), 1, "{sent}");

        window
            .update(cx, |this, _, cx| {
                this.request_install(cx);
                this.confirm_pending(cx);
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(sent_expectation(dir.path()), exact(10, 12));
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.restart(), Some(Restart::Relaunch))
            })
            .unwrap();
        assert!(!std::fs::read_to_string(&log).unwrap().contains("--yes"));
    }

    /// The installed update is confirmed for rollback, then kept elsewhere
    /// before the click: the rollback names it, is refused, and the view
    /// shows the updater idle again. `--yes` is never sent.
    #[gpui::test]
    fn a_rollback_confirmation_rolls_back_only_the_update_it_named(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let awaiting = json!({ "state": "awaiting_confirmation", "from": identity(10),
                               "to": identity(11), "signer": signer() });
        set_pending(dir.path(), awaiting, "11");
        cx.update(gpui::init);
        let window = cx.add_window(|_, cx| UpdateView::new(cli.clone(), cx));
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                this.request_rollback(cx);
                assert_eq!(this.phase(), &Phase::Confirming);
                assert_eq!(this.pending(), Some(&Pending::Rollback(exact(10, 11))));
            })
            .unwrap();
        set_pending(dir.path(), json!({ "state": "idle" }), "none");
        window
            .update(cx, |this, _, cx| this.confirm_pending(cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(sent_expectation(dir.path()), exact(10, 11));
        window
            .update(cx, |this, _, _| {
                assert_eq!(
                    this.message_in(Locale::EnUs).as_ref(),
                    Some(&(true, refusal_text(&CliError::new("update_changed", ""))))
                );
                assert_eq!(this.restart(), None);
                assert_eq!(this.pending(), None);
                assert_eq!(this.snapshot().map(|s| &s.state), Some(&UpdateState::Idle));
            })
            .unwrap();
        let sent = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert_eq!(sent.matches("update rollback").count(), 1, "{sent}");
        assert!(!sent.contains("--yes"));
    }

    /// `update status` returns a large valid raw-byte answer: under the
    /// default output limit the view reads it whole and is ready, never left
    /// loading; past the runner's output limit the raw byte cap fails the
    /// reply with an explicit error, still not loading.
    #[gpui::test]
    fn a_large_status_answer_completes_or_fails_as_too_large(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        set_pending(dir.path(), json!({ "state": "idle" }), "none");
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        status["padding"] = json!("x".repeat(1 << 20));
        std::fs::write(path, status.to_string()).unwrap();
        cx.update(gpui::init);

        let window = cx.add_window({
            let cli = cli.clone();
            move |_, cx| UpdateView::new(cli, cx)
        });
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.phase(), &Phase::Ready);
                assert_eq!(this.message_in(Locale::EnUs).as_ref(), None);
                assert_eq!(this.snapshot().unwrap().settings_revision, Some(3));
            })
            .unwrap();

        let mut limited = cli;
        limited.set_output_limit(64 << 10);
        let window = cx.add_window(move |_, cx| UpdateView::new(limited, cx));
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.phase(), &Phase::Ready, "never left loading");
                assert_eq!(this.snapshot(), None);
                let (error, text) = this.message_in(Locale::EnUs).expect("an explicit error");
                assert!(error);
                // Too large is a failure of the tool in words; its code and
                // the byte count stay in the log (WRT-04).
                assert_eq!(
                    text,
                    "Couldn't continue the update. BroScribe's command-line tool stopped \
                     unexpectedly."
                );
            })
            .unwrap();
        assert_eq!(ran(dir.path(), "update status"), 2);
    }

    /// A download floods progress while nothing reads it, among malformed,
    /// non-UTF-8 and over-long stderr lines (dropped by the runner's bounded
    /// line reader): only the newest value and one wake-up wait, the progress
    /// after the bad lines still arrives, and the final answer ends the step.
    #[test]
    fn a_progress_flood_holds_only_the_newest_value_and_bad_stderr_never_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();
        let cli =
            crate::test_support::fake_runner(dir.path().join("library"), move |req, on_stderr| {
                crate::test_support::append_log_line(
                    &dir_path.join("args.log"),
                    &req.full_joined(),
                );
                for i in 0..5000 {
                    let line =
                        format!(r#"{{"progress":{{"step":"download","bytes":{i},"total":5000}}}}"#);
                    on_stderr(line.as_bytes());
                }
                let long = vec![b'x'; crate::jobs::MAX_PROGRESS_LINE + 1];
                on_stderr(&long);
                on_stderr(br#"{"progress":"#);
                on_stderr(b"\xff\xfe not text");
                on_stderr(br#"{"progress":{"step":"download","bytes":5000,"total":5000}}"#);
                Ok(json!({"state": "staged", "size": 5000}))
            });
        let (progress, mut wake) = DownloadProgress::new();
        let cancel = Arc::new(AtomicBool::new(false));

        let answer = run_step(
            &cli,
            Step::Download,
            &Step::Download.args(),
            None,
            &cancel,
            &progress,
        );
        assert_eq!(answer, Ok(json!({ "state": "staged", "size": 5000 })));
        assert_eq!(progress.take(), Some((5000, 5000)), "the newest progress");
        assert_eq!(progress.take(), None);
        progress.close();
        assert_eq!(wake.try_recv().ok(), Some(()), "one pending wake-up");
        assert!(
            matches!(wake.try_recv(), Err(mpsc::TryRecvError::Closed)),
            "and no queue behind it"
        );
        assert_eq!(ran(dir.path(), "update download"), 1);
    }

    /// Cancelling a download stops its contained child mid-step: the step
    /// ends as cancelled at once, not when the child would have finished.
    #[cfg(unix)]
    #[test]
    fn a_cancelled_download_stops_its_child_and_ends_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let cli = os_download_cancel_cli(dir.path());
        let (progress, mut wake) = DownloadProgress::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        let step = std::thread::spawn({
            let (cancel, progress) = (Arc::clone(&cancel), Arc::clone(&progress));
            move || {
                let answer = run_step(
                    &cli,
                    Step::Download,
                    &Step::Download.args(),
                    None,
                    &cancel,
                    &progress,
                );
                progress.close();
                answer
            }
        });
        // The child runs: its first progress arrived.
        assert_eq!(futures::executor::block_on(wake.next()), Some(()));
        assert_eq!(progress.take(), Some((1, 2)));
        cancel.store(true, Ordering::SeqCst);
        let answer = step.join().unwrap();
        assert_eq!(answer.map_err(|e| e.code), Err("cancelled".to_owned()));
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "stopped, not waited for"
        );
    }

    /// Through the view: a check or download cancelled before its child
    /// starts ends as cancelled and runs nothing; a download ends with its
    /// own answer; an install keeps its phase through a cancel and a
    /// re-show, and ends with its own answer, never relabelled cancelled.
    #[gpui::test]
    fn only_checks_and_downloads_cancel_and_every_step_ends_with_its_own_answer(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        set_pending(dir.path(), json!({ "state": "idle" }), "none");
        set_step_json(
            dir.path(),
            "download",
            &json!({"state": "staged", "size": 2}),
        );
        cx.update(gpui::init);
        let window = cx.add_window(|_, cx| UpdateView::new(cli.clone(), cx));
        cx.run_until_parked();

        let starts: [fn(&mut UpdateView, &mut Context<UpdateView>); 2] =
            [UpdateView::check_for_updates, UpdateView::download];
        for start in starts {
            window
                .update(cx, |this, _, cx| {
                    start(this, cx);
                    this.cancel(cx);
                })
                .unwrap();
            cx.run_until_parked();
            window
                .update(cx, |this, _, _| {
                    assert_eq!(this.phase(), &Phase::Ready);
                    assert_eq!(
                        this.message_in(Locale::EnUs).as_ref(),
                        Some(&(true, refusal_text(&CliError::new("cancelled", ""))))
                    );
                })
                .unwrap();
        }
        assert_eq!(ran(dir.path(), "update check"), 0, "nothing started");
        assert_eq!(ran(dir.path(), "update download"), 0, "nothing started");

        window.update(cx, |this, _, cx| this.download(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.phase(), &Phase::Ready);
                assert_eq!(
                    this.message_in(Locale::EnUs).as_ref(),
                    None,
                    "staged: its own answer"
                );
            })
            .unwrap();
        assert_eq!(ran(dir.path(), "update download"), 1);

        set_pending(dir.path(), staged(10, 11), "11");
        window.update(cx, |this, _, cx| this.refresh(cx)).unwrap();
        cx.run_until_parked();
        let reads = ran(dir.path(), "update status");
        window
            .update(cx, |this, _, cx| {
                this.request_install(cx);
                this.confirm_pending(cx);
                // Neither stops nor ends the install.
                this.cancel(cx);
                this.refresh(cx);
                assert_eq!(this.phase(), &Phase::Running(Step::Install));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.phase(), &Phase::Ready);
                assert_eq!(this.restart(), Some(Restart::Relaunch));
                let (error, text) = this.message_in(Locale::EnUs).expect("the install's answer");
                assert!(!error && text.contains("is installed"), "{text}");
            })
            .unwrap();
        assert_eq!(sent_expectation(dir.path()), exact(10, 11));
        assert_eq!(ran(dir.path(), "update install"), 1);
        assert_eq!(
            ran(dir.path(), "update status"),
            reads + 1,
            "read again only once the install answered"
        );
    }

    /// What assistive technology gets for `element`: its ID, role, name
    /// ([`crate::ui::a11y_name`]) and description; `None` when it gets no
    /// node (no ID or no role).
    fn a11y_node<E: gpui::Element>(element: &E) -> Option<A11yNode> {
        let (id, role, name) = crate::ui::a11y_name(element)?;
        Some((id, role, name, crate::ui::a11y_description(element)))
    }

    type A11yNode = (String, Role, String, String);

    /// Every node the view shows, through the node writer.
    fn nodes(this: &UpdateView, cx: &Context<UpdateView>) -> Vec<A11yNode> {
        let nodes: Vec<A11yNode> = this
            .parts(cx)
            .iter()
            .filter_map(|part| match part {
                Part::Node(node) => Some(a11y_node(node).expect("every node is identified")),
                Part::Control(_) => None,
            })
            .collect();
        let ids: std::collections::BTreeSet<&str> =
            nodes.iter().map(|(id, ..)| id.as_str()).collect();
        assert_eq!(ids.len(), nodes.len(), "IDs are unique: {nodes:?}");
        assert!(
            nodes
                .iter()
                .all(|(_, _, label, _)| !label.trim().is_empty())
        );
        nodes
    }

    fn find<'a>(nodes: &'a [A11yNode], id: &str) -> &'a A11yNode {
        nodes
            .iter()
            .find(|(i, ..)| i == id)
            .unwrap_or_else(|| panic!("no {id} in {nodes:?}"))
    }

    /// The install and rollback confirmations carry their whole disclosure
    /// (both builds, both targets, the signer) to assistive technology, and
    /// every status, progress, refusal and state line carries its words.
    #[gpui::test]
    fn update_disclosures_statuses_and_refusals_reach_assistive_technology(
        cx: &mut gpui::TestAppContext,
    ) {
        let on = |build: u64, target: &str| {
            json!({ "product": "BroScribe", "app_id": "org.broscribe.BroScribe",
                    "version": "1.2.0", "build": build, "target": target })
        };
        let x86 = "x86_64-apple-darwin";
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let staged_on = |to: u64| {
            json!({ "state": "staged", "from": identity(10), "to": on(to, x86),
                    "signer": signer() })
        };
        set_pending(dir.path(), staged_on(11), "11");
        cx.update(gpui::init);
        let window = cx.add_window(|_, cx| UpdateView::new(cli.clone(), cx));
        window
            .update(cx, |this, _, cx| {
                let (_, role, label, _) = find(&nodes(this, cx), "updates-status").clone();
                assert_eq!(
                    (role, label.as_str()),
                    (Role::Status, "Reading the update state…")
                );
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                let shown = nodes(this, cx);
                let (_, role, title, _) = find(&shown, "updates-title");
                assert_eq!((*role, title.as_str()), (Role::Heading, "Updates"));
                let (_, role, state, _) = find(&shown, "updates-state");
                assert_eq!(*role, Role::Label);
                assert_eq!(
                    state,
                    "BroScribe 1.2.0 (build 11) is downloaded and verified."
                );

                this.request_install(cx);
                let spec = replacement_spec_in(i18n::locale(cx), this.pending().unwrap());
                assert_eq!(
                    spec.title.1.as_ref(),
                    "Install BroScribe 1.2.0 (build 11) for Intel Macs?"
                );
                assert!(
                    spec.warning
                        .unwrap()
                        .1
                        .starts_with("BroScribe and BroScribe Agent restart.")
                );
                assert!(
                    spec.changes[0]
                        .1
                        .contains("for Apple silicon. Signed by TEAMID1234.")
                );
            })
            .unwrap();

        // Another process stages build 12 before the click: the refusal is
        // an Alert carrying its words, and the reloaded state names 12.
        set_pending(dir.path(), staged_on(12), "12");
        window
            .update(cx, |this, _, cx| {
                this.confirm_pending(cx);
                let shown = nodes(this, cx);
                let (_, role, running, _) = find(&shown, "updates-status");
                assert_eq!(
                    (*role, running.as_str()),
                    (Role::Status, i18n::t(Step::Install.running_key(), cx))
                );
                assert!(shown.iter().all(|(id, ..)| id != "updates-confirm"));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                let shown = nodes(this, cx);
                let (_, role, refusal, _) = find(&shown, "updates-message");
                assert_eq!(*role, Role::Alert);
                assert_eq!(refusal, &refusal_text(&CliError::new("update_changed", "")));
                let (_, _, state, _) = find(&shown, "updates-state");
                assert!(state.contains("(build 12)"), "{state}");
            })
            .unwrap();

        let awaiting = json!({ "state": "awaiting_confirmation", "from": identity(10),
                               "to": on(11, x86), "signer": signer() });
        set_pending(dir.path(), awaiting, "11");
        window.update(cx, |this, _, cx| this.refresh(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                this.request_rollback(cx);
                let spec = replacement_spec_in(i18n::locale(cx), this.pending().unwrap());
                assert_eq!(
                    spec.title.1.as_ref(),
                    "Roll back to BroScribe 1.2.0 (build 10) for Apple silicon?"
                );
                assert!(spec.warning.unwrap().1.contains("BroScribe Agent restarts"));
                this.cancel_pending(cx);

                // How a running download reads.
                this.enter(Phase::Downloading {
                    bytes: 512,
                    total: 1024,
                });
                let shown = nodes(this, cx);
                let (_, role, status, _) = find(&shown, "updates-status");
                assert_eq!(
                    (*role, status.as_str()),
                    (Role::Status, "Downloading · 50%")
                );
                for (locale, words) in [
                    (Locale::PtBr, "Baixando · 50%"),
                    (Locale::FrFr, "Téléchargement · 50\u{00a0}%"),
                ] {
                    i18n::apply_locale(locale, cx);
                    assert_eq!(find(&nodes(this, cx), "updates-status").2, words);
                }
                i18n::apply_locale(Locale::EnUs, cx);
                this.enter(Phase::Ready);
            })
            .unwrap();

        let unavailable = json!({ "state": "unavailable", "code": "update_location_unsupported",
                                  "message": "read-only volume" });
        set_pending(dir.path(), unavailable, "none");
        window.update(cx, |this, _, cx| this.refresh(cx)).unwrap();
        cx.run_until_parked();
        window
            .update(cx, |this, _, cx| {
                let (_, role, state, _) = find(&nodes(this, cx), "updates-state").clone();
                assert_eq!(role, Role::Alert);
                assert_eq!(
                    state,
                    refusal_text(&CliError::new("update_location_unsupported", ""))
                );
            })
            .unwrap();
    }

    /// The runner gave up before replacing anything (a failed hand-off):
    /// the build stays staged and the agent still holds the step's durable
    /// admission. While a hand-off is still active nothing but the runner
    /// acts. Once it is gone, Install cannot take an admission and is not
    /// offered; the visible Finish recovery runs `update recover`, which
    /// (like the real CLI) removes the download and releases the admission
    /// after the unchanged build is proven, and the state read after it is
    /// idle with recording free. No install is ever sent.
    #[gpui::test]
    fn a_held_staged_update_offers_finish_recovery_instead_of_install(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        set_pending(dir.path(), staged(10, 11), "11");
        let status_path = dir.path().join("status.json");
        let mut held: Value =
            serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();
        held["agent"]["install"] = json!({ "fence": 4, "durable": true });
        held["runner"] = json!({
            "schema": 1, "fence": 4, "finished_at": "2026-11-17T00:00:00Z",
            "outcome": { "state": "failed", "code": "update_runner_timeout",
                         "message": "gave up waiting for BroScribe to quit; nothing was replaced" },
        });
        let mut handing_off = held.clone();
        handing_off["handed_off"] = json!({ "kind": "install" });
        std::fs::write(&status_path, handing_off.to_string()).unwrap();
        // What `update status` reads once recovery discarded the stage and
        // released the admission.
        let mut recovered = held.clone();
        recovered["update"] = json!({ "state": "idle" });
        recovered["agent"]["install"] = Value::Null;
        recovered["runner"] = Value::Null;
        std::fs::write(dir.path().join("recovered.json"), recovered.to_string()).unwrap();
        set_step_reply(
            dir.path(),
            "recover",
            &FakeStepReply {
                stdout: json!({"state": "discarded_staged", "admission": {"released": 4}})
                    .to_string(),
                copies: vec![(
                    dir.path().join("recovered.json"),
                    dir.path().join("status.json"),
                )],
                ..FakeStepReply::default()
            },
        );
        cx.update(gpui::init);
        let (view, cx) = cx.add_window_view(move |_, cx| UpdateView::new(cli, cx));
        cx.run_until_parked();
        cx.simulate_resize(gpui::size(gpui::px(900.), gpui::px(1400.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        // An active hand-off is never bypassed.
        assert!(cx.debug_bounds("updates-release").is_none());
        view.update(cx, |this, cx| {
            let snapshot = this.snapshot().expect("the state was read");
            assert!(snapshot.admission_held && snapshot.handed_off);
            assert!(nodes(this, cx).iter().all(|(id, ..)| id != "updates-held"));
        });

        std::fs::write(&status_path, held.to_string()).unwrap();
        view.update(cx, |this, cx| this.refresh(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |this, cx| {
            let snapshot = this.snapshot().expect("the state was read");
            assert_eq!(snapshot.state, UpdateState::Staged(exact(10, 11)));
            assert!(snapshot.admission_held && !snapshot.handed_off);
            let shown = nodes(this, cx);
            assert_eq!(
                UpdateHold::of(snapshot),
                Some(UpdateHold::Held { handed_off: false })
            );
            let (_, _, runner, _) = find(&shown, "updates-runner");
            assert!(runner.starts_with("The update did not finish"), "{runner}");
        });
        let install = cx
            .debug_bounds("updates-install")
            .expect("Install is shown");
        cx.simulate_click(install.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        view.update(cx, |this, cx| {
            // Also asked directly: no confirmation while the hold stands.
            this.request_install(cx);
            assert_eq!(this.phase(), &Phase::Ready);
            assert_eq!(this.pending(), None);
        });

        cx.update(|window, cx| window.draw(cx).clear(cx));
        let finish = cx
            .debug_bounds("updates-release")
            .expect("Finish recovery is shown");
        cx.simulate_click(finish.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
        view.update(cx, |this, cx| {
            assert_eq!(this.phase(), &Phase::Ready);
            assert_eq!(
                this.message_in(Locale::EnUs).as_ref(),
                Some(&(false, "Recovery finished.".to_owned()))
            );
            let snapshot = this.snapshot().expect("read again after recovering");
            assert_eq!(snapshot.state, UpdateState::Idle);
            assert!(!snapshot.admission_held, "the admission was released");
            assert_eq!(snapshot.runner, None);
            assert!(nodes(this, cx).iter().all(|(id, ..)| id != "updates-held"));
        });
        assert!(cx.debug_bounds("updates-release").is_none());
        assert_eq!(ran(dir.path(), "update recover"), 1);
        assert_eq!(ran(dir.path(), "update install"), 0, "no install was sent");
        assert_eq!(ran(dir.path(), "update discard"), 0);
    }
    #[gpui::test]
    fn finish_recovery_explains_a_hold_left_by_a_stopped_agent(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let path = dir.path().join("status.json");
        let mut status: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        status["agent"]["install"] = json!({"fence": 4, "durable": true});
        std::fs::write(&path, status.to_string()).unwrap();
        let mut offline = status.clone();
        offline["agent"]["running"] = json!(false);
        std::fs::write(dir.path().join("offline.json"), offline.to_string()).unwrap();
        set_step_reply(
            dir.path(),
            "recover",
            &FakeStepReply {
                stdout: json!({"state": "clean", "admission": {"agent": "not_running"}})
                    .to_string(),
                copies: vec![(
                    dir.path().join("offline.json"),
                    dir.path().join("status.json"),
                )],
                ..FakeStepReply::default()
            },
        );
        let view = cx.update(|cx| UpdateView::shared(&state, cx));
        cx.run_until_parked();

        view.update(cx, |view, cx| view.recover(cx));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.phase(), &Phase::Ready);
            let (error, message) = view.message_in(Locale::EnUs).unwrap();
            assert!(error);
            assert_eq!(message, "Start BroScribe Agent to finish recovery.");
            assert_eq!(
                view.message_in(Locale::PtBr),
                Some((
                    true,
                    "Inicie o BroScribe Agent para concluir a recuperação.".into()
                ))
            );
            assert!(view.snapshot().unwrap().admission_held);
            assert!(view.notices.read(cx).holding());
        });
        assert_eq!(ran(dir.path(), "update recover"), 1);

        std::fs::write(&path, status.to_string()).unwrap();
        cx.update(|cx| {
            i18n::apply_locale(Locale::FrFr, cx);
            admission_changed(true, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.snapshot().unwrap().agent_running, Some(true));
            assert_eq!(view.message_in(Locale::EnUs).as_ref(), None);
            let banner = view.banner_state(cx).unwrap();
            assert_eq!(banner.hold, Some(UpdateHold::Held { handed_off: false }));
            assert!(banner.enabled);
            assert_eq!(banner.message, None);
        });

        cx.update(gpui::init);
        let cx = render_updates(&view, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let finish = cx
            .debug_bounds("updates-release")
            .expect("Finish recovery is still shown");
        status["agent"]["install"] = Value::Null;
        std::fs::write(dir.path().join("recovered.json"), status.to_string()).unwrap();
        set_step_reply(
            dir.path(),
            "recover",
            &FakeStepReply {
                stdout: json!({"state": "clean", "admission": {"released": 4}}).to_string(),
                copies: vec![(
                    dir.path().join("recovered.json"),
                    dir.path().join("status.json"),
                )],
                ..FakeStepReply::default()
            },
        );
        cx.simulate_click(finish.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update recover"), 2);
    }

    fn modal_window(
        cx: &mut gpui::TestAppContext,
        cli: CliRunner,
    ) -> (Entity<UpdateView>, &mut gpui::VisualTestContext) {
        cx.update(gpui::init);
        let mut view = None;
        let (_, cx) = cx.add_window_view(|window, cx| {
            let updates = cx.new(|cx| UpdateView::new(cli, cx));
            view = Some(updates.clone());
            gpui::component::Root::new(updates, window, cx)
        });
        cx.run_until_parked();
        cx.simulate_resize(gpui::size(gpui::px(770.), gpui::px(960.)));
        (view.unwrap(), cx)
    }

    #[gpui::test]
    fn update_controls_and_hold_relabel_at_largest_without_another_status_read(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        set_pending(
            dir.path(),
            json!({"state":"awaiting_confirmation", "from":identity(10000), "to":identity(10001), "signer":signer()}),
            "10001",
        );
        let (view, cx) = modal_window(cx, cli);
        // The pane is normally inside the Settings scroller. Give its rows
        // room vertically and constrain the width at the largest text size.
        let width = gpui::px(880.);
        cx.simulate_resize(gpui::size(width, gpui::px(2400.)));
        let reads = ran(dir.path(), "update status");
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            let tree = cx.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                crate::ui::apply_reading_size(broscribe_core::config::ReadingSize::Largest, cx);
                window.set_rem_size(cx.theme().font_size);
                crate::ui::a11y_tree::draw_and_read(window, cx)
            });
            let label = i18n::t_in(locale, Key::UpdateAutoLabel);
            assert_eq!(tree.read(tree.find("updates-auto")), ("Switch", label));
            assert_eq!(tree.nodes[tree.find("updates-auto-label")].name, label);
            assert!(
                tree.nodes[tree.find("updates-auto-state")]
                    .name
                    .starts_with(label)
            );
            tree.assert_button_label(
                "updates-check",
                i18n::t_menu_in(locale, MenuKey::MenuUpdateCheck, false),
            );
            tree.assert_button_label("updates-keep", i18n::t_in(locale, Key::UpdateActionKeep));
            tree.assert_button_label(
                "updates-rollback",
                i18n::t_in(locale, Key::UpdateActionRollback),
            );
            assert_eq!(
                tree.nodes[tree.find("updates-hold")].name,
                i18n::fmt_in(locale, Key::UpdateHoldWaiting, &[("version", "1.2.0")]),
            );
            for selector in [
                "updates-check",
                "updates-auto",
                "updates-channel",
                "updates-keep",
                "updates-rollback",
            ] {
                let bounds = cx.debug_bounds(selector).unwrap();
                assert!(
                    bounds.left() >= gpui::px(0.) && bounds.right() <= width,
                    "{locale:?} {selector} {bounds:?}"
                );
            }
            assert!(view.read_with(cx, |view, cx| view.notices.read(cx).holding()));
        }
        assert_eq!(ran(dir.path(), "update status"), reads);
        assert_eq!(ran(dir.path(), "update confirm"), 0);
        assert_eq!(ran(dir.path(), "update rollback"), 0);
    }

    #[gpui::test]
    fn update_facts_automatic_switch_and_admin_command_are_actionable(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::ui::a11y_tree::draw_and_read;

        let dir = tempfile::tempdir().unwrap();
        cx.update(|cx| ui_state::install(dir.path(), cx));
        let cli = synthetic_cli(dir.path());
        let status = dir.path().join("status.json");
        let (view, cx) = modal_window(cx, cli);
        let tree = cx.update(draw_and_read);
        assert_eq!(
            tree.nodes[tree.find("updates-version")].name,
            "Version: BroScribe 1.2.0 (build 10)"
        );
        assert_eq!(
            tree.nodes[tree.find("updates-last-checked")].name,
            "Last checked: Not checked yet"
        );
        assert_eq!(tree.nodes[tree.find("updates-auto")].role, "Switch");
        let pos = cx.debug_bounds("updates-auto").unwrap().center();
        cx.simulate_click(pos, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(
            ran(
                dir.path(),
                "settings set --enabled false --expect-revision 3"
            ),
            1
        );

        let result = json!({"state": "available", "version": "1.3.0", "build": 11,
            "target": "aarch64-apple-darwin", "size": 1024, "installed": identity(10),
            "release_notes": "Synthetic change in this release."});
        set_step_json(dir.path(), "check", &result);
        let pos = cx.debug_bounds("updates-check").unwrap().center();
        cx.simulate_click(pos, gpui::Modifiers::none());
        cx.run_until_parked();
        let tree = cx.update(draw_and_read);
        let checked_at = view.read_with(cx, |this, cx| this.notices.read(cx).checked_at.unwrap());
        let saved_attempt = || {
            ui_state::UiState::load(&dir.path().join("ui-state.json"))
                .update_notices
                .last_attempt
                .unwrap()
        };
        assert_eq!(saved_attempt().at, checked_at.to_utc());
        assert!(!saved_attempt().failed);
        assert_eq!(
            tree.nodes[tree.find("updates-last-checked")].name,
            format!(
                "Last checked: {}",
                crate::ui::format::local_date_time_in(Locale::EnUs, &checked_at)
            )
        );
        assert_eq!(
            tree.nodes[tree.find("updates-release-notes")].name,
            "Synthetic change in this release."
        );
        for locale in [Locale::PtBr, Locale::FrFr] {
            let tree = cx.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                draw_and_read(window, cx)
            });
            let checked = &tree.nodes[tree.find("updates-last-checked")].name;
            assert!(checked.starts_with(i18n::t_in(locale, Key::UpdateLastChecked)));
            assert!(checked.ends_with(&crate::ui::format::local_date_time_in(locale, &checked_at)));
            assert_eq!(
                tree.nodes[tree.find("updates-release-notes")].name,
                "Synthetic change in this release."
            );
            assert_eq!(saved_attempt().at, checked_at.to_utc());
        }

        set_step_error(dir.path(), "check", "network", "synthetic outage");
        view.update(cx, |this, cx| this.check_for_updates(cx));
        cx.run_until_parked();
        assert!(saved_attempt().failed);
        let tree = cx.update(draw_and_read);
        assert_eq!(tree.nodes[tree.find("updates-last-check")].role, "Alert");
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            let tree = cx.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                draw_and_read(window, cx)
            });
            let alert = &tree.nodes[tree.find("updates-last-check")];
            assert_eq!(alert.role, "Alert");
            assert!(
                alert
                    .name
                    .starts_with(i18n::t_in(locale, Key::FeedbackSettingsUpdateCheck))
            );
        }
        assert_eq!(ran(dir.path(), "update check"), 2);

        std::fs::write(&status, json!({"update": {"state": "off"}}).to_string()).unwrap();
        view.update(cx, |this, cx| this.refresh(cx));
        cx.run_until_parked();
        let tree = cx.update(draw_and_read);
        assert!(
            tree.nodes[tree.find("updates-not-configured")]
                .name
                .contains("can't check for new versions")
        );
        assert!(
            tree.nodes
                .iter()
                .all(|node| !node.name.contains(ADMIN_COMMAND))
        );
        let pos = cx.debug_bounds("updates-admin").unwrap().center();
        cx.simulate_click(pos, gpui::Modifiers::none());
        cx.update(draw_and_read);
        let pos = cx.debug_bounds("updates-admin-copy").unwrap().center();
        cx.simulate_click(pos, gpui::Modifiers::none());
        assert_eq!(
            cx.read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some(ADMIN_COMMAND)
        );
        let tree = cx.update(|window, cx| {
            i18n::apply_locale(Locale::PtBr, cx);
            draw_and_read(window, cx)
        });
        assert_eq!(
            tree.nodes[tree.find("updates-admin-command")].name,
            ADMIN_COMMAND
        );
        assert_eq!(
            tree.nodes[tree.find("updates-admin-copied")].name,
            i18n::t_in(Locale::PtBr, Key::TemplatesCopied)
        );
    }

    #[gpui::test]
    fn install_and_rollback_are_modal_and_cancel_restores_focus(cx: &mut gpui::TestAppContext) {
        use crate::ui::a11y_tree::draw_and_read;

        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        set_pending(dir.path(), staged(10, 11), "11");
        let (view, cx) = modal_window(cx, cli);
        for (button, title) in [
            (
                "updates-install",
                "Install BroScribe 1.2.0 (build 11) for Apple silicon?",
            ),
            (
                "updates-rollback",
                "Roll back to BroScribe 1.2.0 (build 10) for Apple silicon?",
            ),
        ] {
            cx.update(draw_and_read);
            let bounds = cx.debug_bounds(button).unwrap();
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            let tree = cx.update(draw_and_read);
            let dialog = tree
                .nodes
                .iter()
                .find(|node| node.role == "AlertDialog")
                .unwrap();
            assert_eq!(dialog.name, title);
            assert!(tree.nodes[tree.find("updates-restart-warning")].role == "Alert");
            assert!(tree.find("updates-restart-warning") < tree.find("updates-replacement"));
            let pending = view.read_with(cx, |view, _| view.pending().unwrap().clone());
            for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
                let tree = cx.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    draw_and_read(window, cx)
                });
                let spec = replacement_spec_in(locale, &pending);
                let dialog = tree
                    .nodes
                    .iter()
                    .find(|node| node.role == "AlertDialog")
                    .unwrap();
                assert_eq!(dialog.name, spec.title.1.as_ref());
                assert!(dialog.description.contains("TEAMID1234"));
                assert!(dialog.description.contains(spec.changes[0].1.as_ref()));
                tree.assert_button_label("updates-yes", &spec.action.1);
                tree.assert_button_label("updates-no", i18n::t_in(locale, Key::CommonCancel));
                view.read_with(cx, |view, _| assert_eq!(view.pending(), Some(&pending)));
            }
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert_eq!(ran(dir.path(), "update install"), 0);
            assert_eq!(ran(dir.path(), "update rollback"), 0);
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            cx.update(|window, cx| {
                let expected = view.read(cx);
                let expected = if button == "updates-install" {
                    &expected.install_focus
                } else {
                    &expected.rollback_focus
                };
                assert!(expected.is_focused(window));
            });
            set_pending(
                dir.path(),
                json!({"state":"awaiting_confirmation", "from":identity(10), "to":identity(11), "signer":signer()}),
                "11",
            );
            view.update(cx, |this, cx| this.refresh(cx));
            cx.run_until_parked();
        }
    }

    #[gpui::test]
    fn all_update_holds_reach_the_shell_and_keep_releases_the_shared_step(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::ui::a11y_tree::draw_and_read;

        struct BannerHost(Entity<UpdateView>);
        impl Render for BannerHost {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                UpdateBanner(self.0.clone())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let cli = synthetic_cli(dir.path());
        let install = json!({"fence": 4, "durable": true});
        let status_path = dir.path().join("status.json");
        let status = |update: Value, install: Value| {
            json!({
            "update": update, "agent": {"install": install, "running": true}, "installed": identity(11)
        }).to_string()
        };
        let waiting = json!({"state":"awaiting_confirmation", "from":identity(10), "to":identity(11), "signer":signer()});
        let interrupted = json!({"state":"interrupted", "from":identity(10), "to":identity(11)});
        std::fs::write(&status_path, status(interrupted.clone(), install.clone())).unwrap();
        cx.update(gpui::init);
        let view = cx.new(|cx| UpdateView::new(cli, cx));
        let observe = view.clone();
        let (_, cx) = cx.add_window_view(move |_, cx| {
            cx.observe(&observe, |_, _, cx| cx.notify()).detach();
            BannerHost(observe)
        });
        cx.simulate_resize(gpui::size(gpui::px(770.), gpui::px(420.)));
        cx.run_until_parked();

        for (state, expected) in [
            (interrupted, "An update didn't finish."),
            (json!({"state":"idle"}), "An update step didn't finish"),
            (waiting, "BroScribe 1.2.0 is installed."),
        ] {
            std::fs::write(&status_path, status(state, install.clone())).unwrap();
            view.update(cx, |this, cx| this.refresh(cx));
            cx.run_until_parked();
            let tree = cx.update(draw_and_read);
            let banner = &tree.nodes[tree.find("main-update-hold")];
            assert_eq!(banner.role, "Status");
            assert!(banner.name.starts_with(expected), "{}", banner.name);
            assert!(cx.update(|_, cx| crate::menu::update_waiting(cx)));
            assert_ne!(
                cx.update(|_, cx| UpdateNotices::current(cx).unwrap().menu_state(false)),
                crate::menu::UpdateMenu::Check
            );
        }
        std::fs::write(
            dir.path().join("ready.json"),
            status(json!({"state":"idle"}), Value::Null),
        )
        .unwrap();
        set_step_reply(
            dir.path(),
            "confirm",
            &FakeStepReply {
                stdout: json!({"state": "confirmed"}).to_string(),
                copies: vec![(
                    dir.path().join("ready.json"),
                    dir.path().join("status.json"),
                )],
                ..FakeStepReply::default()
            },
        );
        // An in-place install updates the on-disk CLI before the old UI restarts.
        view.update(cx, |this, cx| {
            this.restart = Some(Restart::Relaunch);
            this.keep(cx);
            assert!(this.visible_hold(cx).is_none());
            assert!(this.card_state(cx).unwrap().hold.is_none());
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(draw_and_read);
        assert!(cx.debug_bounds("updates-keep").is_none());
        assert_eq!(ran(dir.path(), "update confirm"), 0);
        view.update(cx, |this, cx| {
            this.restart = None;
            cx.notify();
        });
        cx.run_until_parked();
        cx.update(draw_and_read);
        let keep = cx.debug_bounds("updates-keep").unwrap();
        cx.simulate_click(keep.center(), gpui::Modifiers::none());
        view.update(cx, |this, cx| this.keep(cx));
        cx.run_until_parked();
        let tree = cx.update(draw_and_read);
        assert_eq!(
            tree.nodes[tree.find("main-update-message")].name,
            "BroScribe 1.2.0 is kept. Recording is available again."
        );
        assert!(!cx.update(|_, cx| crate::menu::update_waiting(cx)));
        assert_eq!(ran(dir.path(), "update confirm"), 1);
        for (locale, expected) in [
            (Locale::PtBr, "O BroScribe 1.2.0 foi mantido."),
            (Locale::FrFr, "BroScribe 1.2.0 est conservé."),
            (Locale::EnUs, "BroScribe 1.2.0 is kept."),
        ] {
            let tree = cx.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                draw_and_read(window, cx)
            });
            assert!(
                tree.nodes[tree.find("main-update-message")]
                    .name
                    .starts_with(expected)
            );
            tree.assert_button_label(
                "main-update-dismiss",
                i18n::t_in(locale, Key::CommonDismiss),
            );
        }
        assert_eq!(ran(dir.path(), "update confirm"), 1);

        // The confirmation does not stay forever: Dismiss closes it.
        let dismiss = cx.debug_bounds("main-update-dismiss").unwrap();
        cx.simulate_click(dismiss.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let tree = cx.update(draw_and_read);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|node| node.name.contains("is kept. Recording is available again."))
        );
        assert!(cx.debug_bounds("main-update-dismiss").is_none());
        assert!(view.read_with(cx, |this, cx| this.banner_state(cx).is_none()));
    }

    #[gpui::test]
    fn channel_selector_switches_between_stable_and_nightly(cx: &mut gpui::TestAppContext) {
        // Missing `source` (legacy CLI reply) or `source: "overridden"` fails closed for built_in_source.
        let legacy = parse_status(&json!({
            "settings": { "enabled": true, "feed_configured": true, "channel": "stable", "trusted_keys": 1 },
            "update": { "state": "idle" },
            "agent": { "running": true, "install": null }
        }));
        assert!(!legacy.built_in_source);
        let overridden = parse_status(&json!({
            "settings": { "enabled": true, "feed_configured": true, "source": "overridden", "channel": "stable", "trusted_keys": 1 },
            "update": { "state": "idle" },
            "agent": { "running": true, "install": null }
        }));
        assert!(!overridden.built_in_source);

        assert_eq!(
            Step::ChannelSet {
                channel: UpdateChannel::Nightly,
                expect_revision: 7,
            }
            .args(),
            [
                "update",
                "settings",
                "set",
                "--channel",
                "nightly",
                "--expect-revision",
                "7"
            ]
        );

        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let status_path = dir.path().join("status.json");
        let mut nightly_status: Value =
            serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();
        nightly_status["settings"]["channel"] = json!("nightly");
        nightly_status["settings"]["revision"] = json!(2);
        std::fs::write(dir.path().join("nightly.json"), nightly_status.to_string()).unwrap();
        set_step_reply(
            dir.path(),
            "settings",
            &FakeStepReply {
                stdout: json!({"revision": 2, "updates": {"channel": "nightly"}}).to_string(),
                copies: vec![(dir.path().join("nightly.json"), status_path.clone())],
                ..FakeStepReply::default()
            },
        );

        let view = cx.update(|cx| UpdateView::shared(&state, cx));
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            let snapshot = this.snapshot().unwrap();
            assert_eq!(snapshot.channel, "stable");
            assert!(snapshot.built_in_source);
        });

        view.update(cx, |this, cx| {
            this.set_channel(UpdateChannel::Nightly, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |this, _| {
            assert_eq!(this.phase(), &Phase::Ready);
            assert_eq!(
                this.message_in(Locale::EnUs).as_ref(),
                Some(&(false, "Release channel saved.".to_owned()))
            );
            let snapshot = this.snapshot().unwrap();
            assert_eq!(snapshot.channel, "nightly");
            assert!(snapshot.built_in_source);
        });
        assert_eq!(ran(dir.path(), "update settings set"), 1);
    }

    #[gpui::test]
    fn automatic_check_poll_preserves_effective_retired_model_migration(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        Config::update(&data, |config| {
            config.profile.speaker_embedding = "nemo-titanet-small".into();
            Ok(())
        })
        .unwrap();
        let effective = Config::load_effective(&data).unwrap().0;
        assert_eq!(effective.profile.speaker_embedding, "nemo-titanet-large");
        state.update(cx, |state, cx| state.set_config(effective, cx));

        // Another writer advances the config on disk while keeping the retired ID.
        Config::update(&data, |config| {
            config.updates.enabled = false;
            config.updates.channel = "preview".into();
            Ok(())
        })
        .unwrap();
        assert_eq!(
            Config::load(&data).unwrap().profile.speaker_embedding,
            "nemo-titanet-small"
        );

        let _checks = cx.update(|cx| {
            ui_state::install(&data, cx);
            start_automatic_checks(&state, cx)
        });
        cx.executor().advance_clock(FIRST_CHECK_DELAY);
        cx.run_until_parked();

        state.read_with(cx, |state, _| {
            assert_eq!(state.config().revision(), 2);
            assert_eq!(state.config().updates.channel, "preview");
            assert_eq!(
                state.config().profile.speaker_embedding,
                "nemo-titanet-large"
            );
        });
        assert_eq!(
            Config::load(&data).unwrap().profile.speaker_embedding,
            "nemo-titanet-small"
        );
    }

    #[gpui::test]
    fn menu_check_runs_again_after_prior_up_to_date_message(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        set_step_reply(
            dir.path(),
            "check",
            &FakeStepReply {
                stdout: json!({
                    "state": "up_to_date",
                    "installed": { "version": "0.6.0", "build": 60, "target": "aarch64-apple-darwin" }
                })
                .to_string(),
                ..FakeStepReply::default()
            },
        );
        let view = cx.update(|cx| UpdateView::shared(&state, cx));
        cx.run_until_parked();

        // First manual check leaves StepMessage::UpToDate in self.message.
        view.update(cx, |this, cx| this.check_for_updates(cx));
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 1);
        view.read_with(cx, |this, _| {
            assert!(this.message.is_some());
        });

        // Reopening Updates from the menu calls refresh() (Phase::Loading) then check_from_menu().
        view.update(cx, |this, cx| {
            this.refresh(cx);
            assert_eq!(this.phase(), &Phase::Loading);
            this.check_from_menu(cx);
        });
        cx.run_until_parked();
        assert_eq!(
            ran(dir.path(), "update check"),
            2,
            "second menu check must run even when an earlier UpToDate message is shown"
        );

        // If a recovery hold is active in local status, menu check stays blocked without clearing the hold.
        let status_path = dir.path().join("status.json");
        let mut held_status: Value =
            serde_json::from_slice(&std::fs::read(&status_path).unwrap()).unwrap();
        held_status["agent"]["install"] = json!({ "durable": true });
        std::fs::write(&status_path, held_status.to_string()).unwrap();
        view.update(cx, |this, cx| {
            this.refresh(cx);
            this.check_from_menu(cx);
        });
        cx.run_until_parked();
        assert_eq!(ran(dir.path(), "update check"), 2);
        view.read_with(cx, |this, cx| {
            assert!(this.notices.read(cx).holding());
        });
    }

    #[gpui::test]
    fn updates_restart_and_quit_buttons_are_guarded_while_recording(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, _) = state_with_synthetic_cli(cx, dir.path());
        let transport = crate::test_support::FakeTransport::with_handler(|_| Ok(json!({})));
        let daemon = cx.update(|cx| crate::daemon::DaemonClient::detached(transport, cx));
        state.update(cx, |s, cx| s.attach_daemon(daemon.clone(), cx));

        let view = cx.update(|cx| UpdateView::shared(&state, cx));
        cx.run_until_parked();
        let restarts = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = restarts.clone();
        let _watch = cx.update(|cx| cx.on_app_restart(move |_| seen.set(seen.get() + 1)));
        let quits = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen_quits = quits.clone();
        view.update(cx, |this, _| {
            this.on_quit_for_test = Some(std::rc::Rc::new(move || {
                seen_quits.set(seen_quits.get() + 1);
            }));
        });

        // Start a recording and test both Restart::Relaunch and Restart::QuitForRunner.
        daemon.update(cx, |d, cx| {
            d.panel.recording = Some(
                serde_json::from_value(json!({
                    "session_id": "s-rec", "status": "recording",
                    "started_at": "2026-11-23T09:00:00Z", "elapsed_s": 2.,
                    "health": { "tracks": [] }
                }))
                .unwrap(),
            );
            cx.notify();
        });
        for restart in [Restart::Relaunch, Restart::QuitForRunner] {
            view.update(cx, |this, cx| {
                this.restart = Some(restart);
                this.trigger_restart(restart, cx);
            });
            assert_eq!(restarts.get(), 0);
            assert_eq!(quits.get(), 0);
        }

        // Verify the rendered Settings -> Updates buttons are disabled while recording.
        cx.update(crate::ui::theme::init);
        view.update(cx, |this, cx| {
            this.restart = Some(Restart::Relaunch);
            cx.notify();
        });
        let (_, visual) = cx.add_window_view({
            let view = view.clone();
            move |window, cx| gpui::component::Root::new(view.clone(), window, cx)
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let node = &tree.nodes[tree.find("updates-restart")];
            assert!(
                !node.actions.iter().any(|a| a == "Click"),
                "updates-restart must be disabled while recording: {:?}",
                node.actions
            );
        });
        crate::test_support::click_id(visual, "updates-restart");
        assert_eq!(restarts.get(), 0);
        assert_eq!(quits.get(), 0);

        view.update(visual, |this, cx| {
            this.restart = Some(Restart::QuitForRunner);
            cx.notify();
        });
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let node = &tree.nodes[tree.find("updates-quit")];
            assert!(
                !node.actions.iter().any(|a| a == "Click"),
                "updates-quit must be disabled while recording: {:?}",
                node.actions
            );
        });
        crate::test_support::click_id(visual, "updates-quit");
        assert_eq!(restarts.get(), 0);
        assert_eq!(quits.get(), 0);

        // Once recording ends, Restart proceeds (and Quit proceeds when selected).
        daemon.update(visual, |d, cx| {
            d.panel.recording = None;
            cx.notify();
        });
        view.update(visual, |this, cx| {
            this.restart = Some(Restart::Relaunch);
            this.trigger_restart(Restart::Relaunch, cx);
        });
        assert_eq!(restarts.get(), 1);
        assert_eq!(quits.get(), 0);

        view.update(visual, |this, cx| {
            this.restart = Some(Restart::QuitForRunner);
            this.trigger_restart(Restart::QuitForRunner, cx);
        });
        visual.run_until_parked();
        assert_eq!(quits.get(), 1);
    }
}
