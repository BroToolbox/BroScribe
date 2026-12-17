//! Settings entry points for existing CLI operations.

use std::collections::{BTreeMap, BTreeSet};

use broscribe_core::activity::{ActivityItem, ActivityKind, ActivityProgress, ActivityState};
use gpui::component::WindowExt as _;
use gpui::{BorrowAppContext as _, ClipboardItem};

use super::*;
use crate::views::removal_result::LeftInPlace;

type RetentionPolicy = broscribe_core::config::Retention;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum Operation {
    AgentStatus,
    AgentStart,
    AgentRestart,
    AgentStop,
    Recheck,
    Summarise,
    Retention,
    Doctor,
    LibraryCheck,
    Repair,
    Rebuild,
    Diagnostics,
}

use Operation::*;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) enum RepairScope {
    Index,
    Temps,
    Deletions,
    Identity,
}

impl RepairScope {
    pub(super) const ALL: [Self; 4] = [Self::Index, Self::Temps, Self::Deletions, Self::Identity];

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::Temps => "temps",
            Self::Deletions => "deletions",
            Self::Identity => "identity",
        }
    }

    pub(super) fn label_in(self, locale: Locale) -> &'static str {
        i18n::t_in(
            locale,
            match self {
                Self::Index => Key::SettingsSpeechSearchIndexHeading,
                Self::Temps => Key::FeedbackSettingsRepairTemps,
                Self::Deletions => Key::FeedbackSettingsRepairDeletions,
                Self::Identity => Key::FeedbackSettingsRepairIdentity,
            },
        )
    }
}

pub(super) type Feedback = Vec<(StatusKind, String)>;

#[derive(Default)]
pub(super) struct Maintenance {
    pub(super) busy: BTreeSet<Operation>,
    pub(super) feedback: BTreeMap<Operation, Feedback>,
    pub(super) agent_feedback: BTreeMap<Operation, Vec<AgentFeedback>>,
    pub(super) agent: Option<AgentStatusSnapshot>,
    focus: BTreeMap<Operation, FocusHandle>,
    pub(super) repair_scopes: BTreeSet<RepairScope>,
    pub(super) cleanup_feedback: Option<(StatusKind, String)>,
    pub(super) cleanup_feedback_details: Option<String>,
    pub(super) retention_details: BTreeMap<Operation, String>,
    pub(super) reveal_retention_receipt: bool,
}

impl Maintenance {
    pub(super) fn new(cx: &App) -> Self {
        Self {
            focus: [
                AgentRestart,
                AgentStop,
                Recheck,
                Summarise,
                Retention,
                Repair,
                Rebuild,
            ]
            .into_iter()
            .map(|operation| (operation, cx.focus_handle()))
            .collect(),
            repair_scopes: [RepairScope::Index].into(),
            ..Self::default()
        }
    }

    pub(super) fn focus(&self, operation: Operation) -> Option<&FocusHandle> {
        self.focus.get(&operation)
    }

    pub(super) fn is_busy(&self, operation: Operation, cx: &App) -> bool {
        self.busy.contains(&operation)
            || cx
                .try_global::<RunningMaintenance>()
                .is_some_and(|running| running.0.contains(&operation))
    }

    pub(super) fn library_busy(&self, cx: &App) -> bool {
        [LibraryCheck, Repair, Rebuild]
            .into_iter()
            .any(|op| self.is_busy(op, cx))
    }

    pub(super) fn agent_busy(&self, cx: &App) -> bool {
        [AgentStatus, AgentStart, AgentRestart, AgentStop]
            .into_iter()
            .any(|op| self.is_busy(op, cx))
    }
}

/// A CLI action can outlive its Settings window. Hold its single-flight
/// guard until its child replies, even if a new Settings window opens.
#[derive(Default)]
struct RunningMaintenance(BTreeSet<Operation>);

impl gpui::Global for RunningMaintenance {}

fn activity_item(operation: Operation) -> Option<ActivityItem> {
    static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

    let (kind, label) = match operation {
        Recheck => (ActivityKind::SpeakerRecheck, "Check unnamed voices again"),
        Summarise => (
            ActivityKind::Summary,
            "Summarise meetings without a summary",
        ),
        Rebuild => (ActivityKind::SearchRefresh, "Rebuild the search index"),
        Retention => (ActivityKind::Other, "Apply retention"),
        _ => return None,
    };
    let run = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    Some(ActivityItem {
        id: format!("{}:{run}", operation.id()),
        kind,
        label: label.into(),
        meeting: None,
        target: None,
        state: ActivityState::Running,
        confirmation: None,
        progress: ActivityProgress {
            fraction: None,
            words: operation.working().into(),
        },
        started_at: broscribe_core::schema::now(),
        // Dismissals bind to the same run as the row, while its feed bucket
        // stays keyed by the operation.
        failure_attempt: Some(run.to_string()),
        needs_model: false,
        holds_only_copy: false,
        actions: Vec::new(),
        expires_at: None,
        import_path: None,
        related_meetings: Vec::new(),
        session_id: None,
        missing_model_id: None,
        copy_meta: None,
    })
}

enum MaintenanceOutcome {
    Complete,
    Partial(&'static str, String),
    Failed,
}

fn activity_outcome_in(
    locale: Locale,
    operation: Operation,
    report: &Value,
) -> Option<MaintenanceOutcome> {
    use MaintenanceOutcome::{Complete, Failed, Partial};

    match operation {
        Retention => {
            let (kind, words) = retention_feedback(report)?;
            Some(if kind == StatusKind::Attention {
                Partial("Retention needs attention", words)
            } else {
                Complete
            })
        }
        Recheck => {
            let (kind, reason) = recheck_feedback(report)?;
            Some(if kind == StatusKind::Attention {
                Partial("Voice recheck finished · some meetings skipped", reason)
            } else {
                Complete
            })
        }
        Summarise => {
            let (done, queued, failed, _) = summarise_counts(report)?;
            Some(match (done + queued, failed) {
                (_, 0) => Complete,
                (0, _) => Failed,
                _ => {
                    let result = i18n::fmt_in(
                        locale,
                        Key::FeedbackSettingsSummaryFailed,
                        &[("count", &crate::ui::format::integer_in(locale, failed))],
                    );
                    let cause = report["failed"][0]["message"]
                        .as_str()
                        .map(|error| crate::generation::generation_cause_in(locale, error))
                        .unwrap_or_default();
                    Partial(
                        "Bulk summary finished · some meetings failed",
                        failure_text(&result, &cause, ""),
                    )
                }
            })
        }
        Rebuild => {
            let feedback = rebuild_feedback(report)?;
            let reason = report["skipped"]
                .as_array()?
                .first()
                .and_then(|item| item["error"].as_str())
                .map(|cause| {
                    let cause = match crate::jobs::stored_error(cause) {
                        Some(broscribe_core::Error::Io { source, .. })
                            if source.kind() == std::io::ErrorKind::PermissionDenied =>
                        {
                            i18n::t_in(locale, Key::FeedbackSettingsFileDenied).to_owned()
                        }
                        Some(error) => core_user_text_in(locale, &error),
                        None => crate::jobs::refusal_text_in(locale, cause),
                    };
                    failure_text(
                        i18n::t_in(locale, Key::FeedbackSettingsFileIndex),
                        &cause,
                        "",
                    )
                })
                .or_else(|| {
                    feedback
                        .into_iter()
                        .skip(1)
                        .find_map(|(kind, words)| (kind == StatusKind::Attention).then_some(words))
                });
            Some(match reason {
                Some(reason) if report["vectors_error"].is_string() => {
                    Partial("Index rebuilt · search by meaning not updated", reason)
                }
                Some(reason) => Partial("Index rebuilt · some updates skipped", reason),
                None => Complete,
            })
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AgentStatusSnapshot {
    Ready(String),
    Starting,
    Maintenance,
    Unreachable,
    Stopped,
}

impl AgentStatusSnapshot {
    fn from_cli(value: &Value) -> Option<Self> {
        use broscribe_ipc::agent::{AgentPing, AgentReadiness};

        match value["observation"].as_str()? {
            "verified" => {
                let ping = AgentPing::from_value(value["agent"].clone()).ok()?;
                Some(match ping.readiness {
                    AgentReadiness::NormalOperational => Self::Ready(ping.version.into_owned()),
                    AgentReadiness::NormalStarting => Self::Starting,
                    AgentReadiness::MaintenanceControlReady => Self::Maintenance,
                })
            }
            "unreachable" => Some(Self::Unreachable),
            "absent" if value["service_status"].as_str() == Some("running") => {
                Some(Self::Unreachable)
            }
            "absent" => Some(Self::Stopped),
            _ => None,
        }
    }

    pub(super) fn feedback_in(&self, locale: crate::i18n::Locale) -> (StatusKind, String) {
        use crate::i18n::{Key, fmt_in, t_in};
        match self {
            Self::Ready(version) => (
                StatusKind::Done,
                fmt_in(
                    locale,
                    Key::SettingsAgentStatusRunning,
                    &[("version", version)],
                ),
            ),
            Self::Starting => (
                StatusKind::Pending,
                t_in(locale, Key::SettingsAgentStatusStarting).to_owned(),
            ),
            Self::Maintenance => (
                StatusKind::Attention,
                t_in(locale, Key::SettingsAgentStatusMaintenance).to_owned(),
            ),
            Self::Unreachable => (
                StatusKind::Attention,
                t_in(locale, Key::SettingsAgentStatusUnreachable).to_owned(),
            ),
            Self::Stopped => (
                StatusKind::Attention,
                t_in(locale, Key::SettingsAgentStatusStopped).to_owned(),
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AgentFailureCause {
    UnexpectedAnswer,
    Detail(CliError),
}

impl AgentFailureCause {
    pub(super) fn text_in(&self, locale: crate::i18n::Locale) -> String {
        match self {
            Self::UnexpectedAnswer => {
                i18n::t_in(locale, Key::CommonCommandUnexpectedAnswer).to_owned()
            }
            Self::Detail(error) => error.user_text_in(locale),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AgentFeedback {
    Working(Operation),
    Snapshot(AgentStatusSnapshot),
    Stopped,
    Failed {
        operation: Operation,
        cause: AgentFailureCause,
    },
}

impl AgentFeedback {
    pub(super) fn render_in(&self, locale: crate::i18n::Locale) -> (StatusKind, String) {
        use crate::i18n::t_in;
        match self {
            Self::Working(op) => (
                StatusKind::Pending,
                t_in(locale, op.agent_working_key()).to_owned(),
            ),
            Self::Snapshot(state) => state.feedback_in(locale),
            Self::Stopped => (
                StatusKind::Done,
                t_in(locale, crate::i18n::Key::SettingsAgentStoppedFeedback).to_owned(),
            ),
            Self::Failed { operation, cause } => (
                StatusKind::Failed,
                failure_text(
                    t_in(locale, operation.agent_failed_key()),
                    &cause.text_in(locale),
                    "",
                ),
            ),
        }
    }
}

impl Operation {
    pub(super) fn is_agent(self) -> bool {
        matches!(self, AgentStatus | AgentStart | AgentRestart | AgentStop)
    }

    pub(super) fn agent_working_key(self) -> crate::i18n::Key {
        use crate::i18n::Key;
        match self {
            AgentStatus => Key::SettingsAgentWorkingStatus,
            AgentStart => Key::SettingsAgentWorkingStart,
            AgentRestart => Key::SettingsAgentWorkingRestart,
            AgentStop => Key::SettingsAgentWorkingStop,
            _ => unreachable!("non-agent operation in agent_working_key"),
        }
    }

    pub(super) fn agent_failed_key(self) -> crate::i18n::Key {
        use crate::i18n::Key;
        match self {
            AgentStatus => Key::SettingsAgentFailedStatus,
            AgentStart => Key::SettingsAgentFailedStart,
            AgentRestart => Key::SettingsAgentFailedRestart,
            AgentStop => Key::SettingsAgentFailedStop,
            _ => unreachable!("non-agent operation in agent_failed_key"),
        }
    }

    pub(super) fn id(self) -> &'static str {
        match self {
            AgentStatus => "settings-agent-status",
            AgentStart => "settings-agent-start",
            AgentRestart => "settings-agent-restart",
            AgentStop => "settings-agent-stop",
            Recheck => "settings-voices-recheck",
            Summarise => "settings-batch-summary",
            Retention => "settings-retention-apply",
            Doctor => "settings-doctor",
            LibraryCheck => "settings-library-check",
            Repair => "settings-library-repair",
            Rebuild => "settings-index-rebuild",
            Diagnostics => "settings-copy-diagnostics",
        }
    }

    pub(super) fn working(self) -> &'static str {
        match self {
            AgentStatus => "Checking BroScribe Agent…",
            AgentStart => "Starting BroScribe Agent…",
            AgentRestart => "Restarting BroScribe Agent…",
            AgentStop => "Stopping BroScribe Agent…",
            Recheck => "Checking unnamed voices…",
            Summarise => "Summarising meetings…",
            Retention => "Applying the retention rule…",
            Doctor => "Checking this installation…",
            LibraryCheck => "Checking the library…",
            Repair => "Repairing the selected areas…",
            Rebuild => "Rebuilding the search index…",
            Diagnostics => "Collecting diagnostics…",
        }
    }

    fn failed_in(self, locale: Locale) -> &'static str {
        i18n::t_in(
            locale,
            match self {
                AgentStatus | AgentStart | AgentRestart | AgentStop => self.agent_failed_key(),
                Recheck => Key::FeedbackSettingsRecheck,
                Summarise => Key::FeedbackSettingsSummarize,
                Retention => Key::FeedbackSettingsApplyRetention,
                Doctor => Key::FeedbackSettingsDoctor,
                LibraryCheck => Key::FeedbackSettingsCheckLibrary,
                Repair => Key::FeedbackSettingsRepair,
                Rebuild => Key::FeedbackSettingsRebuild,
                Diagnostics => Key::FeedbackSettingsDiagnostics,
            },
        )
    }
}

#[derive(Clone)]
pub(super) enum Request {
    AgentStatus,
    AgentStart,
    AgentRestart,
    AgentStop,
    Recheck,
    Summarise,
    Retention(RetentionPolicy),
    Doctor,
    LibraryCheck,
    Repair(Vec<RepairScope>),
    Rebuild,
    Diagnostics,
}

impl Request {
    fn operation(&self) -> Operation {
        match self {
            Self::AgentStatus => AgentStatus,
            Self::AgentStart => AgentStart,
            Self::AgentRestart => AgentRestart,
            Self::AgentStop => AgentStop,
            Self::Recheck => Recheck,
            Self::Summarise => Summarise,
            Self::Retention(_) => Retention,
            Self::Doctor => Doctor,
            Self::LibraryCheck => LibraryCheck,
            Self::Repair(_) => Repair,
            Self::Rebuild => Rebuild,
            Self::Diagnostics => Diagnostics,
        }
    }

    fn preview_args(&self) -> Option<Vec<OsString>> {
        match self {
            Self::Recheck => Some(args(["identity", "re-resolve", "--dry-run"])),
            Self::Summarise => Some(args(["enrich", "--all", "--missing-only", "--dry-run"])),
            Self::Retention(policy) => Some(args([
                "retention",
                "apply",
                "--dry-run",
                "--policy",
                &policy.cli_value(),
            ])),
            Self::Repair(scope) => Some(args([
                "library",
                "repair",
                "--only",
                &scope_keys(scope),
                "--dry-run",
            ])),
            Self::Rebuild => Some(args(["index", "rebuild", "--dry-run"])),
            _ => None,
        }
    }

    fn command(&self) -> Vec<OsString> {
        match self {
            Self::AgentStatus => args(["daemon", "status"]),
            Self::AgentStart | Self::AgentRestart => args(["daemon", "start"]),
            Self::AgentStop => args(["daemon", "stop"]),
            Self::Recheck => args(["identity", "re-resolve"]),
            Self::Summarise => args(["enrich", "--all", "--missing-only", "--yes"]),
            Self::Retention(policy) => {
                args(["retention", "apply", "--expect-policy", &policy.cli_value()])
            }
            Self::Doctor => args(["doctor"]),
            Self::LibraryCheck => args(["library", "check"]),
            Self::Repair(scope) => {
                args(["library", "repair", "--only", &scope_keys(scope), "--yes"])
            }
            Self::Rebuild => args(["index", "rebuild"]),
            Self::Diagnostics => args(["diagnostics"]),
        }
    }

    fn owning_pane(&self) -> SettingsPage {
        match self.operation() {
            AgentStatus | AgentStart | AgentRestart | AgentStop => SettingsPage::General,
            Recheck => SettingsPage::SpeechAndVoices,
            Summarise => SettingsPage::SummariesAndAi,
            Retention => SettingsPage::Storage,
            _ => SettingsPage::About,
        }
    }

    fn previews_retention(&self) -> bool {
        match self {
            Self::Retention(_) | Self::Summarise | Self::Recheck => true,
            Self::Repair(scopes) => scopes.contains(&RepairScope::Identity),
            _ => false,
        }
    }
}

#[derive(Clone)]
struct MaintenanceApproval {
    spec: kit::ConfirmSpec,
    args: Vec<OsString>,
}

impl MaintenanceApproval {
    fn matches(&self, current: &Self) -> bool {
        self.args == current.args
            && self.spec.warning == current.spec.warning
            && self.spec.goes == current.spec.goes
            && self.spec.changes == current.spec.changes
            && self.spec.stays == current.spec.stays
            && self.spec.caveat == current.spec.caveat
    }
}

fn scope_keys(scopes: &[RepairScope]) -> String {
    scopes
        .iter()
        .map(|scope| scope.key())
        .collect::<Vec<_>>()
        .join(",")
}

fn counts(value: &Value, fields: &[(&str, &str)]) -> Option<String> {
    fields
        .iter()
        .map(|(key, label)| Some(format!("{label} · {}", value[*key].as_u64()?)))
        .collect::<Option<Vec<_>>>()
        .map(|fields| fields.join("   ·   "))
}

fn recheck_counts(value: &Value) -> Option<String> {
    counts(
        &value["total"],
        &[
            ("auto_named", "Automatically named"),
            ("suggested", "Suggestions"),
            ("demoted", "Automatic names downgraded"),
            ("cleared", "Assignments cleared"),
            ("skipped_busy", "Busy meetings skipped"),
        ],
    )
}

fn confirmation(title: &str, action: &str, irreversible: bool) -> kit::ConfirmSpec {
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line("settings-operation-title", title.to_owned()),
        "settings-operation-confirm",
        "settings-operation-footer",
        "settings-operation-cancel",
        kit::confirm_line("settings-operation-accept", action.to_owned()),
    );
    spec.irreversible = irreversible;
    spec.primary_action = !irreversible;
    spec
}

pub(super) fn agent_confirm_spec(
    restarting: bool,
    locale: crate::i18n::Locale,
) -> kit::ConfirmSpec {
    use crate::i18n::{Key, t_in};
    let (title_key, action_key, changes_key) = if restarting {
        (
            Key::SettingsAgentConfirmRestartTitle,
            Key::SettingsAgentRestart,
            Key::SettingsAgentConfirmRestartChanges,
        )
    } else {
        (
            Key::SettingsAgentConfirmStopTitle,
            Key::SettingsAgentStop,
            Key::SettingsAgentConfirmStopChanges,
        )
    };
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line("settings-operation-title", t_in(locale, title_key)),
        "settings-operation-confirm",
        "settings-operation-footer",
        "settings-operation-cancel",
        kit::confirm_line("settings-operation-accept", t_in(locale, action_key)),
    );
    spec.irreversible = false;
    spec.primary_action = true;
    spec.changes.push(kit::confirm_line(
        "settings-agent-changes",
        t_in(locale, changes_key),
    ));
    spec.stays.push(kit::confirm_line(
        "settings-agent-stays",
        t_in(locale, Key::SettingsAgentConfirmStays),
    ));
    spec.caveat = Some(kit::confirm_line(
        "settings-agent-fence",
        t_in(locale, Key::SettingsAgentConfirmCaveat),
    ));
    spec
}

fn missing_answer() -> String {
    "BroScribe's command returned an unexpected answer.".into()
}

fn require_dry_run(answer: &Value) -> Result<(), String> {
    (answer["dry_run"].as_bool() == Some(true))
        .then_some(())
        .ok_or_else(missing_answer)
}

fn retention_has_work(answer: &Value) -> bool {
    answer["pending"]
        .as_array()
        .is_some_and(|entries| !entries.is_empty())
        || [
            "recordings",
            "recordings_left_in_place",
            "recordings_already_absent",
            "recording_files",
            "kept_for_live_jobs",
            "leftovers_removed",
            "enrollment_files_removed",
            "due_dates_updated",
        ]
        .into_iter()
        .any(|key| answer[key].as_u64().is_some_and(|count| count > 0))
}

fn search_sharing(answer: &Value, scope: &str) -> Result<Option<kit::ConfirmLine>, String> {
    let name = answer
        .get("remote_search_provider")
        .ok_or_else(missing_answer)?;
    if name.is_null() {
        return Ok(None);
    }
    let name = name.as_str().ok_or_else(missing_answer)?;
    Ok(Some(kit::confirm_line(
        "settings-search-sharing",
        format!(
            "If search vectors are missing, BroScribe can send excerpts of transcript text {scope} to {name} to compute them. The Search provider receives no audio or voice data."
        ),
    )))
}

fn retention_timing(policy: RetentionPolicy) -> String {
    use broscribe_core::retention::DISMISS_GRACE;

    match policy {
        RetentionPolicy::KeepForever => {
            "Under Keep forever, recordings marked Delete now become due once transcribed.".into()
        }
        RetentionPolicy::DeleteImmediately {
            wait_until_named: false,
        } => "Recordings are due as soon as transcription finishes.".into(),
        RetentionPolicy::DeleteImmediately {
            wait_until_named: true,
        } => format!(
            "Recordings are due after transcription, once every speaker is named or has been dismissed from review for at least {} minutes.",
            DISMISS_GRACE.num_minutes(),
        ),
        RetentionPolicy::DeleteAfterDays { days } => format!(
            "Transcribed recordings are due {} after the meeting started.",
            crate::ui::format::count(u64::from(days), "day", "days"),
        ),
    }
}

/// Report the scoped follow-up using the current files. The action itself
/// may change the inputs (for example, settling the last unnamed speaker).
fn disclose_follow_up_retention(
    spec: &mut kit::ConfirmSpec,
    preview: &Value,
    when: &str,
) -> Result<(), String> {
    use kit::confirm_line as line;

    let n = |key: &str| preview[key].as_u64().ok_or_else(missing_answer);
    let policy = preview["policy"]
        .as_str()
        .and_then(|value| RetentionPolicy::parse_cli(value).ok())
        .filter(|_| preview["dry_run"].as_bool() == Some(true))
        .ok_or_else(missing_answer)?;
    let (recordings, held, leftovers) = (
        n("recordings")?,
        n("kept_for_live_jobs")?,
        n("leftovers_removed")?,
    );
    let count = crate::ui::format::count;
    spec.goes.push(line(
        "settings-follow-up-retention",
        format!("{when} BroScribe can delete those meetings' due recordings and their playback or temporary copies. The preview found {} due. {}", count(recordings, "recording", "recordings"), retention_timing(policy)),
    ));
    if !matches!(policy, RetentionPolicy::KeepForever) {
        spec.changes.push(line(
            "settings-follow-up-overrides",
            "Per-meeting choices take priority. Keep protects a recording, and Delete now makes it due once transcribed. Originals imported with Keep in place stay at the source.",
        ));
    }
    if held > 0 {
        let hours = broscribe_core::retention::SWEEP_INTERVAL.as_secs() / 3600;
        spec.goes.push(line("settings-follow-up-held", format!(
            "{} could also be deleted within about {hours} hours after their jobs finish while BroScribe Agent is running, if still due.",
            count(held, "busy recording", "busy recordings"),
        )));
    }
    spec.stays.extend(
        super::pending_retention_lines(preview, true)
            .enumerate()
            .map(|(ix, words)| {
                line(
                    ("settings-follow-up-waiting", ix),
                    format!("Waiting for attention — {words}"),
                )
            }),
    );
    if leftovers > 0 {
        spec.goes.push(line(
            "settings-follow-up-leftovers",
            format!(
                "Remaining recording files from {}.",
                count(leftovers, "earlier deletion", "earlier deletions")
            ),
        ));
    }
    let due_dates = n("due_dates_updated")?;
    if due_dates > 0 {
        spec.changes.push(line(
            "settings-follow-up-deletion-dates",
            format!(
                "The same pass can refresh the saved deletion dates for {}.",
                count(due_dates, "meeting", "meetings")
            ),
        ));
    }
    if n("unreadable")? > 0 || n("unreadable_jobs")? > 0 {
        spec.changes.push(line(
            "settings-follow-up-incomplete",
            "Some library entries could not be checked for this preview.",
        ));
    }
    spec.caveat = Some(line("settings-follow-up-backups", ssd_caveat()));
    Ok(())
}

/// Arguments travel with the displayed preview through the confirmation callback.
fn confirmation_args(request: &Request, answer: &Value) -> Result<Vec<OsString>, String> {
    let (key, flag) = if matches!(request, Request::Rebuild) {
        ("search_confirmation", "--expect-search")
    } else {
        ("preview_confirmation", "--expect-preview")
    };
    answer[key]
        .as_str()
        .filter(|token| !token.is_empty())
        .map(|token| args([flag, token]))
        .ok_or_else(missing_answer)
}

#[cfg(test)]
fn preview_spec(request: &Request, answer: &Value) -> Result<kit::ConfirmSpec, String> {
    preview_spec_in(request, answer, crate::i18n::Locale::EnUs)
}

fn preview_spec_in(
    request: &Request,
    answer: &Value,
    locale: crate::i18n::Locale,
) -> Result<kit::ConfirmSpec, String> {
    use kit::confirm_line as line;

    let spec = match request {
        Request::Recheck => {
            require_dry_run(answer)?;
            let totals = recheck_counts(answer).ok_or_else(missing_answer)?;
            let mut spec = confirmation("Check speaker names again?", "Check again", true);
            spec.changes.push(line("settings-recheck-counts", totals));
            if answer["resume_publication"].is_string() {
                spec.changes.push(line(
                    "settings-recheck-resume",
                    "Finish the saved changes from an interrupted recheck.",
                ));
            }
            spec.changes.push(line(
                "settings-recheck-changes",
                "BroScribe uses the voice samples and naming settings it finds when it runs. Automatic names, suggestions and learned voice samples may change, and some generated results may be marked out of date.",
            ));
            spec.stays.push(line(
                "settings-recheck-stays",
                "Names you confirmed and the transcript text.",
            ));
            let follow_up = &answer["after_save"];
            spec.changes.extend(search_sharing(
                follow_up,
                "from meetings changed by the recheck",
            )?);
            disclose_follow_up_retention(
                &mut spec,
                &follow_up["retention"],
                "After speaker names change, the retention rule in effect then applies to those meetings.",
            )?;
            spec.changes.push(line(
                "settings-recheck-newly-due",
                "When the rule waits for names, naming the last unresolved speaker can make a recording due during this recheck.",
            ));
            spec
        }
        Request::Retention(policy) => {
            let preview = parse_retention_dry_run_in(locale, answer, *policy)?;
            let n = |key: &str| answer[key].as_u64().ok_or_else(missing_answer);
            let mut spec = confirmation("Apply the retention rule now?", "Apply retention", true);
            if preview.recordings > 0 {
                spec.goes.push(line(
                    "settings-retention-recordings",
                    format!(
                        "{} due now ({}) and their playback or temporary copies.",
                        crate::ui::format::count(preview.recordings, "recording", "recordings"),
                        bytes(preview.bytes),
                    ),
                ));
            }
            if preview.related_files > 0 {
                spec.goes.push(line(
                    "settings-retention-related-files",
                    super::related_retention_files(preview.related_files),
                ));
            }
            if preview.voice_readings > 0 {
                spec.goes.push(line(
                    "settings-retention-readings",
                    format!(
                        "{}.",
                        crate::ui::format::count(
                            preview.voice_readings,
                            "kept voice reading",
                            "kept voice readings"
                        )
                    ),
                ));
            }
            let leftovers = n("leftovers_removed")?;
            if leftovers > 0 {
                spec.goes.push(line(
                    "settings-retention-leftovers",
                    format!(
                        "Recording files remaining after {}.",
                        crate::ui::format::count(
                            leftovers,
                            "earlier deletion",
                            "earlier deletions"
                        )
                    ),
                ));
            }
            spec.stays.push(line(
                "settings-retention-stays",
                "Transcripts, summaries, names, learned voices and the saved retention rule.",
            ));
            let kept = preview.recordings_kept;
            if kept > 0 {
                spec.changes.push(line(
                    "settings-retention-keep-overrides",
                    super::kept_recordings_change(kept),
                ));
                spec.stays.push(line(
                    "settings-retention-recordings-left",
                    format!(
                        "{} will stay in place. Their playback or temporary copies can still be removed.",
                        crate::ui::format::count(kept, "recording", "recordings"),
                    ),
                ));
            }
            // What couldn't be checked stays, by name with the one
            // instruction (Activity lists the available action).
            spec.stays
                .extend(preview.waiting.iter().enumerate().map(|(ix, words)| {
                    line(
                        ("settings-retention-waiting", ix),
                        format!("Waiting for attention — {words}"),
                    )
                }));
            spec.caveat = Some(line("settings-retention-backups", ssd_caveat()));
            if preview.held > 0 {
                spec.changes.push(line(
                    "settings-retention-holds",
                    format!(
                        "{} currently held by jobs can be deleted when the jobs finish and retention runs again, if still due.",
                        crate::ui::format::count(preview.held, "recording", "recordings"),
                    ),
                ));
            }
            let due_dates = n("due_dates_updated")?;
            if due_dates > 0 {
                spec.changes.push(line(
                    "settings-retention-dates",
                    format!(
                        "Refresh the saved deletion dates for {}.",
                        crate::ui::format::count(due_dates, "meeting", "meetings")
                    ),
                ));
            }
            if n("unreadable_jobs")? > 0 {
                spec.changes.push(line(
                    "settings-retention-unreadable-jobs",
                    "Some job records could not be read and will be left alone.",
                ));
            }
            spec.changes.push(line(
                "settings-retention-live",
                format!("BroScribe checks eligibility and per-meeting choices again when it applies the saved rule. {}", retention_timing(*policy)),
            ));
            spec
        }
        Request::Repair(scopes) => {
            use crate::i18n::{Key, PluralKey, fmt_in, plural_in, t_in};
            require_dry_run(answer)?;
            let irreversible = scopes
                .iter()
                .any(|scope| matches!(scope, RepairScope::Temps | RepairScope::Identity));
            let mut spec = confirmation(
                t_in(locale, Key::SettingsRepairTitle),
                t_in(locale, Key::SettingsRepairAccept),
                irreversible,
            );
            for &scope in scopes {
                let finding = &answer["scopes"][scope.key()];
                let n = |key: &str| finding[key].as_u64().ok_or_else(missing_answer);
                let words = match scope {
                    RepairScope::Index => {
                        let pending = &finding["pending"];
                        let rebuild = pending["rebuild"].as_bool().ok_or_else(missing_answer)?;
                        let words = if rebuild {
                            "Replace the search index from readable files and prune cached vectors whose text is no longer indexed.".to_owned()
                        } else {
                            let meetings = pending["meetings"]
                                .as_array()
                                .ok_or_else(missing_answer)?
                                .len() as u64;
                            let people = pending["people"]
                                .as_array()
                                .ok_or_else(missing_answer)?
                                .len() as u64;
                            if pending["backfill_pending"] == true
                                && pending["profile_backfill"] != false
                            {
                                // The preview already includes pending profiles in this count.
                                let profiles = pending["backfill_people"]
                                    .as_u64()
                                    .filter(|&n| n >= people)
                                    .ok_or_else(missing_answer)?;
                                let profiles =
                                    plural_in(locale, PluralKey::SettingsRepairProfiles, profiles);
                                let meetings =
                                    plural_in(locale, PluralKey::SettingsRepairMeetings, meetings);
                                fmt_in(
                                    locale,
                                    Key::SettingsRepairProfileIndex,
                                    &[("profiles", &profiles), ("meetings", &meetings)],
                                )
                            } else if meetings == 0
                                && people == 0
                                && pending["manual_actions"] == true
                            {
                                String::new()
                            } else {
                                format!(
                                    "Check pending index entries for {} and {}. Entries whose files are gone are removed. If a rebuild becomes necessary, it replaces the index and prunes unused search vectors.",
                                    crate::ui::format::count(meetings, "meeting", "meetings"),
                                    crate::ui::format::count(people, "person", "people"),
                                )
                            }
                        };
                        if !words.is_empty() {
                            spec.changes.push(line("settings-repair-index", words));
                        }
                        if !rebuild && pending["manual_actions"] == true {
                            spec.changes.push(line(
                                "settings-repair-manual-actions",
                                t_in(locale, Key::SettingsRepairManualActions).to_owned(),
                            ));
                        }
                        if let Some(skipped) = pending["skipped_meetings"].as_array() {
                            let words = match skipped.len() {
                                0 => None,
                                1 => Some("1 meeting can't be read and stays pending.".into()),
                                count => Some(format!(
                                    "{count} meetings can't be read and stay pending."
                                )),
                            };
                            if let Some(words) = words {
                                spec.changes
                                    .push(line("settings-repair-unreadable-meetings", words));
                            }
                        }
                        None
                    }
                    RepairScope::Temps => Some(format!(
                        "Orphaned temporary files from interrupted writes. The preview found {}.",
                        n("orphan_temp_files")?
                    )),
                    RepairScope::Deletions => {
                        spec.changes.push(line(
                            "settings-repair-deletion-list",
                            "List unfinished deletions under Pending removals. Each request shows what you can do next.",
                        ));
                        None
                    }
                    RepairScope::Identity => Some(format!(
                        "Unusable voice samples are removed. The preview found {}. Unreadable voice profiles and live voice records are left alone.",
                        n("samples_to_remove")?
                    )),
                };
                if let Some(words) = words {
                    spec.goes
                        .push(line(format!("settings-repair-goes-{}", scope.key()), words));
                }
            }
            if scopes.contains(&RepairScope::Identity) {
                let policy = answer["retention_policy"]
                    .as_str()
                    .and_then(|value| RetentionPolicy::parse_cli(value).ok())
                    .ok_or_else(missing_answer)?;
                spec.changes.push(line("settings-repair-rechecks", format!(
                    "Removing voice samples can queue background speaker rechecks. If names change, the retention rule in effect then can delete due recordings and temporary copies from those meetings. {} Per-meeting choices take priority.", retention_timing(policy),
                )));
                spec.changes.extend(search_sharing(
                    answer,
                    "from meetings whose search windows change during a background recheck",
                )?);
                spec.caveat = Some(line("settings-repair-backups", ssd_caveat()));
            }
            if scopes.as_slice() != [RepairScope::Deletions] {
                let key = if scopes.contains(&RepairScope::Identity) {
                    Key::SettingsRepairCurrentIdentity
                } else {
                    Key::SettingsRepairCurrent
                };
                spec.changes
                    .push(line("settings-repair-current", t_in(locale, key)));
            }
            spec
        }
        Request::AgentRestart | Request::AgentStop => agent_confirm_spec(
            matches!(request, Request::AgentRestart),
            crate::i18n::Locale::EnUs,
        ),
        Request::Summarise => {
            let mut spec = confirmation("Summarise meetings in bulk?", "Summarise meetings", true);
            require_dry_run(answer)?;
            if let Some(issue) = answer["summary_provider_issue"].as_str() {
                return Err(issue.to_owned());
            }
            let count = answer["meetings"].as_u64().ok_or_else(missing_answer)?;
            let meetings = crate::ui::format::count(count, "meeting", "meetings");
            spec.changes.push(line("settings-summary-changes", format!("The preview found {meetings} without a summary. BroScribe checks the library again when the batch starts and reads provider consent before each summary. A successful run saves a summary and may add decisions, action items, topics and tags.")));
            let destinations = answer["summary_providers"]
                .as_array()
                .ok_or_else(missing_answer)?;
            let destinations = destinations
                .iter()
                .map(|label| label.as_str().ok_or_else(missing_answer))
                .collect::<Result<Vec<_>, _>>()?
                .join(", ");
            spec.warning = Some(line(
                "settings-summary-sharing",
                format!(
                    "BroScribe can send transcript text and related text context to {destinations}. Audio and voice data stay on this computer."
                ),
            ));
            let follow_up = &answer["after_save"];
            spec.changes.extend(search_sharing(
                follow_up,
                "from meetings whose summaries were saved",
            )?);
            disclose_follow_up_retention(
                &mut spec,
                &follow_up["retention"],
                "After the batch saves summaries, the retention rule in effect then applies to the meetings it summarised.",
            )?;
            spec.stays.push(line(
                "settings-summary-stays",
                "Transcripts and existing summaries.",
            ));
            spec
        }
        Request::Rebuild => {
            require_dry_run(answer)?;
            let mut spec = confirmation("Rebuild the search index?", "Rebuild index", false);
            spec.changes.push(line("settings-rebuild-changes", "Replace the derived search index from readable files and prune cached vectors whose text is no longer indexed. Unreadable files stay out of search until they can be indexed."));
            spec.stays.push(line(
                "settings-rebuild-stays",
                "Meetings, recordings, transcripts, summaries and people.",
            ));
            spec.warning = search_sharing(answer, "from meetings in the library")?;
            spec.caveat = Some(line(
                "settings-rebuild-current",
                "If the Search destination or consent changes, preview the rebuild again.",
            ));
            spec
        }
        _ => return Err(missing_answer()),
    };
    Ok(spec)
}

const CONFIRMED_ACTION_NOT_RUN: &str =
    "The confirmed action wasn’t run. Preview it again to continue.";

impl SettingsView {
    pub(super) fn reload_agent_status(&mut self, cx: &mut Context<Self>) {
        self.run_maintenance(Request::AgentStatus, cx);
    }

    pub(super) fn set_uncalibrated_me(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.apply_setting(
            "uncalibrated-me",
            move |config| config.live.allow_uncalibrated_me_suggestions = enabled,
            cx,
        );
    }

    pub(super) fn request_maintenance(
        &mut self,
        request: Request,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preview_maintenance(request, None, window, cx);
    }

    fn preview_maintenance(
        &mut self,
        request: Request,
        approved: Option<MaintenanceApproval>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let operation = request.operation();
        if self.maintenance.is_busy(operation, cx)
            || (matches!(operation, Repair | Rebuild) && self.maintenance.library_busy(cx))
            || (matches!(operation, AgentRestart | AgentStop) && self.maintenance.agent_busy(cx))
        {
            return;
        }
        let Some(preview) = request.preview_args() else {
            match preview_spec_in(&request, &Value::Null, crate::i18n::locale(cx)) {
                Ok(spec) => self.confirm_maintenance(
                    request,
                    MaintenanceApproval {
                        spec,
                        args: Vec::new(),
                    },
                    false,
                    window,
                    cx,
                ),
                Err(reason) => self.maintenance_failed(operation, reason, cx),
            }
            return;
        };
        let state = self.state.read(cx);
        let data_dir = state.paths().data_dir.clone();
        let cli = state.cli().clone();
        let locale = i18n::locale(cx);
        let task = cx.background_executor().spawn(async move {
            let (request, preview) = if matches!(request, Request::Retention(_)) {
                let config = Config::load(&data_dir).map_err(|_| {
                    i18n::t_in(locale, Key::FeedbackSettingsReadRetention).to_owned()
                })?;
                let request = Request::Retention(config.retention);
                let preview = request.preview_args().ok_or_else(missing_answer)?;
                (request, preview)
            } else {
                (request, preview)
            };
            cli.run_blocking(&preview, ChildKind::Command)
                .map(|answer| (request, answer))
                .map_err(|error| error.user_text_in(locale))
        });
        self.maintenance.busy.insert(operation);
        self.maintenance.feedback.insert(
            operation,
            vec![(StatusKind::Pending, "Preparing the preview…".into())],
        );
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let answer = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.maintenance.busy.remove(&operation);
                this.maintenance.feedback.remove(&operation);
                cx.notify();
                let (request, answer) = match answer {
                    Ok(result) => result,
                    Err(reason) => {
                        this.maintenance_failed(operation, reason, cx);
                        return;
                    }
                };
                if !this.active
                    || this.window_page != Some(request.owning_pane())
                    || window.has_active_dialog(cx)
                {
                    if approved.is_some() {
                        this.maintenance.feedback.insert(
                            operation,
                            vec![(StatusKind::Attention, CONFIRMED_ACTION_NOT_RUN.into())],
                        );
                    }
                    return;
                }
                if operation == Summarise
                    && answer["dry_run"].as_bool() == Some(true)
                    && answer["meetings"].as_u64() == Some(0)
                {
                    this.maintenance.feedback.insert(
                        operation,
                        vec![(
                            StatusKind::Info,
                            "No meetings currently need a first summary.".into(),
                        )],
                    );
                    return;
                }
                match preview_spec_in(&request, &answer, crate::i18n::locale(cx)) {
                    Ok(_) if operation == Retention && !retention_has_work(&answer) => {
                        let feedback = if answer["unreadable_jobs"]
                            .as_u64()
                            .is_some_and(|count| count > 0)
                        {
                            (
                                StatusKind::Attention,
                                "No retention work is due. Some job records could not be read."
                                    .into(),
                            )
                        } else {
                            (StatusKind::Info, "No retention work is due.".into())
                        };
                        this.maintenance.feedback.insert(operation, vec![feedback]);
                    }
                    Ok(spec) => match confirmation_args(&request, &answer) {
                        Ok(args) => {
                            let current = MaintenanceApproval { spec, args };
                            match approved {
                                Some(approved) if approved.matches(&current) => {
                                    this.run_bound_maintenance(request, approved.args, cx);
                                }
                                _ => this.confirm_maintenance(
                                    request,
                                    current,
                                    approved.is_some(),
                                    window,
                                    cx,
                                ),
                            }
                        }
                        Err(reason) => this.maintenance_failed(operation, reason, cx),
                    },
                    Err(reason) => this.maintenance_failed(operation, reason, cx),
                }
            });
        })
        .detach();
    }

    fn confirm_maintenance(
        &self,
        request: Request,
        approval: MaintenanceApproval,
        changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(opener) = self.maintenance.focus(request.operation()).cloned() else {
            return;
        };
        let view = cx.weak_entity();
        let mut spec = approval.spec.clone();
        if changed {
            spec.status = Some((
                kit::confirm_line(
                    "settings-operation-preview-changed",
                    "The preview changed. Review it before confirming again.",
                ),
                StatusKind::Attention,
            ));
        }
        let agent_restart = match &request {
            Request::AgentRestart => Some(true),
            Request::AgentStop => Some(false),
            _ => None,
        };
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                if let Some(restarting) = agent_restart {
                    Some(agent_confirm_spec(restarting, crate::i18n::locale(cx)))
                } else {
                    Some(spec.clone())
                }
            },
            |_, _| true,
            move |window, cx| {
                let _ = view.update(cx, |this, cx| {
                    if request.previews_retention() {
                        this.preview_maintenance(
                            request.clone(),
                            Some(approval.clone()),
                            window,
                            cx,
                        );
                    } else {
                        this.run_bound_maintenance(request.clone(), approval.args.clone(), cx);
                    }
                });
                true
            },
        );
    }

    pub(super) fn run_maintenance(&mut self, request: Request, cx: &mut Context<Self>) {
        self.run_bound_maintenance(request, Vec::new(), cx);
    }

    fn run_bound_maintenance(
        &mut self,
        request: Request,
        bound: Vec<OsString>,
        cx: &mut Context<Self>,
    ) {
        let operation = request.operation();
        if self.maintenance.is_busy(operation, cx)
            || (matches!(
                operation,
                AgentStatus | AgentStart | AgentRestart | AgentStop
            ) && self.maintenance.agent_busy(cx))
            || (matches!(operation, LibraryCheck | Repair | Rebuild)
                && self.maintenance.library_busy(cx))
        {
            return;
        }
        if matches!(operation, AgentStart | AgentRestart | AgentStop) {
            self.maintenance
                .agent_feedback
                .retain(|op, _| !matches!(op, AgentStart | AgentRestart | AgentStop));
        }
        cx.update_default_global::<RunningMaintenance, _>(|running, _| running.0.insert(operation));
        let activity = self.state.read(cx).activity().clone();
        let item = activity_item(operation);
        if let Some(item) = &item {
            activity.update(cx, |feed, cx| {
                feed.set_local_items(operation.id(), vec![item.clone()], cx)
            });
        }
        if operation.is_agent() {
            self.maintenance
                .agent_feedback
                .insert(operation, vec![AgentFeedback::Working(operation)]);
        } else {
            self.maintenance.feedback.insert(
                operation,
                vec![(StatusKind::Pending, operation.working().into())],
            );
        }
        self.maintenance.retention_details.remove(&operation);
        cx.notify();
        let runner = self.state.read(cx).cli().clone();
        let task = cx.background_executor().spawn(async move {
            let mut command = request.command();
            command.extend(bound);
            let result = if matches!(request, Request::AgentRestart) {
                runner
                    .run_blocking(&args(["daemon", "stop"]), ChildKind::Command)
                    .and_then(|_| runner.run_blocking(&command, ChildKind::Command))
            } else {
                runner.run_blocking(&command, ChildKind::Command)
            };
            (request, result)
        });
        cx.spawn(async move |this, cx| {
            let (request, answer) = task.await;
            let details = answer.as_ref().ok().and_then(|report| {
                let retention = match operation {
                    Retention => report,
                    Recheck | Summarise => report.get("retention")?,
                    _ => return None,
                };
                retention_details(retention)
            });
            cx.update(|cx| {
                cx.update_global::<RunningMaintenance, _>(|running, _| {
                    running.0.remove(&operation)
                });
                if operation == Retention
                    && let Ok(report) = &answer
                {
                    for (title, items) in retention_left_in_place(report) {
                        activity.update(cx, |feed, cx| {
                            let title = title.as_deref().unwrap_or(LEFTOVER_CLEANUP);
                            feed.removal_completed(format!("Retention · {title}"), items, cx);
                        });
                    }
                }
                if let Some(mut item) = item {
                    let outcome = answer
                        .as_ref()
                        .ok()
                        .and_then(|report| activity_outcome_in(i18n::locale(cx), operation, report))
                        .unwrap_or(MaintenanceOutcome::Failed);
                    let (mut state, mut words) = match outcome {
                        MaintenanceOutcome::Complete => {
                            item.label = match operation {
                                Recheck => "Voice recheck finished".into(),
                                Summarise => "Bulk summary finished".into(),
                                Rebuild => "Index rebuilt".into(),
                                Retention => "Retention finished".into(),
                                _ => item.kind.completed_label(&item.label),
                            };
                            (ActivityState::DoneRecently, "Finished".into())
                        }
                        MaintenanceOutcome::Partial(title, reason) => {
                            item.label = title.into();
                            (ActivityState::DoneWithProblems, reason)
                        }
                        MaintenanceOutcome::Failed => {
                            item.label = match operation {
                                Recheck => "Voice recheck failed".into(),
                                Summarise => "Bulk summary failed".into(),
                                Retention => "Retention failed".into(),
                                Rebuild => "Index rebuild failed".into(),
                                _ => item.kind.failed_label(&item.label),
                            };
                            (ActivityState::Failed, "Finished with problems".into())
                        }
                    };
                    if let Some((kind, receipt)) =
                        answer.as_ref().ok().and_then(follow_up_retention)
                    {
                        if state == ActivityState::DoneRecently {
                            words = receipt;
                            if kind == StatusKind::Attention {
                                state = ActivityState::DoneWithProblems;
                                item.label.push_str(" · retention needs attention");
                            }
                        } else {
                            words.push('\n');
                            words.push_str(&receipt);
                        }
                    }
                    item.state = state;
                    item.progress.words = words;
                    item.expires_at = Some(broscribe_core::activity::done_today_expiry(
                        broscribe_core::schema::now(),
                    ));
                    activity.update(cx, |feed, cx| {
                        feed.set_local_items_with_details(
                            operation.id(),
                            vec![item],
                            details.clone(),
                            cx,
                        )
                    });
                }
            });
            let _ = this.update(cx, |this, cx| {
                if operation.is_agent() {
                    this.apply_agent_maintenance_outcome(&request, answer);
                } else {
                    let result = answer
                        .map_err(|error| maintenance_error_in(i18n::locale(cx), &error))
                        .and_then(|value| this.maintenance_result(&request, &value, cx));
                    match result {
                        Ok(feedback) => {
                            this.maintenance.feedback.insert(operation, feedback);
                            if let Some(details) = details {
                                this.maintenance
                                    .retention_details
                                    .insert(operation, details);
                            }
                            if operation == Retention
                                && this.window_page == Some(SettingsPage::Storage)
                            {
                                this.retention_result_scroll.set_offset(gpui::point(
                                    gpui::Pixels::ZERO,
                                    gpui::Pixels::ZERO,
                                ));
                                this.maintenance.reveal_retention_receipt = true;
                            }
                        }
                        Err(reason) => this.maintenance_failed(operation, reason, cx),
                    }
                }
                if matches!(operation, AgentRestart | AgentStart | AgentStop) {
                    // A failed lifecycle command may have changed the process.
                    this.reload_agent_status(cx);
                }
                if matches!(
                    operation,
                    Recheck | Summarise | Retention | Rebuild | Repair
                ) {
                    this.state.update(cx, AppState::refresh_all);
                    if operation == Retention {
                        this.measure_disk_use(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_agent_maintenance_outcome(
        &mut self,
        request: &Request,
        answer: std::result::Result<Value, CliError>,
    ) {
        let operation = request.operation();
        let value = match answer {
            Ok(value) => value,
            Err(error) => {
                self.agent_maintenance_failed(operation, AgentFailureCause::Detail(error));
                return;
            }
        };
        match request {
            Request::AgentStatus => match AgentStatusSnapshot::from_cli(&value) {
                Some(state) => {
                    self.maintenance.agent = Some(state);
                    self.maintenance.agent_feedback.remove(&AgentStatus);
                }
                None => {
                    self.agent_maintenance_failed(AgentStatus, AgentFailureCause::UnexpectedAnswer)
                }
            },
            Request::AgentStart | Request::AgentRestart => {
                match AgentStatusSnapshot::from_cli(&value) {
                    Some(state) => {
                        self.maintenance.agent = Some(state.clone());
                        self.maintenance
                            .agent_feedback
                            .insert(operation, vec![AgentFeedback::Snapshot(state)]);
                    }
                    None => self
                        .agent_maintenance_failed(operation, AgentFailureCause::UnexpectedAnswer),
                }
            }
            Request::AgentStop => {
                if value["running"].as_bool() == Some(false) {
                    self.maintenance.agent = Some(AgentStatusSnapshot::Stopped);
                    self.maintenance
                        .agent_feedback
                        .insert(AgentStop, vec![AgentFeedback::Stopped]);
                } else {
                    self.agent_maintenance_failed(AgentStop, AgentFailureCause::UnexpectedAnswer);
                }
            }
            _ => unreachable!("non-agent request in apply_agent_maintenance_outcome"),
        }
    }

    fn agent_maintenance_failed(&mut self, operation: Operation, cause: AgentFailureCause) {
        if operation == AgentStatus {
            self.maintenance.agent = None;
        }
        self.maintenance
            .agent_feedback
            .insert(operation, vec![AgentFeedback::Failed { operation, cause }]);
    }

    fn maintenance_failed(&mut self, operation: Operation, reason: String, cx: &mut Context<Self>) {
        if operation == AgentStatus {
            self.maintenance.agent = None;
        }
        self.maintenance.feedback.insert(
            operation,
            vec![(
                StatusKind::Failed,
                failure_text(operation.failed_in(i18n::locale(cx)), &reason, ""),
            )],
        );
        cx.notify();
    }

    fn maintenance_result(
        &mut self,
        request: &Request,
        value: &Value,
        cx: &mut Context<Self>,
    ) -> Result<Feedback, String> {
        let locale = i18n::locale(cx);
        let missing_answer = || i18n::t_in(locale, Key::CommonCommandUnexpectedAnswer).to_owned();
        let (kind, words) = match request {
            Request::Doctor => return doctor_feedback(value).ok_or_else(missing_answer),
            Request::LibraryCheck => {
                return library_feedback(value, crate::i18n::locale(cx)).ok_or_else(missing_answer);
            }
            Request::Recheck => recheck_feedback(value).ok_or_else(missing_answer)?,
            Request::Summarise => {
                let (done, queued, failed, skipped) =
                    summarise_counts(value).ok_or_else(missing_answer)?;
                (
                    completion_kind(failed > 0),
                    format!(
                        "Summarised {done} · Queued {queued} · Summaries already saved {skipped} · Failed {failed}."
                    ),
                )
            }
            Request::Retention(_) => retention_feedback(value).ok_or_else(missing_answer)?,
            Request::Repair(scopes) => {
                return repair_result_feedback_in(locale, scopes, value).ok_or_else(missing_answer);
            }
            Request::Rebuild => return rebuild_feedback(value).ok_or_else(missing_answer),
            Request::Diagnostics => {
                // Only the CLI's deliberately redacted support report goes to the clipboard.
                let report = serde_json::to_string_pretty(value).map_err(|_| missing_answer())?;
                cx.write_to_clipboard(ClipboardItem::new_string(report));
                (StatusKind::Done, "Diagnostics copied.".into())
            }
            Request::AgentStatus
            | Request::AgentStart
            | Request::AgentRestart
            | Request::AgentStop => {
                unreachable!("agent requests use apply_agent_maintenance_outcome")
            }
        };
        let mut feedback = vec![(kind, words)];
        if matches!(request, Request::Summarise | Request::Recheck) {
            feedback.extend(follow_up_retention(value));
        }
        Ok(feedback)
    }
}

fn follow_up_retention(value: &Value) -> Option<(StatusKind, String)> {
    retention_feedback(value.get("retention")?)
}

fn completion_kind(incomplete: bool) -> StatusKind {
    if incomplete {
        StatusKind::Attention
    } else {
        StatusKind::Done
    }
}

fn summarise_counts(value: &Value) -> Option<(usize, usize, usize, u64)> {
    Some((
        value["enriched"].as_array()?.len(),
        value["queued"].as_array()?.len(),
        value["failed"].as_array()?.len(),
        value["skipped_existing"].as_u64()?,
    ))
}

fn recheck_feedback(value: &Value) -> Option<(StatusKind, String)> {
    let skipped_busy = value["total"]["skipped_busy"].as_u64()?;
    let changed = value["total"]["skipped_preview_changed"]
        .as_u64()
        .unwrap_or(0);
    let mut words = recheck_counts(value)?;
    if changed > 0 {
        words.push_str(&format!(
            "   ·   Meetings changed since preview · {changed}"
        ));
    }
    Some((completion_kind(skipped_busy > 0 || changed > 0), words))
}

fn retention_feedback(value: &Value) -> Option<(StatusKind, String)> {
    let mut words = counts(
        value,
        &[
            ("recordings", "Recordings deleted"),
            ("enrollment_files_removed", "Kept voice readings deleted"),
            ("leftovers_removed", "Leftover recording files removed"),
            ("due_dates_updated", "Deletion dates refreshed"),
            ("kept_for_live_jobs", "Due recordings held by jobs"),
        ],
    )?;
    if let Some(kept) = value["recordings_left_in_place"]
        .as_u64()
        .filter(|n| *n > 0)
    {
        words.push_str(&format!("   ·   Recordings left in place · {kept}"));
    }
    let waiting = value["pending"].as_array().map_or(0, Vec::len) as u64;
    let unreadable = value["unreadable"].as_u64()? > 0 || waiting > 0;
    if waiting > 0 {
        words.push_str(&format!(
            ". {} for attention. Check Activity for the available actions.",
            crate::ui::format::count(waiting, "removal waits", "removals wait"),
        ));
    } else if unreadable {
        words.push_str(". Some library entries could not be checked.");
    }
    let stop = retention_stop(value);
    if let Some(reason) = &stop {
        words.push_str(&format!("\n{reason}"));
    }
    for (title, items) in retention_left_in_place(value) {
        let label = title.map_or_else(|| LEFTOVER_CLEANUP.into(), |title| format!("“{title}”"));
        words.push_str(&format!("\n{label} · {}", items.words));
    }
    Some((
        completion_kind(stop.is_some() || unreadable || value["kept_for_live_jobs"].as_u64()? > 0),
        words,
    ))
}

fn retention_stop(value: &Value) -> Option<String> {
    let stop = retention_interruption(value)?;
    Some(stop.reason.message(
        stop.changed_target.as_deref(),
        stop.untouched_targets.iter().map(String::as_str),
    ))
}

fn retention_interruption(value: &Value) -> Option<broscribe_core::retention::Interruption> {
    serde_json::from_value(value.get("interruption")?.clone()).ok()
}

fn retention_details(value: &Value) -> Option<String> {
    let mut details: Vec<_> = retention_left_in_place(value)
        .map(|(title, items)| {
            let title = title.as_deref().unwrap_or(LEFTOVER_CLEANUP);
            format!("{title}\n{}", items.details)
        })
        .collect();
    if let Some(stop) = retention_interruption(value) {
        details.extend(
            value["deleted"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| item["meeting_id"].as_str())
                .map(|id| format!("Processed {id}.")),
        );
        details.extend(retention_stop(value));
        details.extend(stop.details());
    }
    (!details.is_empty()).then(|| details.join("\n\n"))
}

const LEFTOVER_CLEANUP: &str = "Leftover cleanup";

fn retention_left_in_place(
    value: &Value,
) -> impl Iterator<Item = (Option<String>, LeftInPlace)> + '_ {
    value["deleted"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, recording)| {
            let mut items = LeftInPlace::read(recording)?;
            if recording["recording_outcome"] == "left_in_place" {
                let saved = broscribe_core::retention::RETAINED_RECORDING_SAVED;
                items.words.push_str(&format!(" {saved}"));
                items.details.push_str(&format!("\n{saved}"));
            }
            let title = recording["title"]
                .as_str()
                .filter(|title| !title.trim().is_empty())
                .map_or_else(|| format!("Recording {}", index + 1), str::to_owned);
            Some((Some(title), items))
        })
        .chain(LeftInPlace::read(value).map(|items| (None, items)))
}

fn rebuild_feedback(value: &Value) -> Option<Feedback> {
    let words = counts(
        value,
        &[
            ("meetings", "Meetings indexed"),
            ("people", "People indexed"),
            ("vectors_pruned", "Unused search vectors removed"),
        ],
    )?;
    let skipped = value["skipped"].as_array()?.len();
    let mut feedback = vec![(
        completion_kind(skipped > 0),
        format!("Search index rebuilt. {words}"),
    )];
    if skipped > 0 {
        feedback.push((
            StatusKind::Attention,
            format!(
                "{} could not be indexed.",
                crate::ui::format::count(skipped as u64, "library file", "library files")
            ),
        ));
    }
    if value["vectors_error"].is_string() {
        feedback.push((
            StatusKind::Attention,
            "Search by meaning could not be updated.".into(),
        ));
    } else if let Some(vectors) = value["vectors"].as_object() {
        let pending = vectors.get("pending")?.as_u64()?;
        let embedded = vectors.get("embedded")?.as_u64()?;
        let stale = vectors.get("stale")?.as_u64()?;
        feedback.push((
            completion_kind(stale > 0),
            format!("Search by meaning · {embedded} of {pending} missing vectors saved. Text changed during computation for {stale}."),
        ));
    }
    Some(feedback)
}

fn maintenance_error_in(locale: Locale, error: &CliError) -> String {
    if error.code == "retention_policy_changed" {
        i18n::t_in(locale, Key::FeedbackSettingsRetentionChanged).into()
    } else {
        error.user_text_in(locale)
    }
}

fn doctor_feedback(value: &Value) -> Option<Feedback> {
    let rows = value["checks"].as_array()?;
    rows.iter()
        .map(|check| {
            let name = check["check"].as_str()?.replace('_', " ");
            let (kind, status) = match check["state"].as_str()? {
                "ok" => (StatusKind::Done, "Passed"),
                "unknown" => (StatusKind::Attention, "Could not verify"),
                "problem" if check["required"].as_bool()? => {
                    (StatusKind::Failed, "Needs attention")
                }
                "problem" => (StatusKind::Attention, "Needs attention"),
                _ => return None,
            };
            // The doctor detail can include local paths and integrations. Keep
            // Settings check feedback to the check and its assessed state.
            Some((kind, format!("{name} · {status}")))
        })
        .collect()
}

fn library_feedback(value: &Value, locale: crate::i18n::Locale) -> Option<Feedback> {
    let clean = value["clean"].as_bool()?;
    let mut lines = vec![if clean {
        (
            StatusKind::Done,
            "Library check found no pending or unreadable entries.".into(),
        )
    } else {
        (
            StatusKind::Attention,
            "Some library entries need attention.".into(),
        )
    }];
    let groups = [
        (
            "index",
            "Search index",
            &[
                ("meetings", "Pending meetings"),
                ("people", "Pending people"),
            ][..],
        ),
        (
            "lifecycle",
            "Library files",
            &[
                ("pending_deletions", "Unfinished deletions"),
                ("orphan_temp_files", "Leftover temporary files"),
                ("pending_discards", "Unfinished discards"),
                ("unpublished_meetings", "Unpublished meetings"),
                ("unidentified_folders", "Unidentified folders"),
                ("unaccounted_staged", "Unaccounted staged folders"),
                ("unreadable_deletion_markers", "Unreadable deletion records"),
            ][..],
        ),
        (
            "identity",
            "Voice data",
            &[
                ("unusable_samples", "Unusable samples"),
                ("unreadable_voiceprints", "Unreadable voice profiles"),
                ("unreadable_live_sidecars", "Unreadable live voice records"),
            ][..],
        ),
        (
            "retention",
            "Retention",
            &[
                ("due_deletions", "Due recordings"),
                ("unreadable_meetings", "Unreadable meetings"),
                ("unreadable_jobs", "Unreadable jobs"),
            ][..],
        ),
    ];
    for (key, label, fields) in groups {
        if let Some(words) = counts(&value[key], fields) {
            lines.push((StatusKind::Info, words));
        } else {
            lines.push((StatusKind::Attention, format!("{label} · Could not check")));
        }
    }
    if value["index"]["rebuild"].as_bool() == Some(true) {
        lines.push((
            StatusKind::Attention,
            "The search index needs a rebuild.".into(),
        ));
    } else {
        use crate::i18n::{Key, t_in};
        let index = &value["index"];
        if index["backfill_pending"] == true && index["profile_backfill"] != false {
            lines.push((
                StatusKind::Attention,
                t_in(locale, Key::SettingsRepairProfilesPending).into(),
            ));
        }
        if index["manual_actions"] == true {
            lines.push((
                StatusKind::Attention,
                t_in(locale, Key::SettingsRepairManualActions).into(),
            ));
        }
    }
    if value["queue"]["error"].is_string() {
        lines.push((
            StatusKind::Attention,
            "The queue could not be checked.".into(),
        ));
    }
    Some(lines)
}

fn repair_result_feedback_in(
    locale: Locale,
    scopes: &[RepairScope],
    value: &Value,
) -> Option<Feedback> {
    let mut feedback = Vec::new();
    if value["status"] == "partly_done" && scopes != [RepairScope::Deletions] {
        feedback.push((
            StatusKind::Attention,
            i18n::t_in(locale, Key::FeedbackSettingsRepairPartial).into(),
        ));
    }
    for &scope in scopes {
        feedback.push(repair_feedback_in(locale, scope, value)?);
    }
    Some(feedback)
}

const TEMP_REPAIR_COUNTS: [(&str, &str); 2] = [
    ("removed", "Temporary files removed"),
    ("orphan_temp_files", "Leftover files"),
];
const IDENTITY_REPAIR_COUNTS: [(&str, &str); 2] = [
    ("samples_removed", "Unusable samples removed"),
    ("rechecks_requested", "Rechecks requested"),
];

fn partial_counts(value: &Value, fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .filter_map(|(key, label)| Some(format!("{label} · {}", value[*key].as_u64()?)))
        .collect::<Vec<_>>()
        .join("   ·   ")
}

const INDEX_REPAIR_COUNTS: [(&str, &str); 3] = [
    ("meetings", "Meetings updated"),
    ("people", "People updated"),
    ("skipped", "Files skipped"),
];
const INDEX_REBUILD_COUNTS: [(&str, &str); 3] = [
    ("meetings", "Meetings indexed"),
    ("people", "People indexed"),
    ("skipped", "Files skipped"),
];

fn repaired_index_counts(
    result: &Value,
) -> (
    &Value,
    &'static str,
    &'static [(&'static str, &'static str)],
) {
    let repaired = &result["repaired"];
    if repaired["rebuilt"].is_null() {
        (
            repaired,
            "Search index repair finished.",
            &INDEX_REPAIR_COUNTS,
        )
    } else {
        (
            &repaired["rebuilt"],
            "Search index rebuilt.",
            &INDEX_REBUILD_COUNTS,
        )
    }
}

/// The CLI uses the same preview_changed code for independent repair
/// scopes. Interpret only its fixed index messages and never echo file data.
fn repair_preview_change_in(
    locale: Locale,
    scope: RepairScope,
    result: &Value,
    message: &str,
) -> String {
    let key = match (scope, message) {
        (RepairScope::Identity, _) if result["person_id"].is_string() => {
            let name = result["person_name"]
                .as_str()
                .unwrap_or_else(|| i18n::t_in(locale, Key::FeedbackSettingsSomeone));
            let name = broscribe_core::render::NameStyle::Plain.apply(name);
            return i18n::fmt_in(
                locale,
                Key::FeedbackSettingsVoiceChanged,
                &[("name", &name)],
            );
        }
        (
            RepairScope::Identity,
            "The Search destination for speaker rechecks changed since the preview.",
        ) => Key::FeedbackSettingsRepairSearch,
        (RepairScope::Index, "The search index now needs a full rebuild.") => {
            Key::FeedbackSettingsRepairFull
        }
        (RepairScope::Index, "The search index now needs an upgrade backfill.") => {
            Key::FeedbackSettingsRepairUpgrade
        }
        (RepairScope::Index, "Imported recordings now need index repair.") => {
            Key::FeedbackSettingsRepairImports
        }
        (RepairScope::Index, "Manual actions now need index repair.") => {
            Key::FeedbackSettingsRepairActions
        }
        (RepairScope::Index, "More meetings or people need index repair since the preview.") => {
            Key::FeedbackSettingsRepairMore
        }
        (RepairScope::Index, "A meeting the preview would skip can now be read.") => {
            Key::FeedbackSettingsRepairReadable
        }
        (RepairScope::Index, "Manual actions changed since the preview.") => {
            Key::FeedbackSettingsRepairActionsChanged
        }
        (RepairScope::Index, "Meeting and person files changed since the preview.") => {
            Key::FeedbackSettingsRepairBothChanged
        }
        (RepairScope::Index, "Meeting files changed since the preview.") => {
            Key::FeedbackSettingsRepairMeetingsChanged
        }
        (RepairScope::Index, "Person files changed since the preview.") => {
            Key::FeedbackSettingsRepairPeopleChanged
        }
        _ => {
            return CliError::answered(broscribe_core::confirmation::CHANGED_CODE, message)
                .user_text_in(locale);
        }
    };
    i18n::t_in(locale, key).to_owned()
}

fn repair_feedback_in(
    locale: Locale,
    scope: RepairScope,
    value: &Value,
) -> Option<(StatusKind, String)> {
    let result = &value["scopes"][scope.key()];
    if let Some(status @ ("preview_changed" | "failed")) = result["status"].as_str() {
        let message = result["message"].as_str()?;
        let cause = if status == broscribe_core::confirmation::CHANGED_CODE {
            repair_preview_change_in(locale, scope, result, message)
        } else {
            CliError::answered(result["code"].as_str().unwrap_or(status), message)
                .user_text_in(locale)
        };
        let mut words = format!("{} · {cause}", scope.label_in(locale));
        let completed = match scope {
            RepairScope::Index => {
                let (report, _, fields) = repaired_index_counts(result);
                let mut completed = partial_counts(report, fields);
                if let Some(removed) = result["repaired"]["removed"].as_u64().filter(|n| *n > 0) {
                    if !completed.is_empty() {
                        completed.push_str("   ·   ");
                    }
                    completed.push_str(&format!("Index entries removed · {removed}"));
                }
                completed
            }
            RepairScope::Temps => partial_counts(result, &TEMP_REPAIR_COUNTS),
            RepairScope::Deletions => String::new(),
            RepairScope::Identity => partial_counts(result, &IDENTITY_REPAIR_COUNTS),
        };
        if !completed.is_empty() {
            words.push_str(&format!(" {completed}."));
        }
        return Some((
            if status == "preview_changed" {
                StatusKind::Attention
            } else {
                StatusKind::Failed
            },
            words,
        ));
    }
    let (label, counts, incomplete) = match scope {
        RepairScope::Index => {
            let (report, label, fields) = repaired_index_counts(result);
            let mut words = counts(report, fields)?;
            if result["narrowed_since_preview"] == true {
                words.push_str(". Less index work was needed than the preview showed.");
            }
            return Some((
                completion_kind(report["skipped"].as_u64()? > 0),
                format!("{label} {words}"),
            ));
        }
        RepairScope::Temps => (
            "Temporary file cleanup finished.",
            counts(result, &TEMP_REPAIR_COUNTS),
            result["orphan_temp_files"].as_u64()? > 0,
        ),
        RepairScope::Deletions => {
            result["pending"].as_u64()?;
            return Some((StatusKind::Done, "Checked for unfinished deletions.".into()));
        }
        RepairScope::Identity => {
            let mut words = counts(result, &IDENTITY_REPAIR_COUNTS)?;
            let waiting = result["rechecks_requested"].as_u64()? > 0
                && value["agent_notified"].as_bool() == Some(false);
            if waiting {
                words.push_str(". Rechecks are queued and wait for a worker.");
            }
            ("Voice sample repair finished.", Some(words), waiting)
        }
    };
    Some((completion_kind(incomplete), format!("{label} {}", counts?)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn r50_retention_stop_describes_the_recordings_left_untouched() {
        let report = json!({"interruption": {
            "reason": "target_changed",
            "changed_target": "recording:m-000002",
            "untouched_targets": ["recording:m-000001"]
        }});
        assert_eq!(
            retention_stop(&report).as_deref(),
            Some(
                "Retention stopped because a recording changed since the preview. 1 other recording was left untouched. Preview again to continue."
            )
        );
    }

    #[test]
    fn r50_retention_stop_describes_saved_voice_readings() {
        let report = json!({"interruption": {
            "reason": "target_changed",
            "changed_target": "readings:p-000001",
            "untouched_targets": ["readings:p-000002", "recording:m-000001"]
        }});
        assert_eq!(
            retention_stop(&report).as_deref(),
            Some(
                "Retention stopped because saved voice readings changed since the preview. 2 other planned removals were left untouched. Preview again to continue."
            )
        );
    }

    #[test]
    fn r37_retention_result_names_files_left_in_place_per_recording() {
        let report = json!({
            "recordings": 0, "recordings_left_in_place": 2,
            "enrollment_files_removed": 0, "leftovers_removed": 0,
            "due_dates_updated": 0, "kept_for_live_jobs": 0, "unreadable": 0,
            "deleted": [
                {"meeting_id": "m-00000a", "title": "Synthetic check-in",
                 "left_in_place": [{"path": "/private/a/one.wav", "reason": "shared"}]},
                {"meeting_id": "m-00000b", "title": "Synthetic planning",
                 "left_in_place": [{"path": "/private/b/two.wav", "reason": "changed"}]}
            ]
        });
        assert!(retention_has_work(&report));
        assert_eq!(retention_left_in_place(&report).count(), 2);
        let (_, words) = retention_feedback(&report).unwrap();
        for name in [
            "Recordings deleted · 0",
            "Recordings left in place · 2",
            "Synthetic check-in",
            "Synthetic planning",
            "one.wav",
            "two.wav",
            "left in place",
        ] {
            assert!(words.contains(name), "{words}");
        }
        assert!(!words.contains("/private"), "{words}");
    }

    #[test]
    fn r74_storage_reports_backup_left_during_leftover_cleanup() {
        let report = json!({
            "recordings": 0, "enrollment_files_removed": 0, "leftovers_removed": 1,
            "due_dates_updated": 0, "kept_for_live_jobs": 0, "unreadable": 0,
            "deleted": [],
            "left_in_place": [{ "path": "/synthetic/meeting/backup.wav", "reason": "unlisted" }]
        });
        let (_, words) = retention_feedback(&report).unwrap();
        assert!(words.contains("backup.wav"), "{words}");
        assert!(!words.contains("“Leftover cleanup”"), "{words}");
        let details = retention_details(&report).unwrap();
        assert!(
            details.contains("/synthetic/meeting/backup.wav"),
            "{details}"
        );
        assert_eq!(retention_left_in_place(&report).count(), 1);
    }

    #[test]
    fn r12_maintenance_activity_keeps_partial_results_distinct_from_failures() {
        let report = json!({
            "meetings": 2, "people": 1, "vectors_pruned": 0, "skipped": ["synthetic-file"]
        });
        assert!(matches!(
            activity_outcome_in(Locale::EnUs, Rebuild, &report),
            Some(MaintenanceOutcome::Partial(
                "Index rebuilt · some updates skipped",
                _
            ))
        ));
        let report = json!({
            "enriched": [], "queued": [{"job_id": "synthetic-job"}],
            "failed": [{"meeting_id": "synthetic"}], "skipped_existing": 0
        });
        assert!(matches!(
            activity_outcome_in(Locale::EnUs, Summarise, &report),
            Some(MaintenanceOutcome::Partial(
                "Bulk summary finished · some meetings failed",
                _
            ))
        ));
        let report = json!({
            "enriched": [], "queued": [],
            "failed": [{"meeting_id": "synthetic"}], "skipped_existing": 0
        });
        assert!(matches!(
            activity_outcome_in(Locale::EnUs, Summarise, &report),
            Some(MaintenanceOutcome::Failed)
        ));
        let report = json!({"total": {
            "auto_named": 2, "suggested": 0, "demoted": 0, "cleared": 0, "skipped_busy": 1
        }});
        assert!(matches!(
            activity_outcome_in(Locale::EnUs, Recheck, &report),
            Some(MaintenanceOutcome::Partial(
                "Voice recheck finished · some meetings skipped",
                _
            ))
        ));
    }

    #[test]
    fn repair_feedback_reports_listing_even_when_removals_remain_pending() {
        let report = json!({
            "status": "done",
            "scopes": { "deletions": {"status": "done", "finished": 0, "pending": 2} },
        });
        let feedback =
            repair_result_feedback_in(Locale::EnUs, &[RepairScope::Deletions], &report).unwrap();
        assert_eq!(
            feedback,
            [(StatusKind::Done, "Checked for unfinished deletions.".into())]
        );
    }

    #[test]
    fn repair_feedback_keeps_finished_scopes_when_the_index_preview_changes() {
        let report = json!({
            "status": "partly_done", "agent_notified": false,
            "scopes": {
                "temps": {"status": "done", "removed": 1, "orphan_temp_files": 0},
                "deletions": {"status": "done", "finished": 0, "pending": 0},
                "identity": {"status": "done", "samples_removed": 1, "rechecks_requested": 1},
                "index": {"status": "preview_changed", "message": "Meeting files changed since the preview."},
            },
        });
        let feedback = repair_result_feedback_in(Locale::EnUs, &RepairScope::ALL, &report).unwrap();
        assert_eq!(
            feedback[0],
            (StatusKind::Attention, "Library repair partly done.".into())
        );
        assert_eq!(feedback[1].0, StatusKind::Attention);
        assert!(
            feedback[1]
                .1
                .contains("Meeting files changed since the preview")
        );
        for locale in [Locale::PtBr, Locale::FrFr] {
            let (kind, words) = repair_feedback_in(locale, RepairScope::Index, &report).unwrap();
            assert_eq!(kind, StatusKind::Attention);
            assert!(words.starts_with(RepairScope::Index.label_in(locale)));
            assert!(words.contains(i18n::t_in(
                locale,
                Key::FeedbackSettingsRepairMeetingsChanged
            )));
            assert!(!words.contains(i18n::t_in(locale, Key::FeedbackCauseVoiceChanged)));
        }
        assert_eq!(feedback[2].0, StatusKind::Done);
        assert!(feedback[2].1.contains("Temporary files removed · 1"));
        assert_eq!(feedback[3].0, StatusKind::Done);
        assert_eq!(feedback[3].1, "Checked for unfinished deletions.");
        assert!(
            feedback[4]
                .1
                .contains("Rechecks are queued and wait for a worker")
        );
    }

    #[test]
    fn integ15_index_preview_discloses_unreadable_meetings() {
        let request = Request::Repair(vec![RepairScope::Index]);
        let mut answer = json!({
            "dry_run": true,
            "scopes": {"index": {"pending": {
                "rebuild": false, "meetings": ["m-0000a1"], "people": [],
                "skipped_meetings": ["m-0000a1"]
            }}}
        });
        let has_line = |answer: &Value, expected: &str| {
            assert!(
                preview_spec(&request, answer)
                    .unwrap()
                    .changes
                    .iter()
                    .any(|(_, words)| words == expected)
            );
        };
        has_line(&answer, "1 meeting can't be read and stays pending.");
        has_line(
            &answer,
            "Check pending index entries for 1 meeting and 0 people. Entries whose files are gone are removed. If a rebuild becomes necessary, it replaces the index and prunes unused search vectors.",
        );
        answer["scopes"]["index"]["pending"]["skipped_meetings"] = json!(["m-0000a1", "m-0000a2"]);
        has_line(&answer, "2 meetings can't be read and stay pending.");
    }

    #[test]
    fn index_preview_counts_pending_profiles_once_during_an_upgrade() {
        use crate::i18n::Locale;
        let request = Request::Repair(vec![RepairScope::Index]);
        let mut answer = json!({
            "dry_run": true,
            "scopes": {"index": {"pending": {
                "rebuild": false, "meetings": ["m-0000a1"], "people": ["p-0000a1"],
                "backfill_pending": true, "backfill_people": 2
            }}}
        });
        for (locale, profiles, meetings) in [
            (Locale::EnUs, "2 profiles", "1 meeting"),
            (Locale::FrFr, "2 profils", "1 réunion"),
            (Locale::PtBr, "2 perfis", "1 reunião"),
        ] {
            let spec = preview_spec_in(&request, &answer, locale).unwrap();
            let text = &spec.changes[0].1;
            assert!(text.contains(profiles) && text.contains(meetings), "{text}");
        }
        let pending = &mut answer["scopes"]["index"]["pending"];
        pending["manual_actions"] = json!(true);
        let both = preview_spec(&request, &answer).unwrap();
        assert!(
            both.changes
                .iter()
                .any(|(id, _)| id.to_string() == "settings-repair-manual-actions")
        );
        assert!(
            both.changes
                .iter()
                .any(|(id, _)| id.to_string() == "settings-repair-index")
        );
        answer["scopes"]["index"]["pending"]["backfill_people"] = Value::Null;
        assert!(preview_spec(&request, &answer).is_err());
        answer["scopes"]["index"]["pending"] = json!({
            "rebuild": false, "meetings": [], "people": [], "backfill_pending": true,
            "profile_backfill": false, "manual_actions": true
        });
        let spec = preview_spec_in(&request, &answer, Locale::FrFr).unwrap();
        assert!(spec.changes[0].1.contains("actions manuelles"));
        assert!(
            !spec
                .changes
                .iter()
                .any(|(id, _)| id.to_string() == "settings-repair-index")
        );
    }

    #[test]
    fn integ15_identity_repair_feedback_names_the_person() {
        let mut report = json!({"scopes": {"identity": {
            "status": "preview_changed",
            "code": "preview_changed",
            "message": "Voice samples for profile p-0000a1 changed or are unavailable since the preview.",
            "person_id": "p-0000a1",
            "person_name": "Avery Example",
        }}});
        let (_, words) = repair_feedback_in(Locale::EnUs, RepairScope::Identity, &report).unwrap();
        assert!(
            words.contains("Voice samples for Avery Example changed"),
            "{words}"
        );
        assert!(!words.contains("p-0000a1"), "{words}");
        report["scopes"]["identity"]["person_name"] = Value::Null;
        let (_, words) = repair_feedback_in(Locale::EnUs, RepairScope::Identity, &report).unwrap();
        assert!(
            words.contains("Voice samples for a person changed"),
            "{words}"
        );
        assert!(!words.contains("p-0000a1"), "{words}");
    }

    #[test]
    fn r11_repair_feedback_keeps_counts_when_verification_fails_within_a_scope() {
        let report = json!({
            "status": "partly_done",
            "scopes": {
                "temps": {"status": "failed", "code": "io", "message": "Synthetic diagnostic failure", "removed": 3},
                "index": {"status": "failed", "code": "io", "message": "Synthetic health read failure",
                          "repaired": {"meetings": 0, "people": 0, "removed": 0, "skipped": 0,
                                       "rebuilt": {"meetings": 4, "people": 2, "skipped": 1}}},
            },
        });
        let feedback = repair_result_feedback_in(
            Locale::EnUs,
            &[RepairScope::Temps, RepairScope::Index],
            &report,
        )
        .unwrap();
        assert_eq!(feedback[0].0, StatusKind::Attention);
        for (kind, words) in &feedback[1..] {
            assert_eq!(*kind, StatusKind::Failed);
            assert!(words.contains("couldn't read or write a file"), "{words}");
        }
        assert!(
            feedback[1].1.contains("Temporary files removed · 3"),
            "{feedback:?}"
        );
        for count in [
            "Meetings indexed · 4",
            "People indexed · 2",
            "Files skipped · 1",
        ] {
            assert!(feedback[2].1.contains(count), "{feedback:?}");
        }
    }

    #[test]
    fn index_repair_reports_the_rebuild_counts_and_flags_skipped_files() {
        let rebuilt = json!({ "scopes": { "index": { "narrowed_since_preview": true, "repaired": {
            "rebuilt": { "meetings": 1, "people": 2, "skipped": 1 },
            "meetings": 0, "people": 0, "removed": 0, "skipped": 0,
        } } } });
        let (status, words) =
            repair_feedback_in(Locale::EnUs, RepairScope::Index, &rebuilt).unwrap();
        assert!(matches!(status, StatusKind::Attention));
        assert!(words.contains("Meetings indexed · 1"));
        assert!(words.contains("People indexed · 2"));
        assert!(words.contains("Files skipped · 1"));
        assert!(words.contains("Less index work was needed than the preview showed"));
    }

    #[test]
    fn voice_recheck_discloses_newly_due_recordings_and_background_search_requests() {
        let answer = json!({
            "dry_run": true,
            "total": { "auto_named": 2, "suggested": 3, "demoted": 1, "cleared": 0, "skipped_busy": 4 },
            "after_save": {
                "remote_search_provider": "Example Search",
                "retention": {
                    "dry_run": true, "policy": "processed-and-named", "recordings": 0,
                    "kept_for_live_jobs": 2, "leftovers_removed": 0, "due_dates_updated": 0,
                    "enrollment_files_removed": 0, "unreadable": 0,
                    "unreadable_people": 0, "unreadable_jobs": 0,
                    "pending": [{
                        "title": "Project check-in",
                        "summary": "A file couldn't be read.",
                        "advice": "Move the listed items, then choose Try again.",
                    }],
                },
            },
        });
        let spec = preview_spec(&Request::Recheck, &answer).unwrap();
        assert!(spec.irreversible);
        assert!(
            spec.goes[0]
                .1
                .contains("after transcription, once every speaker is named")
        );
        assert!(spec.goes.iter().any(|(id, words)| {
            *id == gpui::ElementId::from("settings-follow-up-held")
                && words == "2 busy recordings could also be deleted within about 6 hours after their jobs finish while BroScribe Agent is running, if still due."
        }));
        assert!(spec.stays.iter().any(|(_, words)| {
            words == "Waiting for attention — Project check-in: A file couldn't be read. Move the listed items, then choose Try again."
        }));
        assert!(
            spec.changes
                .iter()
                .any(|(_, words)| words.contains("make a recording due during this recheck"))
        );
        assert!(spec.changes.iter().any(|(_, words)| {
            words.contains("transcript text from meetings changed by the recheck to Example Search")
        }));
        let (kind, words) = recheck_feedback(&answer).unwrap();
        assert_eq!(kind, StatusKind::Attention);
        assert!(words.contains("Busy meetings skipped · 4"));
        let mut applied = answer;
        applied["total"]["skipped_busy"] = 0.into();
        applied["total"]["skipped_preview_changed"] = 2.into();
        let (kind, words) = recheck_feedback(&applied).unwrap();
        assert_eq!(kind, StatusKind::Attention);
        assert!(words.contains("Meetings changed since preview · 2"));
    }

    #[test]
    fn r27_deletion_repair_preview_lists_requests_for_manual_retry() {
        let spec = preview_spec(
            &Request::Repair(vec![RepairScope::Deletions]),
            &json!({
                "dry_run": true, "retention_policy": "days:7", "remote_search_provider": null,
                "scopes": { "deletions": { "pending": 2, "unreadable_deletion_markers": 1 } },
            }),
        )
        .unwrap();
        assert!(spec.goes.is_empty());
        assert!(!spec.irreversible);
        assert_eq!(spec.changes.len(), 1);
        assert!(spec.changes[0].1.contains("Pending removals"));
        assert!(!spec.changes[0].1.contains("Try again"));
    }

    #[test]
    fn repair_discloses_rebuild_deletion_and_queued_recheck_effects() {
        let spec = preview_spec(
            &Request::Repair(vec![RepairScope::Index, RepairScope::Temps, RepairScope::Deletions, RepairScope::Identity]),
            &json!({
                "dry_run": true, "retention_policy": "days:7", "remote_search_provider": "Example Search",
                "scopes": {
                    "index": { "pending": { "rebuild": true, "meetings": [], "people": [] } },
                    "temps": { "orphan_temp_files": 5 },
                    "deletions": { "pending": 2, "unreadable_deletion_markers": 1 },
                    "identity": { "samples_to_remove": 3 },
                },
            }),
        ).unwrap();
        assert!(spec.changes[0].1.contains("prune cached vectors"));
        assert!(spec.changes[1].1.contains("List unfinished deletions"));
        assert!(spec.goes[0].1.contains("interrupted writes"));
        assert!(spec.goes[1].1.contains("Unusable voice samples"));
        assert!(spec.changes[2].1.contains("background speaker rechecks"));
        assert!(
            spec.changes[2]
                .1
                .contains("7 days after the meeting started")
        );
        assert!(spec.changes[3].1.contains("Example Search"));

        let result = json!({ "agent_notified": false, "scopes": {
            "deletions": { "finished": 0, "pending": 1 },
            "temps": { "removed": 4, "orphan_temp_files": 1 },
            "identity": { "samples_removed": 3, "rechecks_requested": 2 }
        }});
        assert_eq!(
            repair_feedback_in(Locale::EnUs, RepairScope::Deletions, &result)
                .unwrap()
                .0,
            StatusKind::Done
        );
        for scope in [RepairScope::Temps, RepairScope::Identity] {
            assert_eq!(
                repair_feedback_in(Locale::EnUs, scope, &result).unwrap().0,
                StatusKind::Attention
            );
        }
        assert!(
            repair_feedback_in(Locale::EnUs, RepairScope::Identity, &result)
                .unwrap()
                .1
                .contains("Rechecks requested · 2")
        );
    }

    #[test]
    fn rebuild_discloses_transcript_sharing_and_reports_partial_index_and_vectors() {
        let spec = preview_spec(
            &Request::Rebuild,
            &json!({
                "dry_run": true, "remote_search_provider": "Example Search"
            }),
        )
        .unwrap();
        assert!(
            spec.warning
                .unwrap()
                .1
                .contains("transcript text from meetings in the library to Example Search")
        );
        assert!(
            spec.changes[0]
                .1
                .contains("Unreadable files stay out of search")
        );
        let lines = rebuild_feedback(&json!({
            "meetings": 2, "people": 1, "vectors_pruned": 6,
            "skipped": [{ "path": "synthetic", "error": "unreadable" }],
            "vectors": { "pending": 3, "embedded": 1, "stale": 2 }, "vectors_error": null,
        }))
        .unwrap();
        assert_eq!(lines[0].0, StatusKind::Attention);
        assert!(lines[0].1.contains("Unused search vectors removed · 6"));
        assert!(lines[1].1.contains("1 library file could not be indexed"));
        assert_eq!(lines[2].0, StatusKind::Attention);
        assert!(lines[2].1.contains("1 of 3 missing vectors saved"));
    }

    #[test]
    fn retention_discloses_held_recordings_and_reports_cleanup_and_date_changes() {
        let preview = json!({
            "dry_run": true, "policy": "keep", "recordings": 0, "bytes": 0,
            "kept_for_live_jobs": 1, "kept_for_live_jobs_bytes": 42,
            "enrollment_files_removed": 0, "leftovers_removed": 1, "due_dates_updated": 2,
            "unreadable": 0, "unreadable_people": 0, "unreadable_jobs": 1,
        });
        let spec =
            preview_spec(&Request::Retention(RetentionPolicy::KeepForever), &preview).unwrap();
        assert!(retention_has_work(&preview));
        assert!(spec.goes[0].1.contains("1 earlier deletion"));
        assert!(
            spec.changes[0]
                .1
                .contains("retention runs again, if still due")
        );
        assert!(spec.changes[1].1.contains("deletion dates for 2 meetings"));
        assert!(spec.changes[2].1.contains("job records could not be read"));
        let (kind, words) = retention_feedback(&preview).unwrap();
        assert_eq!(kind, StatusKind::Attention);
        assert!(words.contains("Leftover recording files removed · 1"));
        assert!(words.contains("Deletion dates refreshed · 2"));
        assert!(words.contains("Due recordings held by jobs · 1"));
        assert!(!retention_has_work(&json!({ "unreadable_jobs": 1 })));
        assert!(retention_has_work(
            &json!({ "pending": [{ "title": "Project check-in" }] })
        ));
    }

    #[test]
    fn maintenance_uses_the_token_from_the_displayed_preview_even_with_local_search() {
        let reply = json!({
            "preview_confirmation": "consequences-shown",
            "remote_search_provider": null,
            "search_confirmation": "local-search-shown",
        });
        for request in [
            Request::Summarise,
            Request::Recheck,
            Request::Retention(RetentionPolicy::KeepForever),
            Request::Repair(vec![RepairScope::Index]),
            Request::Repair(vec![RepairScope::Identity]),
        ] {
            assert_eq!(
                confirmation_args(&request, &reply).unwrap(),
                args(["--expect-preview", "consequences-shown"]),
            );
            assert!(confirmation_args(&request, &Value::Null).is_err());
        }
        assert_eq!(
            confirmation_args(&Request::Rebuild, &reply).unwrap(),
            args(["--expect-search", "local-search-shown"]),
        );
    }

    #[gpui::test]
    fn maintenance_refreshes_retention_before_running(cx: &mut gpui::TestAppContext) {
        use super::super::tests::TestCli;
        use crate::ui::a11y_tree::draw_and_read;
        use crate::ui::kit::dialog_gate::{click, draw};

        for (request, command) in [
            (
                Request::Retention(RetentionPolicy::KeepForever),
                "retention apply",
            ),
            (Request::Summarise, "enrich --all"),
            (Request::Recheck, "identity re-resolve"),
            (
                Request::Repair(vec![RepairScope::Identity, RepairScope::Deletions]),
                "library repair",
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let reply = dir.path().join("preview.json");
            let log = dir.path().join("commands");
            let cli = TestCli::fake({
                let log = log.clone();
                let reply = reply.clone();
                move |req, _| {
                    let full = req.full_joined();
                    crate::test_support::append_log_line(&log, &full);
                    if full.contains("--dry-run") {
                        let bytes = std::fs::read(&reply)
                            .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                        crate::test_support::cli_result_raw(0, &bytes)
                    } else {
                        Ok(json!({}))
                    }
                }
            });
            let write_preview = |policy, recordings| {
                let retention = json!({
                    "dry_run": true, "policy": policy, "recordings": recordings, "bytes": 42,
                    "kept_for_live_jobs": 0, "kept_for_live_jobs_bytes": 0,
                    "enrollment_files_removed": 0, "leftovers_removed": 0,
                    "due_dates_updated": 0, "unreadable": 0, "unreadable_people": 0,
                    "unreadable_jobs": 0,
                });
                let mut answer = match &request {
                    Request::Retention(_) => retention,
                    Request::Summarise | Request::Recheck => json!({
                        "dry_run": true, "meetings": 3, "summary_providers": ["Example Summary"],
                        "provider_confirmation": "summary-approved",
                        "total": {
                            "auto_named": 2, "suggested": 0, "demoted": 0,
                            "cleared": 0, "skipped_busy": 0,
                        },
                        "after_save": {
                            "remote_search_provider": null, "search_confirmation": "search-approved",
                            "retention": retention,
                        },
                    }),
                    Request::Repair(_) => json!({
                        "dry_run": true, "retention_policy": policy,
                        "remote_search_provider": null, "search_confirmation": "search-approved",
                        "scopes": {
                            "identity": { "samples_to_remove": 3 },
                            "deletions": { "pending": 1, "unreadable_deletion_markers": 0 },
                        },
                    }),
                    _ => unreachable!(),
                };
                answer["preview_confirmation"] = format!("approved-{policy}-{recordings}").into();
                std::fs::write(&reply, answer.to_string()).unwrap();
            };
            write_preview("keep", 1);
            let (state, view, visual) = super::super::tests::settings_root_window_with(
                cx,
                dir.path(),
                Config::default(),
                cli,
            );
            visual.simulate_resize(gpui::size(px(960.), px(1300.)));
            visual.update(|window, cx| {
                view.update(cx, |view, cx| {
                    view.set_page(request.owning_pane(), window, cx);
                    view.request_maintenance(request.clone(), window, cx);
                });
            });
            visual.run_until_parked();
            let description = |visual: &mut gpui::VisualTestContext| {
                draw(visual);
                visual.update(|window, cx| {
                    let tree = draw_and_read(window, cx);
                    tree.nodes
                        .into_iter()
                        .find(|node| node.role == "AlertDialog")
                        .unwrap_or_else(|| {
                            let feedback = &view.read(cx).maintenance.feedback;
                            panic!("missing {command} confirmation: {feedback:?}")
                        })
                        .description
                })
            };
            assert!(
                description(visual).contains("Under Keep forever"),
                "{command}"
            );

            let applied = || {
                std::fs::read_to_string(&log)
                    .unwrap()
                    .lines()
                    .filter(|line| line.contains(command) && !line.contains("--dry-run"))
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            };
            if matches!(request, Request::Retention(_)) {
                // A per-meeting Delete now choice can change the preview
                // without changing the saved library policy.
                write_preview("keep", 2);
                click(visual, "settings-operation-accept", Role::Button);
                assert!(applied().is_empty(), "{command}");
                assert!(description(visual).contains("2 recordings"), "{command}");
            }

            let data_dir = state.read_with(visual, |state, _| state.paths().data_dir.clone());
            let mut config = Config::load(&data_dir).unwrap();
            config.retention = RetentionPolicy::DeleteImmediately {
                wait_until_named: false,
            };
            config.save(&data_dir).unwrap();
            write_preview("processed", 2);
            click(visual, "settings-operation-accept", Role::Button);
            assert!(applied().is_empty(), "{command}");
            assert!(
                description(visual)
                    .contains("Recordings are due as soon as transcription finishes."),
                "{command}"
            );
            assert!(visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                tree.read(tree.find("settings-operation-preview-changed"))
                    .1
                    .contains("confirming again")
            }));

            click(visual, "settings-operation-accept", Role::Button);
            let calls = applied();
            assert_eq!(calls.len(), 1, "{command}");
            assert!(calls[0].contains("--expect-preview approved-processed-2"));
            if matches!(request, Request::Retention(_)) {
                assert!(
                    calls[0].contains("--expect-policy processed"),
                    "{}",
                    calls[0]
                );
            }
        }
    }

    #[gpui::test]
    fn r51_bulk_maintenance_shows_retention_receipts(cx: &mut gpui::TestAppContext) {
        use super::super::tests::TestCli;

        for request in [Request::Summarise, Request::Recheck] {
            let dir = tempfile::tempdir().unwrap();
            let reply = json!({
                "enriched": [{}], "queued": [], "failed": [], "skipped_existing": 0,
                "total": {"auto_named": 1, "suggested": 0, "demoted": 0, "cleared": 0, "skipped_busy": 0},
                "retention": {
                    "recordings": 1, "enrollment_files_removed": 0, "leftovers_removed": 0,
                    "due_dates_updated": 0, "kept_for_live_jobs": 0, "unreadable": 0,
                    "interruption": {"reason": "progress_write_failed", "untouched_targets": ["recording:m-000002"]}
                },
            });
            let cli = TestCli::fake(move |_, _| Ok(reply.clone()));
            let (state, view, visual) = super::super::tests::settings_root_window_with(
                cx,
                dir.path(),
                Config::default(),
                cli,
            );
            view.update_in(visual, |view, window, cx| {
                view.set_page(request.owning_pane(), window, cx);
                view.run_maintenance(request, cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let has_receipt = |words: &str| {
                    words.contains("Recordings deleted · 1")
                        && words.contains("couldn’t save removal progress")
                };
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert!(tree.nodes.iter().any(|node| has_receipt(&node.name)));
                let feed = state.read(cx).activity().read(cx);
                assert!(feed.items().iter().any(|item| {
                    item.state == ActivityState::DoneWithProblems
                        && has_receipt(&item.progress.words)
                }));
            });
        }
    }

    #[gpui::test]
    fn confirmed_maintenance_leaves_feedback_if_its_pane_changes(cx: &mut gpui::TestAppContext) {
        use super::super::tests::TestCli;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("commands");
        let answer = json!({
            "dry_run": true, "meetings": 3, "summary_providers": ["Example Summary"],
            "provider_confirmation": "summary-approved", "preview_confirmation": "unchanged",
        });
        let cli = TestCli::fake({
            let log = log.clone();
            let answer = answer.clone();
            move |req, _| {
                let full = req.full_joined();
                if full.contains("enrich") {
                    crate::test_support::append_log_line(&log, &full);
                    Ok(answer.clone())
                } else {
                    Ok(json!({}))
                }
            }
        });
        let (_, view, visual) =
            super::super::tests::settings_root_window_with(cx, dir.path(), Config::default(), cli);
        visual.simulate_resize(gpui::size(px(960.), px(1300.)));
        visual.update(|window, cx| {
            view.update(cx, |view, cx| {
                let request = Request::Summarise;
                view.set_page(request.owning_pane(), window, cx);
                let approval = MaintenanceApproval {
                    spec: confirmation("Summarise meetings?", "Summarise", false),
                    args: confirmation_args(&request, &answer).unwrap(),
                };
                view.preview_maintenance(request, Some(approval), window, cx);
                view.set_page(SettingsPage::General, window, cx);
            });
        });
        visual.run_until_parked();
        let calls = std::fs::read_to_string(log).unwrap();
        assert_eq!(calls.lines().count(), 1);
        assert!(calls.contains("--dry-run"));
        view.read_with(visual, |view, _| {
            assert_eq!(
                view.maintenance.feedback[&Summarise],
                vec![(StatusKind::Attention, CONFIRMED_ACTION_NOT_RUN.into())],
            );
        });
    }

    #[test]
    fn bulk_summary_confirmation_discloses_due_recordings_and_remote_search_input() {
        let spec = preview_spec(
            &Request::Summarise,
            &json!({
                "dry_run": true,
                "meetings": 3,
                "summary_providers": ["Example Summary (https://summary.example.test)"],
                "after_save": {
                    "remote_search_provider": "Example Search",
                    "retention": {
                        "dry_run": true, "policy": "days:7", "recordings": 2,
                        "kept_for_live_jobs": 1, "leftovers_removed": 1, "due_dates_updated": 1,
                        "enrollment_files_removed": 0, "unreadable": 0,
                        "unreadable_people": 0, "unreadable_jobs": 0,
                    },
                },
            }),
        )
        .unwrap();
        assert!(spec.irreversible);
        assert!(spec.goes[0].1.contains("After the batch saves summaries"));
        assert!(spec.goes[0].1.contains("2 recordings due"));
        assert!(spec.goes[0].1.contains("7 days after the meeting started"));
        assert!(spec.goes[1].1.contains("after their jobs finish"));
        assert!(spec.goes[2].1.contains("1 earlier deletion"));
        assert_eq!(spec.goes.len(), 3);
        assert!(
            spec.changes
                .iter()
                .any(|(_, words)| words.contains("refresh the saved deletion dates for 1 meeting"))
        );
        assert!(spec.changes[1].1.contains("If search vectors are missing"));
        assert!(spec.changes[1].1.contains("excerpts of transcript text"));
        assert!(spec.changes[1].1.contains("to Example Search"));
        assert!(
            spec.stays
                .iter()
                .all(|(_, text)| !text.contains("ecordings"))
        );
        assert!(
            preview_spec(
                &Request::Summarise,
                &json!({ "dry_run": true, "meetings": 3 })
            )
            .is_err()
        );
    }
}
