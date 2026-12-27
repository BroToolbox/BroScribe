//! Settings entry points for existing CLI operations.

use std::collections::{BTreeMap, BTreeSet};

use broscribe_core::activity::{ActivityItem, ActivityKind, ActivityProgress, ActivityState};
use broscribe_core::cleanup::LeftItem;
use gpui::component::WindowExt as _;
use gpui::{BorrowAppContext as _, ClipboardItem};

use super::*;
use crate::i18n::{PluralKey, fmt_in, fmt_plural_in, plural_in, t_in};
use crate::ui::format::{bytes_in, count_in, integer_in};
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
    pub(super) feedback: BTreeMap<Operation, CommandFeedback>,
    pub(super) agent_feedback: BTreeMap<Operation, Vec<AgentFeedback>>,
    pub(super) agent: Option<AgentStatusSnapshot>,
    focus: BTreeMap<Operation, FocusHandle>,
    pub(super) repair_scopes: BTreeSet<RepairScope>,
    pub(super) include_outdated_summaries: bool,
    pub(super) cleanup_feedback: Option<crate::views::activity::ActionFeedback>,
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

fn activity_item(operation: Operation) -> Option<(ActivityItem, Key)> {
    static NEXT_RUN: AtomicU64 = AtomicU64::new(1);

    let (kind, label) = match operation {
        Recheck => (ActivityKind::SpeakerRecheck, Key::MaintenanceRecheck),
        Summarise => (ActivityKind::Summary, Key::MaintenanceBulk),
        Rebuild => (ActivityKind::SearchRefresh, Key::MaintenanceRebuild),
        Retention => (ActivityKind::Other, Key::MaintenanceApply),
        _ => return None,
    };
    let run = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    Some((
        ActivityItem {
            id: format!("{}:{run}", operation.id()),
            kind,
            label: String::new(),
            meeting: None,
            target: None,
            state: ActivityState::Running,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: String::new(),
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
        },
        label,
    ))
}

fn activity_result_in(
    locale: Locale,
    operation: Operation,
    report: Option<&Value>,
) -> (ActivityState, String, String) {
    let outcome = report
        .and_then(|report| activity_outcome_in(locale, operation, report))
        .unwrap_or(MaintenanceOutcome::Failed);
    let (mut state, mut label, mut words) = match outcome {
        MaintenanceOutcome::Complete => {
            let key = match operation {
                Recheck => Key::MaintenanceDoneRecheck,
                Summarise => Key::MaintenanceDoneBulk,
                Rebuild => Key::MaintenanceDoneRebuild,
                Retention => Key::MaintenanceDoneRetention,
                _ => unreachable!(),
            };
            (
                ActivityState::DoneRecently,
                t_in(locale, key).to_owned(),
                t_in(locale, Key::MaintenanceDone).to_owned(),
            )
        }
        MaintenanceOutcome::Partial(title, reason) => {
            (ActivityState::DoneWithProblems, title.to_owned(), reason)
        }
        MaintenanceOutcome::Failed => {
            let key = match operation {
                Recheck => Key::MaintenanceFailedRecheck,
                Summarise => Key::MaintenanceFailedBulk,
                Retention => Key::MaintenanceFailedRetention,
                Rebuild => Key::MaintenanceFailedRebuild,
                _ => unreachable!(),
            };
            (
                ActivityState::Failed,
                t_in(locale, key).to_owned(),
                t_in(locale, Key::MaintenanceProblems).to_owned(),
            )
        }
    };
    if let Some((kind, receipt)) = report.and_then(|r| follow_up_retention(locale, r)) {
        if state == ActivityState::DoneRecently {
            words = receipt;
            if kind == StatusKind::Attention {
                state = ActivityState::DoneWithProblems;
                label = fmt_in(
                    locale,
                    Key::MaintenanceFollowUpProblem,
                    &[("label", &label)],
                );
            }
        } else {
            words.push('\n');
            words.push_str(&receipt);
        }
    }
    (state, label, words)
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
            let (kind, words) = retention_feedback(locale, report)?;
            Some(if kind == StatusKind::Attention {
                Partial(t_in(locale, Key::MaintenancePartialRetention), words)
            } else {
                Complete
            })
        }
        Recheck => {
            let (kind, reason) = recheck_feedback(locale, report)?;
            Some(if kind == StatusKind::Attention {
                Partial(t_in(locale, Key::MaintenancePartialRecheck), reason)
            } else {
                Complete
            })
        }
        Summarise => {
            let (done, queued, failed, skipped) = summarise_counts(report)?;
            let unreadable = report["unreadable"].as_u64().unwrap_or(0);
            let refused_code = (report["status"].as_str() == Some("refused"))
                .then(|| report["refused_code"].as_str())
                .flatten();
            let not_started = report["not_started"].as_u64().unwrap_or(0);
            if let Some(code) = refused_code {
                return Some(if done + queued == 0 && skipped == 0 {
                    Failed
                } else {
                    Partial(
                        t_in(locale, Key::MaintenancePartialBulk),
                        summarise_refused_text_in(locale, code, not_started),
                    )
                });
            }
            Some(match (done + queued, failed) {
                (_, 0) if unreadable > 0 => Partial(
                    t_in(locale, Key::MaintenancePartialBulk),
                    plural_in(locale, PluralKey::MaintenanceBulkUnreadable, unreadable),
                ),
                (_, 0) => Complete,
                (0, _) => Failed,
                _ => {
                    let result = i18n::fmt_in(
                        locale,
                        Key::FeedbackSettingsSummaryFailed,
                        &[("count", &crate::ui::format::integer_in(locale, failed))],
                    );
                    let cause = report["first_error"]
                        .as_str()
                        .map(|error| crate::generation::generation_cause_in(locale, error))
                        .unwrap_or_default();
                    Partial(
                        t_in(locale, Key::MaintenancePartialBulk),
                        failure_text(&result, &cause, ""),
                    )
                }
            })
        }
        Rebuild => {
            let feedback = rebuild_feedback(locale, report)?;
            let reason = report["first_error"]
                .as_str()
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
                Some(reason) if report["vectors_error"] == true => {
                    Partial(t_in(locale, Key::MaintenancePartialVectors), reason)
                }
                Some(reason) => Partial(t_in(locale, Key::MaintenancePartialRebuild), reason),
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

    fn working_key(self) -> Key {
        match self {
            AgentStatus | AgentStart | AgentRestart | AgentStop => self.agent_working_key(),
            Recheck => Key::MaintenanceWorkingRecheck,
            Summarise => Key::MaintenanceWorkingBulk,
            Retention => Key::MaintenanceWorkingRetention,
            Doctor => Key::MaintenanceWorkingDoctor,
            LibraryCheck => Key::MaintenanceWorkingLibrary,
            Repair => Key::MaintenanceWorkingRepair,
            Rebuild => Key::MaintenanceWorkingRebuild,
            Diagnostics => Key::AboutCollecting,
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

#[derive(Clone, Debug)]
pub(super) enum Request {
    AgentStatus,
    AgentStart,
    AgentRestart,
    AgentStop,
    Recheck,
    Summarise { include_outdated: bool },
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
            Self::Summarise { .. } => Summarise,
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
            Self::Summarise {
                include_outdated: false,
            } => Some(args(["enrich", "--all", "--missing-only", "--dry-run"])),
            Self::Summarise {
                include_outdated: true,
            } => Some(args(["enrich", "--all", "--include-outdated", "--dry-run"])),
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
            Self::Summarise {
                include_outdated: false,
            } => args(["enrich", "--all", "--missing-only", "--yes"]),
            Self::Summarise {
                include_outdated: true,
            } => args(["enrich", "--all", "--include-outdated", "--yes"]),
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
            Self::Retention(_) | Self::Summarise { .. } | Self::Recheck => true,
            Self::Repair(scopes) => scopes.contains(&RepairScope::Identity),
            _ => false,
        }
    }
}

#[derive(Clone)]
struct MaintenanceApproval {
    request: Request,
    answer: Rc<Value>,
    args: Vec<OsString>,
}

impl MaintenanceApproval {
    fn spec_in(&self, locale: Locale) -> Result<kit::ConfirmSpec, Failure> {
        preview_spec_in(&self.request, &self.answer, locale)
    }

    fn matches(&self, locale: Locale, args: &[OsString], current: &kit::ConfirmSpec) -> bool {
        // Compare both previews in the same locale, even if the user changed
        // language with a confirmation open. Keep the original CLI token bound.
        self.args == args
            && self.spec_in(locale).is_ok_and(|prior| {
                prior.warning == current.warning
                    && prior.goes == current.goes
                    && prior.changes == current.changes
                    && prior.stays == current.stays
                    && prior.caveat == current.caveat
            })
    }
}

fn scope_keys(scopes: &[RepairScope]) -> String {
    scopes
        .iter()
        .map(|scope| scope.key())
        .collect::<Vec<_>>()
        .join(",")
}

type CountFields = &'static [(&'static str, Key)];

fn count_label(locale: Locale, label: Key, count: u64) -> String {
    format!("{} · {}", t_in(locale, label), count_in(locale, count))
}

fn counts(locale: Locale, value: &Value, fields: &[(&str, Key)]) -> Option<String> {
    fields
        .iter()
        .map(|(key, label)| Some(count_label(locale, *label, value[*key].as_u64()?)))
        .collect::<Option<Vec<_>>>()
        .map(|fields| fields.join("   ·   "))
}

fn recheck_counts(locale: Locale, value: &Value) -> Option<String> {
    counts(
        locale,
        &value["total"],
        &[
            ("auto_named", Key::MaintenanceAutoNamed),
            ("suggested", Key::MaintenanceSuggested),
            ("demoted", Key::MaintenanceDemoted),
            ("cleared", Key::MaintenanceCleared),
            ("skipped_busy", Key::MaintenanceSkippedBusy),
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

#[derive(Debug)]
pub(super) enum Failure {
    Message(Key),
    Command(CliError),
    Provider(String),
}

impl Failure {
    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Message(key) => t_in(locale, *key).into(),
            Self::Command(error) => maintenance_error_in(locale, error),
            Self::Provider(issue) => crate::generation::generation_cause_in(locale, issue),
        }
    }
}

fn missing_answer() -> Failure {
    Failure::Message(Key::CommonCommandUnexpectedAnswer)
}

fn require_dry_run(answer: &Value) -> Result<(), Failure> {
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

fn search_sharing(
    locale: Locale,
    answer: &Value,
    scope: Key,
) -> Result<Option<kit::ConfirmLine>, Failure> {
    let name = answer
        .get("remote_search_provider")
        .ok_or_else(missing_answer)?;
    if name.is_null() {
        return Ok(None);
    }
    let name = name.as_str().ok_or_else(missing_answer)?;
    Ok(Some(kit::confirm_line(
        "settings-search-sharing",
        fmt_in(
            locale,
            Key::MaintenanceSharing,
            &[("scope", t_in(locale, scope)), ("name", name)],
        ),
    )))
}

fn retention_timing(locale: Locale, policy: RetentionPolicy) -> String {
    use broscribe_core::retention::DISMISS_GRACE;
    match policy {
        RetentionPolicy::KeepForever => t_in(locale, Key::MaintenanceTimingKeep).into(),
        RetentionPolicy::DeleteImmediately {
            wait_until_named: false,
        } => t_in(locale, Key::MaintenanceTimingImmediate).into(),
        RetentionPolicy::DeleteImmediately {
            wait_until_named: true,
        } => fmt_in(
            locale,
            Key::MaintenanceTimingNamed,
            &[("minutes", &DISMISS_GRACE.num_minutes().to_string())],
        ),
        RetentionPolicy::DeleteAfterDays { days } => fmt_in(
            locale,
            Key::MaintenanceTimingDays,
            &[(
                "days",
                &plural_in(
                    locale,
                    PluralKey::SettingsStorageRetentionDayCount,
                    u64::from(days),
                ),
            )],
        ),
    }
}

fn waiting_in(locale: Locale, words: &str) -> String {
    fmt_in(locale, Key::MaintenanceWaiting, &[("words", words)])
}

/// Report the scoped follow-up using the current files. The action itself
/// may change the inputs (for example, settling the last unnamed speaker).
fn disclose_follow_up_retention(
    locale: Locale,
    spec: &mut kit::ConfirmSpec,
    preview: &Value,
    when: Key,
) -> Result<(), Failure> {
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
    spec.goes.push(line(
        "settings-follow-up-retention",
        fmt_in(
            locale,
            Key::MaintenanceFollowUp,
            &[
                ("when", t_in(locale, when)),
                (
                    "recordings",
                    &plural_in(locale, PluralKey::MaintenanceRecordings, recordings),
                ),
                ("timing", &retention_timing(locale, policy)),
            ],
        ),
    ));
    if !matches!(policy, RetentionPolicy::KeepForever) {
        spec.changes.push(line(
            "settings-follow-up-overrides",
            t_in(locale, Key::MaintenanceOverrides),
        ));
    }
    if held > 0 {
        let hours = broscribe_core::retention::SWEEP_INTERVAL.as_secs() / 3600;
        spec.goes.push(line(
            "settings-follow-up-held",
            fmt_plural_in(
                locale,
                PluralKey::MaintenanceHeld,
                held,
                &[("hours", &count_in(locale, hours))],
            ),
        ));
    }
    spec.stays.extend(
        super::pending_retention_lines_in(locale, preview, true)
            .enumerate()
            .map(|(ix, words)| {
                line(
                    ("settings-follow-up-waiting", ix),
                    waiting_in(locale, &words),
                )
            }),
    );
    if leftovers > 0 {
        spec.goes.push(line(
            "settings-follow-up-leftovers",
            plural_in(locale, PluralKey::MaintenanceFollowUpLeftovers, leftovers),
        ));
    }
    let due_dates = n("due_dates_updated")?;
    if due_dates > 0 {
        spec.changes.push(line(
            "settings-follow-up-deletion-dates",
            fmt_in(
                locale,
                Key::MaintenanceFollowUpDates,
                &[(
                    "meetings",
                    &plural_in(locale, PluralKey::SettingsRepairMeetings, due_dates),
                )],
            ),
        ));
    }
    if n("unreadable")? > 0 || n("unreadable_jobs")? > 0 {
        spec.changes.push(line(
            "settings-follow-up-incomplete",
            t_in(locale, Key::MaintenanceIncomplete),
        ));
    }
    spec.caveat = Some(line("settings-follow-up-backups", ssd_caveat_in(locale)));
    Ok(())
}

/// Arguments travel with the displayed preview through the confirmation callback.
fn confirmation_args(request: &Request, answer: &Value) -> Result<Vec<OsString>, Failure> {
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
fn preview_spec(request: &Request, answer: &Value) -> Result<kit::ConfirmSpec, Failure> {
    preview_spec_in(request, answer, crate::i18n::Locale::EnUs)
}

fn preview_spec_in(
    request: &Request,
    answer: &Value,
    locale: crate::i18n::Locale,
) -> Result<kit::ConfirmSpec, Failure> {
    use kit::confirm_line as line;

    let spec = match request {
        Request::Recheck => {
            require_dry_run(answer)?;
            let totals = recheck_counts(locale, answer).ok_or_else(missing_answer)?;
            let mut spec = confirmation(
                t_in(locale, Key::MaintenanceRecheckTitle),
                t_in(locale, Key::MeetingFailureCheckAgain),
                true,
            );
            spec.changes.push(line("settings-recheck-counts", totals));
            if answer["resume_publication"].is_string() {
                spec.changes.push(line(
                    "settings-recheck-resume",
                    t_in(locale, Key::MaintenanceResumeRecheck),
                ));
            }
            spec.changes.push(line(
                "settings-recheck-changes",
                t_in(locale, Key::MaintenanceRecheckChanges),
            ));
            spec.stays.push(line(
                "settings-recheck-stays",
                t_in(locale, Key::MaintenanceRecheckStays),
            ));
            let follow_up = &answer["after_save"];
            spec.changes.extend(search_sharing(
                locale,
                follow_up,
                Key::MaintenanceScopeRecheck,
            )?);
            disclose_follow_up_retention(
                locale,
                &mut spec,
                &follow_up["retention"],
                Key::MaintenanceAfterRecheck,
            )?;
            spec.changes.push(line(
                "settings-recheck-newly-due",
                t_in(locale, Key::MaintenanceNewlyDue),
            ));
            spec
        }
        Request::Retention(policy) => {
            let preview = parse_retention_dry_run(answer, *policy)
                .map_err(|_| Failure::Message(Key::FeedbackSettingsRetentionUnexpected))?;
            let n = |key: &str| answer[key].as_u64().ok_or_else(missing_answer);
            let mut spec = confirmation(
                t_in(locale, Key::MaintenanceApplyTitle),
                t_in(locale, Key::MaintenanceApply),
                true,
            );
            if preview.recordings > 0 {
                spec.goes.push(line(
                    "settings-retention-recordings",
                    fmt_plural_in(
                        locale,
                        PluralKey::MaintenanceDueNow,
                        preview.recordings,
                        &[("size", &bytes_in(locale, preview.bytes))],
                    ),
                ));
            }
            if preview.related_files > 0 {
                spec.goes.push(line(
                    "settings-retention-related-files",
                    super::related_retention_files_in(locale, preview.related_files),
                ));
            }
            if preview.voice_readings > 0 {
                spec.goes.push(line(
                    "settings-retention-readings",
                    plural_in(
                        locale,
                        PluralKey::MaintenanceReadings,
                        preview.voice_readings,
                    ),
                ));
            }
            let leftovers = n("leftovers_removed")?;
            if leftovers > 0 {
                spec.goes.push(line(
                    "settings-retention-leftovers",
                    plural_in(locale, PluralKey::MaintenanceApplyLeftovers, leftovers),
                ));
            }
            spec.stays.push(line(
                "settings-retention-stays",
                t_in(locale, Key::MaintenanceApplyStays),
            ));
            let kept = preview.recordings_kept;
            if kept > 0 {
                spec.changes.push(line(
                    "settings-retention-keep-overrides",
                    super::kept_recordings_change_in(locale, kept),
                ));
                spec.stays.push(line(
                    "settings-retention-recordings-left",
                    plural_in(locale, PluralKey::MaintenanceApplyKept, kept),
                ));
            }
            // What couldn't be checked stays, by name with the one
            // instruction (Activity lists the available action).
            spec.stays
                .extend(preview.waiting_in(locale).enumerate().map(|(ix, words)| {
                    line(
                        ("settings-retention-waiting", ix),
                        waiting_in(locale, &words),
                    )
                }));
            spec.caveat = Some(line("settings-retention-backups", ssd_caveat_in(locale)));
            if preview.held > 0 {
                spec.changes.push(line(
                    "settings-retention-holds",
                    plural_in(locale, PluralKey::MaintenanceApplyHeld, preview.held),
                ));
            }
            let due_dates = n("due_dates_updated")?;
            if due_dates > 0 {
                spec.changes.push(line(
                    "settings-retention-dates",
                    fmt_in(
                        locale,
                        Key::MaintenanceApplyDates,
                        &[(
                            "meetings",
                            &plural_in(locale, PluralKey::SettingsRepairMeetings, due_dates),
                        )],
                    ),
                ));
            }
            if n("unreadable_jobs")? > 0 {
                spec.changes.push(line(
                    "settings-retention-unreadable-jobs",
                    t_in(locale, Key::MaintenanceUnreadableJobs),
                ));
            }
            spec.changes.push(line(
                "settings-retention-live",
                fmt_in(
                    locale,
                    Key::MaintenanceApplyLive,
                    &[("timing", &retention_timing(locale, *policy))],
                ),
            ));
            spec
        }
        Request::Repair(scopes) => {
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
                            t_in(locale, Key::MaintenanceReplace).to_owned()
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
                                fmt_in(
                                    locale,
                                    Key::MaintenancePendingIndex,
                                    &[
                                        (
                                            "meetings",
                                            &plural_in(
                                                locale,
                                                PluralKey::SettingsRepairMeetings,
                                                meetings,
                                            ),
                                        ),
                                        (
                                            "people",
                                            &plural_in(
                                                locale,
                                                PluralKey::LibraryListPeopleCount,
                                                people,
                                            ),
                                        ),
                                    ],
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
                        if let Some(skipped) = pending["skipped_meetings"].as_array()
                            && !skipped.is_empty()
                        {
                            let words = plural_in(
                                locale,
                                PluralKey::MaintenancePendingMeetings,
                                skipped.len() as u64,
                            );
                            spec.changes
                                .push(line("settings-repair-unreadable-meetings", words));
                        }
                        None
                    }
                    RepairScope::Temps => Some(fmt_in(
                        locale,
                        Key::MaintenanceTemps,
                        &[("count", &count_in(locale, n("orphan_temp_files")?))],
                    )),
                    RepairScope::Deletions => {
                        spec.changes.push(line(
                            "settings-repair-deletion-list",
                            t_in(locale, Key::MaintenanceDeletionList),
                        ));
                        None
                    }
                    RepairScope::Identity => Some(fmt_in(
                        locale,
                        Key::MaintenanceIdentity,
                        &[("count", &count_in(locale, n("samples_to_remove")?))],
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
                spec.changes.push(line(
                    "settings-repair-rechecks",
                    fmt_in(
                        locale,
                        Key::MaintenanceRepairRechecks,
                        &[("timing", &retention_timing(locale, policy))],
                    ),
                ));
                spec.changes
                    .extend(search_sharing(locale, answer, Key::MaintenanceScopeRepair)?);
                spec.caveat = Some(line("settings-repair-backups", ssd_caveat_in(locale)));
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
        Request::AgentRestart | Request::AgentStop => {
            agent_confirm_spec(matches!(request, Request::AgentRestart), locale)
        }
        Request::Summarise { include_outdated } => {
            let mut spec = confirmation(
                t_in(locale, Key::MaintenanceBulkTitle),
                t_in(locale, Key::MaintenanceBulkButton),
                true,
            );
            require_dry_run(answer)?;
            if let Some(issue) = answer["summary_provider_issue"].as_str() {
                return Err(Failure::Provider(issue.to_owned()));
            }
            let count = answer["meetings"].as_u64().ok_or_else(missing_answer)?;
            let (missing, replacing) = if *include_outdated {
                if answer["scope"].as_str() != Some("missing_and_outdated") {
                    return Err(missing_answer());
                }
                let missing = answer["missing"].as_u64().ok_or_else(missing_answer)?;
                let replacing = answer["replacing"].as_u64().ok_or_else(missing_answer)?;
                if missing.checked_add(replacing) != Some(count) {
                    return Err(missing_answer());
                }
                (missing, replacing)
            } else {
                if let Some(scope) = answer["scope"].as_str()
                    && scope != "missing_only"
                {
                    return Err(missing_answer());
                }
                if answer["replacing"].as_u64().is_some_and(|n| n > 0) {
                    return Err(missing_answer());
                }
                (count, 0)
            };
            let meetings = plural_in(locale, PluralKey::SettingsRepairMeetings, count);
            let changes_text = if *include_outdated && replacing > 0 {
                let replacing_words =
                    plural_in(locale, PluralKey::SettingsRepairMeetings, replacing);
                if missing == 0 {
                    fmt_in(
                        locale,
                        Key::MaintenanceBulkChangesOutdatedOnly,
                        &[("replacing", &replacing_words)],
                    )
                } else {
                    let missing_words =
                        plural_in(locale, PluralKey::SettingsRepairMeetings, missing);
                    fmt_in(
                        locale,
                        Key::MaintenanceBulkChangesWithOutdated,
                        &[
                            ("meetings", &meetings),
                            ("missing", &missing_words),
                            ("replacing", &replacing_words),
                        ],
                    )
                }
            } else {
                fmt_in(
                    locale,
                    Key::MaintenanceBulkChanges,
                    &[("meetings", &meetings)],
                )
            };
            spec.changes
                .push(line("settings-summary-changes", changes_text));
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
                fmt_in(
                    locale,
                    Key::MaintenanceBulkSharing,
                    &[("destinations", &destinations)],
                ),
            ));
            let follow_up = &answer["after_save"];
            spec.changes.extend(search_sharing(
                locale,
                follow_up,
                Key::MaintenanceScopeBulk,
            )?);
            disclose_follow_up_retention(
                locale,
                &mut spec,
                &follow_up["retention"],
                Key::MaintenanceAfterBulk,
            )?;
            spec.stays.push(line(
                "settings-summary-stays",
                t_in(
                    locale,
                    if replacing > 0 {
                        Key::MaintenanceBulkStaysOutdated
                    } else {
                        Key::MaintenanceBulkStays
                    },
                ),
            ));
            let unreadable = answer["unreadable"].as_u64().unwrap_or(0);
            if unreadable > 0 {
                spec.changes.push(line(
                    "settings-summary-unreadable",
                    plural_in(locale, PluralKey::MaintenanceBulkUnreadable, unreadable),
                ));
            }
            spec
        }
        Request::Rebuild => {
            require_dry_run(answer)?;
            let mut spec = confirmation(
                t_in(locale, Key::MaintenanceRebuildTitle),
                t_in(locale, Key::LibraryIndexRebuild),
                false,
            );
            spec.changes.push(line(
                "settings-rebuild-changes",
                t_in(locale, Key::MaintenanceRebuildChanges),
            ));
            spec.stays.push(line(
                "settings-rebuild-stays",
                t_in(locale, Key::MaintenanceRebuildStays),
            ));
            spec.warning = search_sharing(locale, answer, Key::MaintenanceScopeLibrary)?;
            spec.caveat = Some(line(
                "settings-rebuild-current",
                t_in(locale, Key::MaintenanceRebuildCurrent),
            ));
            spec
        }
        _ => return Err(missing_answer()),
    };
    Ok(spec)
}

#[derive(Debug)]
pub(super) enum CommandFeedback {
    Notice(StatusKind, Key),
    UnreadableFolders { count: u64, jobs: bool },
    Failed(Failure),
    Report(Request, Rc<Value>),
}

impl CommandFeedback {
    fn empty_retention(answer: &Value) -> Self {
        let count = answer["unreadable"].as_u64().unwrap_or(0);
        let jobs = answer["unreadable_jobs"].as_u64().unwrap_or(0) > 0;
        if count > 0 {
            Self::UnreadableFolders { count, jobs }
        } else if jobs {
            Self::Notice(StatusKind::Attention, Key::MaintenanceNothingDueUnreadable)
        } else {
            Self::Notice(StatusKind::Info, Key::MaintenanceNothingDue)
        }
    }

    pub(super) fn render_in(&self, locale: Locale, operation: Operation) -> Feedback {
        match self {
            Self::Notice(kind, key) => vec![(*kind, t_in(locale, *key).into())],
            Self::UnreadableFolders { count, jobs } => {
                let mut lines = vec![(
                    StatusKind::Attention,
                    plural_in(locale, PluralKey::RetentionUnreadableFolders, *count),
                )];
                if *jobs {
                    lines.push((
                        StatusKind::Attention,
                        t_in(locale, Key::MaintenanceUnreadableJobs).into(),
                    ));
                }
                lines
            }
            Self::Failed(cause) => vec![(
                StatusKind::Failed,
                failure_text(operation.failed_in(locale), &cause.text_in(locale), ""),
            )],
            Self::Report(request, value) => feedback_in(locale, request, value)
                .unwrap_or_else(|| Self::Failed(missing_answer()).render_in(locale, operation)),
        }
    }
}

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
                Ok(_) => self.confirm_maintenance(
                    MaintenanceApproval {
                        request,
                        answer: Rc::new(Value::Null),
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
        let task = cx.background_executor().spawn(async move {
            let (request, preview) = if matches!(request, Request::Retention(_)) {
                let config = Config::load(&data_dir)
                    .map_err(|_| Failure::Message(Key::FeedbackSettingsReadRetention))?;
                let request = Request::Retention(config.retention);
                let preview = request.preview_args().ok_or_else(missing_answer)?;
                (request, preview)
            } else {
                (request, preview)
            };
            cli.run_blocking(&preview, ChildKind::Command)
                .map(|answer| (request, answer))
                .map_err(Failure::Command)
        });
        self.maintenance.busy.insert(operation);
        self.maintenance.feedback.insert(
            operation,
            CommandFeedback::Notice(StatusKind::Pending, Key::MaintenanceWorkingPreview),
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
                    || this.window_page != request.owning_pane()
                    || window.has_active_dialog(cx)
                {
                    if approved.is_some() {
                        this.maintenance.feedback.insert(
                            operation,
                            CommandFeedback::Notice(StatusKind::Attention, Key::MaintenanceNotRun),
                        );
                    }
                    return;
                }
                if operation == Summarise
                    && answer["dry_run"].as_bool() == Some(true)
                    && answer["meetings"].as_u64() == Some(0)
                {
                    let unreadable = answer["unreadable"].as_u64().unwrap_or(0);
                    let (kind, key) = if unreadable > 0 {
                        let key = match request {
                            Request::Summarise {
                                include_outdated: true,
                            } => Key::MaintenanceNoSummaryOrOutdatedUnreadable,
                            _ => Key::MaintenanceNoSummaryUnreadable,
                        };
                        (StatusKind::Attention, key)
                    } else {
                        let key = match request {
                            Request::Summarise {
                                include_outdated: true,
                            } => Key::MaintenanceNoSummaryOrOutdated,
                            _ => Key::MaintenanceNoSummary,
                        };
                        (StatusKind::Info, key)
                    };
                    this.maintenance
                        .feedback
                        .insert(operation, CommandFeedback::Notice(kind, key));
                    return;
                }
                match preview_spec_in(&request, &answer, crate::i18n::locale(cx)) {
                    Ok(_) if operation == Retention && !retention_has_work(&answer) => {
                        let feedback = CommandFeedback::empty_retention(&answer);
                        this.maintenance.feedback.insert(operation, feedback);
                    }
                    Ok(spec) => match confirmation_args(&request, &answer) {
                        Ok(args) => match approved {
                            Some(approved) if approved.matches(i18n::locale(cx), &args, &spec) => {
                                this.run_bound_maintenance(request, approved.args, cx);
                            }
                            _ => this.confirm_maintenance(
                                MaintenanceApproval {
                                    request,
                                    answer: Rc::new(answer),
                                    args,
                                },
                                approved.is_some(),
                                window,
                                cx,
                            ),
                        },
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
        approval: MaintenanceApproval,
        changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(opener) = self
            .maintenance
            .focus(approval.request.operation())
            .cloned()
        else {
            return;
        };
        let view = cx.weak_entity();
        let shown = approval.clone();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let locale = i18n::locale(cx);
                let mut spec = shown.spec_in(locale).ok()?;
                if changed {
                    spec.status = Some((
                        kit::confirm_line(
                            "settings-operation-preview-changed",
                            t_in(locale, Key::MaintenancePreviewChanged),
                        ),
                        StatusKind::Attention,
                    ));
                }
                Some(spec)
            },
            |_, _| true,
            move |window, cx| {
                let _ = view.update(cx, |this, cx| {
                    let request = &approval.request;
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
        if let Some((item, label)) = &item {
            let label = *label;
            activity.update(cx, |feed, cx| {
                feed.set_maintenance_item(
                    operation.id(),
                    item.clone(),
                    None,
                    move |locale| {
                        (
                            ActivityState::Running,
                            t_in(locale, label).into(),
                            t_in(locale, operation.working_key()).into(),
                        )
                    },
                    cx,
                )
            });
        }
        if operation.is_agent() {
            self.maintenance
                .agent_feedback
                .insert(operation, vec![AgentFeedback::Working(operation)]);
        } else {
            self.maintenance.feedback.insert(
                operation,
                CommandFeedback::Notice(StatusKind::Pending, operation.working_key()),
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
            let report = answer.as_ref().ok().and_then(|value| {
                (!operation.is_agent() && operation != Diagnostics)
                    .then(|| Rc::new(display_report(operation, value)))
            });
            cx.update(|cx| {
                cx.update_global::<RunningMaintenance, _>(|running, _| {
                    running.0.remove(&operation)
                });
                if operation == Retention
                    && let Ok(report) = &answer
                {
                    for (recording, index) in retention_items(report) {
                        let Some((files, legacy)) = LeftInPlace::items(recording) else {
                            continue;
                        };
                        let title = recording["title"].as_str().map(str::to_owned);
                        let saved = recording["recording_outcome"] == "left_in_place";
                        activity.update(cx, |feed, cx| {
                            feed.maintenance_removal_completed(
                                retained_details(recording, &files),
                                LeftInPlace::folder(recording, &files, legacy),
                                move |locale| {
                                    let title = recording_label(locale, index, title.as_deref());
                                    (
                                        format!(
                                            "{} · {title}",
                                            t_in(locale, Key::MaintenanceRetention)
                                        ),
                                        retained_words_in(locale, &files, legacy, saved),
                                    )
                                },
                                cx,
                            );
                        });
                    }
                }
                if let Some((mut item, _)) = item {
                    let report = report.clone();
                    item.expires_at = Some(broscribe_core::activity::done_today_expiry(
                        broscribe_core::schema::now(),
                    ));
                    activity.update(cx, |feed, cx| {
                        feed.set_maintenance_item(
                            operation.id(),
                            item,
                            details.clone(),
                            move |locale| activity_result_in(locale, operation, report.as_deref()),
                            cx,
                        )
                    });
                }
            });
            let _ = this.update(cx, |this, cx| {
                if operation.is_agent() {
                    this.apply_agent_maintenance_outcome(&request, answer);
                } else {
                    let result = answer.map_err(Failure::Command).and_then(|value| {
                        if operation == Diagnostics {
                            // Only the CLI's redacted report goes to the clipboard.
                            // Changing language must never copy it again.
                            let text = serde_json::to_string_pretty(&value)
                                .map_err(|_| missing_answer())?;
                            cx.write_to_clipboard(ClipboardItem::new_string(text));
                            Ok(CommandFeedback::Notice(StatusKind::Done, Key::AboutCopied))
                        } else {
                            let report = report.ok_or_else(missing_answer)?;
                            feedback_in(i18n::locale(cx), &request, &report)
                                .ok_or_else(missing_answer)?;
                            Ok(CommandFeedback::Report(request, report))
                        }
                    });
                    match result {
                        Ok(feedback) => {
                            this.maintenance.feedback.insert(operation, feedback);
                            if let Some(details) = details {
                                this.maintenance
                                    .retention_details
                                    .insert(operation, details);
                            }
                            if operation == Retention && this.window_page == SettingsPage::Storage {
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

    fn maintenance_failed(
        &mut self,
        operation: Operation,
        reason: Failure,
        cx: &mut Context<Self>,
    ) {
        if operation == AgentStatus {
            self.maintenance.agent = None;
        }
        self.maintenance
            .feedback
            .insert(operation, CommandFeedback::Failed(reason));
        cx.notify();
    }
}

// A completed command can remain in Settings and Activity across language changes.
// Retain only the operands used to describe it, never doctor details, transcripts,
// diagnostics, or the full lists of processed meetings and job records.
fn display_report(operation: Operation, value: &Value) -> Value {
    use serde_json::json;

    fn select(value: &Value, fields: &[&str]) -> Value {
        fields
            .iter()
            .filter_map(|&key| Some((key.to_owned(), value.get(key)?.clone())))
            .collect()
    }

    match operation {
        Summarise => json!({
            "status": value["status"].as_str(),
            "enriched": value["enriched"].as_array().map(Vec::len),
            "queued": value["queued"].as_array().map(Vec::len),
            "failed": value["failed"].as_array().map(Vec::len),
            "first_error": value["failed"][0]["message"].as_str(),
            "refused_code": value["refused"]["code"].as_str(),
            "not_started": value["not_started"].as_array().map(Vec::len),
            "skipped_existing": value["skipped_existing"].as_u64(),
            "unreadable": value["unreadable"].as_u64(),
            "retention": display_report(Retention, &value["retention"]),
        }),
        Recheck => json!({
            "total": value["total"],
            "retention": display_report(Retention, &value["retention"]),
        }),
        Rebuild => json!({
            "meetings": value["meetings"],
            "people": value["people"],
            "vectors_pruned": value["vectors_pruned"],
            "skipped": value["skipped"].as_array().map(Vec::len),
            "first_error": value["skipped"][0]["error"].as_str(),
            "vectors_error": value["vectors_error"].is_string(),
            "vectors": value["vectors"],
        }),
        Doctor => {
            let checks = value["checks"].as_array().map(|checks| {
                checks
                    .iter()
                    .map(|check| select(check, &["check", "state", "required"]))
                    .collect::<Vec<_>>()
            });
            json!({"checks": checks})
        }
        LibraryCheck => {
            let mut report = select(value, &["clean"]);
            for group in ["index", "lifecycle", "identity", "retention", "queue"] {
                report[group] = value[group]
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(key, v)| v.is_number() || v.is_boolean() || key.as_str() == "error")
                    .map(|(key, v)| (key.clone(), v.clone()))
                    .collect();
            }
            report
        }
        Retention if value.is_null() => Value::Null,
        Retention => {
            let mut report = select(
                value,
                &[
                    "recordings",
                    "enrollment_files_removed",
                    "leftovers_removed",
                    "due_dates_updated",
                    "kept_for_live_jobs",
                    "recordings_left_in_place",
                    "unreadable",
                    "left_in_place",
                    "legacy_recording_kept",
                    "interruption",
                ],
            );
            report["pending"] = json!(value["pending"].as_array().map(Vec::len));
            report["deleted"] = retention_items(value)
                .filter_map(|(recording, number)| {
                    let number = number?;
                    let mut row = select(
                        recording,
                        &[
                            "title",
                            "left_in_place",
                            "legacy_recording_kept",
                            "recording_outcome",
                        ],
                    );
                    row["number"] = number.into();
                    Some(row)
                })
                .collect();
            report
        }
        Repair => {
            let mut report = select(value, &["status", "agent_notified"]);
            for scope in RepairScope::ALL {
                let key = scope.key();
                let result = &value["scopes"][key];
                let mut row = select(
                    result,
                    &[
                        "status",
                        "code",
                        "reason",
                        "message",
                        "person_id",
                        "person_name",
                        "repaired",
                        "narrowed_since_preview",
                        "removed",
                        "orphan_temp_files",
                        "samples_removed",
                        "rechecks_requested",
                    ],
                );
                if scope == RepairScope::Deletions {
                    row["pending"] = result["pending"].clone();
                }
                report["scopes"][key] = row;
            }
            report
        }
        _ => Value::Null,
    }
}

fn feedback_in(locale: Locale, request: &Request, value: &Value) -> Option<Feedback> {
    let (kind, words) = match request {
        Request::Doctor => return doctor_feedback(locale, value),
        Request::LibraryCheck => return library_feedback(value, locale),
        Request::Recheck => recheck_feedback(locale, value)?,
        Request::Summarise { include_outdated } => {
            let (done, queued, failed, skipped) = summarise_counts(value)?;
            let unreadable = value["unreadable"].as_u64().unwrap_or(0);
            let refused_code = (value["status"].as_str() == Some("refused"))
                .then(|| value["refused_code"].as_str())
                .flatten();
            let not_started = value["not_started"].as_u64().unwrap_or(0);
            let text = if *include_outdated && skipped == 0 {
                fmt_in(
                    locale,
                    Key::MaintenanceBulkRefreshResult,
                    &[
                        ("done", &integer_in(locale, done)),
                        ("queued", &integer_in(locale, queued)),
                        ("failed", &integer_in(locale, failed)),
                    ],
                )
            } else {
                fmt_in(
                    locale,
                    Key::MaintenanceBulkResult,
                    &[
                        ("done", &integer_in(locale, done)),
                        ("queued", &integer_in(locale, queued)),
                        ("failed", &integer_in(locale, failed)),
                        ("skipped", &count_in(locale, skipped)),
                    ],
                )
            };
            let mut feedback = vec![(
                completion_kind(failed > 0 || unreadable > 0 || refused_code.is_some()),
                text,
            )];
            if let Some(code) = refused_code {
                feedback.push((
                    StatusKind::Attention,
                    summarise_refused_text_in(locale, code, not_started),
                ));
            }
            if unreadable > 0 {
                feedback.push((
                    StatusKind::Attention,
                    plural_in(locale, PluralKey::MaintenanceBulkUnreadable, unreadable),
                ));
            }
            feedback.extend(follow_up_retention(locale, value));
            return Some(feedback);
        }
        Request::Retention(_) => retention_feedback(locale, value)?,
        Request::Repair(scopes) => return repair_result_feedback_in(locale, scopes, value),
        Request::Rebuild => return rebuild_feedback(locale, value),
        Request::Diagnostics
        | Request::AgentStatus
        | Request::AgentStart
        | Request::AgentRestart
        | Request::AgentStop => {
            unreachable!("diagnostics and agent requests have their own handlers")
        }
    };
    let mut feedback = vec![(kind, words)];
    if matches!(request, Request::Summarise { .. } | Request::Recheck) {
        feedback.extend(follow_up_retention(locale, value));
    }
    Some(feedback)
}

fn follow_up_retention(locale: Locale, value: &Value) -> Option<(StatusKind, String)> {
    retention_feedback(locale, value.get("retention")?)
}

fn completion_kind(incomplete: bool) -> StatusKind {
    if incomplete {
        StatusKind::Attention
    } else {
        StatusKind::Done
    }
}

fn summarise_refused_text_in(locale: Locale, code: &str, not_started: u64) -> String {
    let reason = if code == "template_changed" {
        Key::MaintenanceBulkRefusedTemplate
    } else {
        Key::MaintenanceBulkRefusedApproval
    };
    let mut text = t_in(locale, reason).to_owned();
    if not_started > 0 {
        text.push(' ');
        text.push_str(&plural_in(
            locale,
            PluralKey::MaintenanceBulkRefusedRemaining,
            not_started,
        ));
    }
    text
}

fn summarise_counts(value: &Value) -> Option<(usize, usize, usize, u64)> {
    Some((
        usize::try_from(value["enriched"].as_u64()?).ok()?,
        usize::try_from(value["queued"].as_u64()?).ok()?,
        usize::try_from(value["failed"].as_u64()?).ok()?,
        value["skipped_existing"].as_u64().unwrap_or(0),
    ))
}

fn recheck_feedback(locale: Locale, value: &Value) -> Option<(StatusKind, String)> {
    let skipped_busy = value["total"]["skipped_busy"].as_u64()?;
    let changed = value["total"]["skipped_preview_changed"]
        .as_u64()
        .unwrap_or(0);
    let mut words = recheck_counts(locale, value)?;
    if changed > 0 {
        words.push_str("   ·   ");
        words.push_str(&count_label(locale, Key::MaintenanceChanged, changed));
    }
    Some((completion_kind(skipped_busy > 0 || changed > 0), words))
}

fn retention_feedback(locale: Locale, value: &Value) -> Option<(StatusKind, String)> {
    let mut words = counts(
        locale,
        value,
        &[
            ("recordings", Key::MaintenanceDeleted),
            ("enrollment_files_removed", Key::MaintenanceReadingsDeleted),
            ("leftovers_removed", Key::MaintenanceLeftoversRemoved),
            ("due_dates_updated", Key::MaintenanceDates),
            ("kept_for_live_jobs", Key::MaintenanceHeldJobs),
        ],
    )?;
    if let Some(kept) = value["recordings_left_in_place"]
        .as_u64()
        .filter(|n| *n > 0)
    {
        words.push_str("   ·   ");
        words.push_str(&count_label(locale, Key::MaintenanceLeft, kept));
    }
    let waiting = value["pending"].as_u64().unwrap_or(0);
    let unreadable = value["unreadable"].as_u64()? > 0 || waiting > 0;
    if waiting > 0 {
        words.push_str(". ");
        words.push_str(&plural_in(
            locale,
            PluralKey::MaintenanceWaitingRemovals,
            waiting,
        ));
    } else if unreadable {
        words.push_str(". ");
        words.push_str(t_in(locale, Key::MaintenanceUnchecked));
    }
    let stop = retention_interruption(value);
    if let Some(reason) = &stop {
        words.push('\n');
        words.push_str(&retention_stop_in(locale, reason));
    }
    for (recording, index) in retention_items(value) {
        if let Some((files, legacy)) = LeftInPlace::items(recording) {
            let title = recording_label(locale, index, recording["title"].as_str());
            let label = if index.is_some() {
                fmt_in(locale, Key::MaintenanceTitle, &[("title", &title)])
            } else {
                title
            };
            words.push_str(&format!(
                "\n{label} · {}",
                retained_words_in(
                    locale,
                    &files,
                    legacy,
                    recording["recording_outcome"] == "left_in_place"
                )
            ));
        }
    }
    Some((
        completion_kind(stop.is_some() || unreadable || value["kept_for_live_jobs"].as_u64()? > 0),
        words,
    ))
}

fn retention_stop_in(locale: Locale, stop: &broscribe_core::retention::Interruption) -> String {
    use broscribe_core::retention::StopReason;
    let reason = match &stop.reason {
        StopReason::TargetChanged
            if stop
                .changed_target
                .as_deref()
                .is_some_and(|id| id.starts_with("readings:")) =>
        {
            Key::MaintenanceStopReadings
        }
        StopReason::TargetChanged => Key::MaintenanceStopRecording,
        StopReason::PolicyChanged => Key::MaintenanceStopPolicy,
        StopReason::PendingWriteFailed => Key::MaintenanceStopPending,
        StopReason::ProgressWriteFailed => Key::MaintenanceStopProgress,
        StopReason::Failed { code, .. } if code == "library_busy" => Key::MaintenanceStopBusy,
        StopReason::Failed { .. } => Key::MaintenanceStopFailed,
    };
    let mut parts = vec![t_in(locale, reason).to_owned()];
    if !stop.untouched_targets.is_empty() {
        let readings = stop
            .untouched_targets
            .iter()
            .any(|id| id.starts_with("readings:"));
        let key = match (readings, stop.reason == StopReason::TargetChanged) {
            (true, true) => PluralKey::MaintenanceUntouchedOtherRemovals,
            (true, false) => PluralKey::MaintenanceUntouchedRemovals,
            (false, true) => PluralKey::MaintenanceUntouchedOther,
            (false, false) => PluralKey::MaintenanceUntouched,
        };
        parts.push(plural_in(locale, key, stop.untouched_targets.len() as u64));
    }
    parts.push(t_in(locale, Key::MaintenanceStopRetry).into());
    parts.join(" ")
}

// Support details use the original CLI wording in every locale.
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
    let mut details: Vec<_> = retention_items(value)
        .filter_map(|(recording, index)| {
            let (files, _) = LeftInPlace::items(recording)?;
            let title = match index {
                None => "Leftover cleanup".to_owned(),
                Some(number) => recording["title"]
                    .as_str()
                    .filter(|title| !title.trim().is_empty())
                    .map_or_else(|| format!("Recording {number}"), str::to_owned),
            };
            Some(format!("{title}\n{}", retained_details(recording, &files)))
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

fn retention_items(value: &Value) -> impl Iterator<Item = (&Value, Option<usize>)> {
    value["deleted"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, item)| {
            (
                item,
                Some(item["number"].as_u64().map_or(index + 1, |n| n as usize)),
            )
        })
        .chain(std::iter::once((value, None)))
        .filter(|(item, _)| {
            item["left_in_place"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
        })
}

fn retained_words_in(locale: Locale, files: &[LeftItem], legacy: bool, saved: bool) -> String {
    let mut words = LeftInPlace::words_in(files, legacy, locale);
    if saved {
        words.push(' ');
        words.push_str(t_in(locale, Key::MaintenanceSavedOverride));
    }
    words
}

fn retained_details(recording: &Value, files: &[LeftItem]) -> String {
    let mut details = LeftInPlace::details(recording, files);
    if recording["recording_outcome"] == "left_in_place" {
        details.push('\n');
        details.push_str(broscribe_core::retention::RETAINED_RECORDING_SAVED);
    }
    details
}

fn recording_label(locale: Locale, index: Option<usize>, title: Option<&str>) -> String {
    match index {
        Some(number) => title.filter(|t| !t.trim().is_empty()).map_or_else(
            || {
                fmt_in(
                    locale,
                    Key::MaintenanceRecording,
                    &[("number", &integer_in(locale, number))],
                )
            },
            str::to_owned,
        ),
        None => t_in(locale, Key::MaintenanceLeftovers).to_owned(),
    }
}

fn rebuild_feedback(locale: Locale, value: &Value) -> Option<Feedback> {
    let words = counts(
        locale,
        value,
        &[
            ("meetings", Key::MaintenanceMeetingsIndexed),
            ("people", Key::MaintenancePeopleIndexed),
            ("vectors_pruned", Key::MaintenancePruned),
        ],
    )?;
    let skipped = value["skipped"].as_u64()?;
    let mut feedback = vec![(
        completion_kind(skipped > 0),
        format!("{} {words}", t_in(locale, Key::MaintenanceRebuilt)),
    )];
    if skipped > 0 {
        feedback.push((
            StatusKind::Attention,
            plural_in(locale, PluralKey::MaintenanceNotIndexed, skipped),
        ));
    }
    if value["vectors_error"] == true {
        feedback.push((
            StatusKind::Attention,
            t_in(locale, Key::MaintenanceVectorsFailed).into(),
        ));
    } else if let Some(vectors) = value["vectors"].as_object() {
        let pending = vectors.get("pending")?.as_u64()?;
        let embedded = vectors.get("embedded")?.as_u64()?;
        let stale = vectors.get("stale")?.as_u64()?;
        feedback.push((
            completion_kind(stale > 0),
            fmt_in(
                locale,
                Key::MaintenanceVectors,
                &[
                    ("embedded", &count_in(locale, embedded)),
                    ("pending", &count_in(locale, pending)),
                    ("stale", &count_in(locale, stale)),
                ],
            ),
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

fn doctor_feedback(locale: Locale, value: &Value) -> Option<Feedback> {
    let rows = value["checks"].as_array()?;
    rows.iter()
        .map(|check| {
            use broscribe_ipc::recording_words::{
                JOURNAL_LIBRARY_MISMATCH, JOURNAL_LIBRARY_UNKNOWN,
            };
            let name = t_in(
                locale,
                match check["check"].as_str()? {
                    "config" => Key::SettingsTitle,
                    "setup" => Key::MaintenanceDoctorSetup,
                    "library" => Key::LibraryListTitle,
                    "index" => Key::SettingsSpeechSearchIndexHeading,
                    "model_migration" => Key::MaintenanceDoctorMigration,
                    "model" => Key::SettingsProvidersDefaultModelLabel,
                    "models" => Key::MaintenanceDoctorModels,
                    "me" => Key::MaintenanceDoctorVoice,
                    "ffmpeg" => Key::MaintenanceDoctorFfmpeg,
                    "decoders" => Key::MaintenanceDoctorDecoders,
                    "daemon" => Key::SettingsAgentHeading,
                    "encoder" => Key::MaintenanceDoctorEncoder,
                    "playback" => Key::MaintenanceDoctorPlayback,
                    "meeting_readers" => Key::MaintenanceDoctorReaders,
                    "capture" => Key::MaintenanceDoctorCapture,
                    "window_titles" => Key::MaintenanceDoctorTitles,
                    "pending_journal" => Key::MaintenanceDoctorJournal,
                    JOURNAL_LIBRARY_MISMATCH => Key::MaintenanceDoctorMismatch,
                    JOURNAL_LIBRARY_UNKNOWN => Key::MaintenanceDoctorUnverified,
                    "library_integrity" => Key::MaintenanceDoctorIntegrity,
                    "due_deletions" => Key::MaintenanceDoctorDue,
                    "integrations" => Key::SettingsPageCalendarsTitle,
                    _ => Key::MaintenanceDoctorOther,
                },
            );
            let (kind, status) = match check["state"].as_str()? {
                "ok" => (StatusKind::Done, t_in(locale, Key::MaintenancePassed)),
                "unknown" => (StatusKind::Attention, t_in(locale, Key::MaintenanceUnknown)),
                "problem" if check["required"].as_bool()? => (
                    StatusKind::Failed,
                    t_in(locale, Key::ActivityBadgeAttention),
                ),
                "problem" => (
                    StatusKind::Attention,
                    t_in(locale, Key::ActivityBadgeAttention),
                ),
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
            t_in(locale, Key::MaintenanceLibraryClean).into(),
        )
    } else {
        (
            StatusKind::Attention,
            t_in(locale, Key::MaintenanceLibraryAttention).into(),
        )
    }];
    let groups = [
        (
            "index",
            Key::SettingsSpeechSearchIndexHeading,
            &[
                ("meetings", Key::MaintenanceMeetingsPending),
                ("people", Key::MaintenancePeoplePending),
            ][..],
        ),
        (
            "lifecycle",
            Key::MaintenanceLibraryFiles,
            &[
                ("pending_deletions", Key::FeedbackSettingsRepairDeletions),
                ("orphan_temp_files", Key::FeedbackSettingsRepairTemps),
                ("pending_discards", Key::MaintenanceDiscards),
                ("unpublished_meetings", Key::MaintenanceUnpublished),
                ("unidentified_folders", Key::MaintenanceUnidentified),
                ("unaccounted_staged", Key::MaintenanceUnaccounted),
                (
                    "unreadable_deletion_markers",
                    Key::MaintenanceDeletionMarkers,
                ),
            ][..],
        ),
        (
            "identity",
            Key::MaintenanceVoiceData,
            &[
                ("unusable_samples", Key::MaintenanceUnusable),
                ("unreadable_voiceprints", Key::MaintenanceUnreadableProfiles),
                ("unreadable_live_sidecars", Key::MaintenanceUnreadableLive),
            ][..],
        ),
        (
            "retention",
            Key::MaintenanceRetention,
            &[
                ("due_deletions", Key::MaintenanceDue),
                ("unreadable_meetings", Key::MaintenanceMeetingsUnreadable),
                ("unreadable_jobs", Key::MaintenanceJobsUnreadable),
            ][..],
        ),
    ];
    for (key, label, fields) in groups {
        if let Some(words) = counts(locale, &value[key], fields) {
            lines.push((StatusKind::Info, words));
        } else {
            lines.push((
                StatusKind::Attention,
                format!(
                    "{} · {}",
                    t_in(locale, label),
                    t_in(locale, Key::MaintenanceUnavailable)
                ),
            ));
        }
    }
    if value["index"]["rebuild"].as_bool() == Some(true) {
        lines.push((
            StatusKind::Attention,
            t_in(locale, Key::MaintenanceNeedsRebuild).into(),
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
            t_in(locale, Key::MaintenanceQueue).into(),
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

const TEMP_REPAIR_COUNTS: [(&str, Key); 2] = [
    ("removed", Key::MaintenanceTempsRemoved),
    ("orphan_temp_files", Key::MaintenanceFilesLeft),
];
const IDENTITY_REPAIR_COUNTS: [(&str, Key); 2] = [
    ("samples_removed", Key::MaintenanceSamplesRemoved),
    ("rechecks_requested", Key::MaintenanceRechecksRequested),
];

fn partial_counts(locale: Locale, value: &Value, fields: &[(&str, Key)]) -> String {
    fields
        .iter()
        .filter_map(|(key, label)| Some(count_label(locale, *label, value[*key].as_u64()?)))
        .collect::<Vec<_>>()
        .join("   ·   ")
}

const INDEX_REPAIR_COUNTS: [(&str, Key); 3] = [
    ("meetings", Key::MaintenanceMeetingsUpdated),
    ("people", Key::MaintenancePeopleUpdated),
    ("skipped", Key::MaintenanceSkipped),
];
const INDEX_REBUILD_COUNTS: [(&str, Key); 3] = [
    ("meetings", Key::MaintenanceMeetingsIndexed),
    ("people", Key::MaintenancePeopleIndexed),
    ("skipped", Key::MaintenanceSkipped),
];

fn repaired_index_counts(result: &Value) -> (&Value, Key, CountFields) {
    let repaired = &result["repaired"];
    if repaired["rebuilt"].is_null() {
        (repaired, Key::MaintenanceRepaired, &INDEX_REPAIR_COUNTS)
    } else {
        (
            &repaired["rebuilt"],
            Key::MaintenanceRebuilt,
            &INDEX_REBUILD_COUNTS,
        )
    }
}

fn repair_preview_reason_key(reason: broscribe_core::confirmation::RepairPreviewReason) -> Key {
    use broscribe_core::confirmation::RepairPreviewReason as Reason;
    match reason {
        Reason::SearchDestinationChanged => Key::FeedbackSettingsRepairSearch,
        Reason::FullRebuildNeeded => Key::FeedbackSettingsRepairFull,
        Reason::UpgradeBackfillNeeded => Key::FeedbackSettingsRepairUpgrade,
        Reason::SavedMeetingsNeedRepair => Key::FeedbackSettingsRepairImports,
        Reason::ManualActionsNeedRepair => Key::FeedbackSettingsRepairActions,
        Reason::MoreItemsNeedRepair => Key::FeedbackSettingsRepairMore,
        Reason::SkippedMeetingReadable => Key::FeedbackSettingsRepairReadable,
        Reason::ManualActionsChanged => Key::FeedbackSettingsRepairActionsChanged,
        Reason::MeetingsAndPeopleChanged => Key::FeedbackSettingsRepairBothChanged,
        Reason::MeetingsChanged => Key::FeedbackSettingsRepairMeetingsChanged,
        Reason::PeopleChanged => Key::FeedbackSettingsRepairPeopleChanged,
    }
}

/// The CLI uses the same preview_changed code for independent repair
/// scopes. Localize by structured reason ID and never echo file data.
fn repair_preview_change_in(
    locale: Locale,
    scope: RepairScope,
    result: &Value,
    message: &str,
) -> String {
    if scope == RepairScope::Identity && result["person_id"].is_string() {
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
    if let Some(reason) = result.get("reason").and_then(|value| {
        serde_json::from_value::<broscribe_core::confirmation::RepairPreviewReason>(value.clone())
            .ok()
    }) {
        return i18n::t_in(locale, repair_preview_reason_key(reason)).to_owned();
    }
    CliError::answered(broscribe_core::confirmation::CHANGED_CODE, message).user_text_in(locale)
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
                let mut completed = partial_counts(locale, report, fields);
                if let Some(removed) = result["repaired"]["removed"].as_u64().filter(|n| *n > 0) {
                    if !completed.is_empty() {
                        completed.push_str("   ·   ");
                    }
                    completed.push_str(&count_label(locale, Key::MaintenanceIndexRemoved, removed));
                }
                completed
            }
            RepairScope::Temps => partial_counts(locale, result, &TEMP_REPAIR_COUNTS),
            RepairScope::Deletions => String::new(),
            RepairScope::Identity => partial_counts(locale, result, &IDENTITY_REPAIR_COUNTS),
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
            let mut words = counts(locale, report, fields)?;
            if result["narrowed_since_preview"] == true {
                words.push_str(". ");
                words.push_str(t_in(locale, Key::MaintenanceNarrowed));
            }
            return Some((
                completion_kind(report["skipped"].as_u64()? > 0),
                format!("{} {words}", t_in(locale, label)),
            ));
        }
        RepairScope::Temps => (
            t_in(locale, Key::MaintenanceTempsDone),
            counts(locale, result, &TEMP_REPAIR_COUNTS),
            result["orphan_temp_files"].as_u64()? > 0,
        ),
        RepairScope::Deletions => {
            result["pending"].as_u64()?;
            return Some((
                StatusKind::Done,
                t_in(locale, Key::MaintenanceDeletionsDone).into(),
            ));
        }
        RepairScope::Identity => {
            let mut words = counts(locale, result, &IDENTITY_REPAIR_COUNTS)?;
            let waiting = result["rechecks_requested"].as_u64()? > 0
                && value["agent_notified"].as_bool() == Some(false);
            if waiting {
                words.push_str(". ");
                words.push_str(t_in(locale, Key::MaintenanceQueued));
            }
            (
                t_in(locale, Key::MaintenanceIdentityDone),
                Some(words),
                waiting,
            )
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
        let interruption = retention_interruption(&report).unwrap();
        assert_eq!(
            retention_stop_in(Locale::EnUs, &interruption),
            retention_stop(&report).unwrap()
        );
        for (locale, words) in [
            (Locale::PtBr, "1 outra gravação permaneceu intacta"),
            (Locale::FrFr, "1 autre enregistrement est resté intact"),
        ] {
            let message = retention_stop_in(locale, &interruption);
            assert!(message.contains(words), "{message}");
            assert!(!message.contains("m-00000"));
        }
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
        let interruption = retention_interruption(&report).unwrap();
        assert_eq!(
            retention_stop_in(Locale::EnUs, &interruption),
            retention_stop(&report).unwrap()
        );
        for (locale, words) in [
            (Locale::PtBr, "2 outras remoções previstas"),
            (Locale::FrFr, "2 autres suppressions prévues"),
        ] {
            let message = retention_stop_in(locale, &interruption);
            assert!(message.contains(words), "{message}");
        }
    }

    #[test]
    fn maintenance_results_translate_without_carrying_doctor_details_or_meeting_content() {
        let doctor = display_report(
            Doctor,
            &json!({"checks": [
                {"check":"library_integrity","state":"ok","detail":"/synthetic/private"},
                {"check":"capture","state":"unknown","detail":"synthetic account"},
                {"check":"config","state":"problem","required":true,"detail":"synthetic configuration"}
            ]}),
        );
        assert!(!doctor.to_string().contains("synthetic"));
        let summary = display_report(
            Summarise,
            &json!({
                "enriched":[{"summary":"synthetic summary"}], "queued":[],
                "failed":[], "skipped_existing":1234,
            }),
        );
        assert!(!summary.to_string().contains("synthetic"));
        for (locale, expected, count) in [
            (
                Locale::PtBr,
                "Integridade da biblioteca · Aprovado",
                "1.234",
            ),
            (
                Locale::FrFr,
                "Intégrité de la bibliothèque · Réussi",
                "1 234",
            ),
            (Locale::EnUs, "Library integrity · Passed", "1,234"),
        ] {
            let feedback = feedback_in(locale, &Request::Doctor, &doctor).unwrap();
            assert_eq!(feedback[0], (StatusKind::Done, expected.into()));
            assert_eq!(feedback[1].0, StatusKind::Attention);
            assert_eq!(feedback[2].0, StatusKind::Failed);
            let feedback = feedback_in(
                locale,
                &Request::Summarise {
                    include_outdated: false,
                },
                &summary,
            )
            .unwrap();
            assert_eq!(feedback.len(), 1);
            assert!(feedback[0].1.contains(count));
        }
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
        assert_eq!(retention_items(&report).count(), 2);
        let (_, words) =
            retention_feedback(Locale::EnUs, &display_report(Retention, &report)).unwrap();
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
        let (_, words) =
            retention_feedback(Locale::EnUs, &display_report(Retention, &report)).unwrap();
        assert!(words.contains("backup.wav"), "{words}");
        assert!(!words.contains("“Leftover cleanup”"), "{words}");
        let details = retention_details(&report).unwrap();
        assert!(
            details.contains("/synthetic/meeting/backup.wav"),
            "{details}"
        );
        assert_eq!(retention_items(&report).count(), 1);
    }

    #[test]
    fn r12_maintenance_activity_keeps_partial_results_distinct_from_failures() {
        let report = json!({
            "meetings": 2, "people": 1, "vectors_pruned": 0, "skipped": ["synthetic-file"]
        });
        assert!(matches!(
            activity_outcome_in(Locale::EnUs, Rebuild, &display_report(Rebuild, &report)),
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
            activity_outcome_in(Locale::EnUs, Summarise, &display_report(Summarise, &report)),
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
            activity_outcome_in(Locale::EnUs, Summarise, &display_report(Summarise, &report)),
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
                "index": {
                    "status": "preview_changed",
                    "reason": "meetings_changed",
                    "message": "Meeting files changed since the preview.",
                },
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
    fn repair_preview_reasons_localize_from_structured_id_and_fall_back_safely() {
        use broscribe_core::confirmation::RepairPreviewReason;

        for reason in RepairPreviewReason::ALL {
            let scope = if reason == RepairPreviewReason::SearchDestinationChanged {
                RepairScope::Identity
            } else {
                RepairScope::Index
            };
            let error = broscribe_core::Error::RepairPreviewChanged(reason);
            assert_eq!(error.code(), broscribe_core::confirmation::CHANGED_CODE);
            let report = json!({
                "scopes": {
                    scope.key(): {
                        "status": "preview_changed",
                        "code": error.code(),
                        "reason": reason,
                        "message": "reworded prose /synthetic/private",
                    }
                }
            });
            let report = display_report(Repair, &report);
            for locale in Locale::ALL {
                let (kind, words) = repair_feedback_in(locale, scope, &report).unwrap();
                assert_eq!(kind, StatusKind::Attention);
                assert!(
                    words.contains(i18n::t_in(locale, repair_preview_reason_key(reason))),
                    "{reason:?} in {locale:?}: {words}"
                );
                assert!(!words.contains("/synthetic"));
            }
        }
        // Unknown or omitted reason falls back without echoing raw error prose.
        for reason in [json!("future_reason"), Value::Null] {
            let report = json!({
                "scopes": {
                    "index": {
                        "status": "preview_changed",
                        "reason": reason,
                        "message": "raw detail /synthetic/private",
                    }
                }
            });
            for locale in Locale::ALL {
                let (_, words) = repair_feedback_in(locale, RepairScope::Index, &report).unwrap();
                assert!(!words.contains("/synthetic"));
            }
        }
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
        let (kind, words) = recheck_feedback(Locale::EnUs, &answer).unwrap();
        assert_eq!(kind, StatusKind::Attention);
        assert!(words.contains("Busy meetings skipped · 4"));
        let mut applied = answer;
        applied["total"]["skipped_busy"] = 0.into();
        applied["total"]["skipped_preview_changed"] = 2.into();
        let (kind, words) = recheck_feedback(Locale::EnUs, &applied).unwrap();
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
        let lines = rebuild_feedback(
            Locale::EnUs,
            &display_report(
                Rebuild,
                &json!({
                    "meetings": 2, "people": 1, "vectors_pruned": 6,
                    "skipped": [{ "path": "synthetic", "error": "unreadable" }],
                    "vectors": { "pending": 3, "embedded": 1, "stale": 2 }, "vectors_error": null,
                }),
            ),
        )
        .unwrap();
        assert_eq!(lines[0].0, StatusKind::Attention);
        assert!(lines[0].1.contains("Unused search vectors removed · 6"));
        assert!(lines[1].1.contains("1 library file could not be indexed"));
        assert_eq!(lines[2].0, StatusKind::Attention);
        assert!(lines[2].1.contains("1 of 3 missing vectors saved"));
    }

    #[test]
    fn unreadable_folders_warn_even_when_there_is_no_retention_work() {
        for jobs in [0, 1] {
            let preview = json!({"unreadable": 2, "unreadable_jobs": jobs, "pending": []});
            assert!(!retention_has_work(&preview));
            let feedback = CommandFeedback::empty_retention(&preview);
            for locale in Locale::ALL {
                let lines = feedback.render_in(locale, Retention);
                assert_eq!(lines.len(), 1 + jobs);
                assert_eq!(
                    lines[0],
                    (
                        StatusKind::Attention,
                        plural_in(locale, PluralKey::RetentionUnreadableFolders, 2)
                    )
                );
            }
        }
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
        let (kind, words) =
            retention_feedback(Locale::EnUs, &display_report(Retention, &preview)).unwrap();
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
            Request::Summarise {
                include_outdated: false,
            },
            Request::Summarise {
                include_outdated: true,
            },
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
    fn diagnostics_only_copies_on_request_and_relabels_its_receipt(cx: &mut gpui::TestAppContext) {
        use super::super::tests::{TestCli, settings_root_window_with};
        let dir = tempfile::tempdir().unwrap();
        let report = json!({"checks": 2, "state": "ok"});
        let expected = serde_json::to_string_pretty(&report).unwrap();
        let cli = TestCli::fake(move |_, _| Ok(report.clone()));
        let (_, view, visual) = settings_root_window_with(cx, dir.path(), Config::default(), cli);
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::About, window, cx);
            view.run_maintenance(Request::Diagnostics, cx);
        });
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert_eq!(cx.read_from_clipboard().unwrap().text().unwrap(), expected);
            cx.write_to_clipboard(ClipboardItem::new_string("synthetic replacement".into()));
        });
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                window.refresh();
                window.draw(cx).clear(cx);
                let result = &view.read(cx).maintenance.feedback[&Diagnostics];
                assert_eq!(
                    result.render_in(locale, Diagnostics),
                    vec![(StatusKind::Done, t_in(locale, Key::AboutCopied).to_owned())]
                );
                assert_eq!(
                    cx.read_from_clipboard().unwrap().text().unwrap(),
                    "synthetic replacement"
                );
            });
        }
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
            (
                Request::Summarise {
                    include_outdated: false,
                },
                "enrich --all",
            ),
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
                    Request::Summarise { .. } | Request::Recheck => json!({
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
            for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    window.refresh();
                });
                let words = description(visual);
                assert!(
                    words.contains(t_in(locale, Key::MaintenanceTimingKeep)),
                    "{command}: {words}"
                );
            }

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

            // This time the preview stays unchanged, even though its language
            // changed after the CLI supplied the original confirmation token.
            visual.update(|window, cx| {
                i18n::apply_locale(Locale::FrFr, cx);
                window.refresh();
            });
            assert!(
                description(visual).contains(t_in(Locale::FrFr, Key::MaintenanceTimingImmediate))
            );
            click(visual, "settings-operation-accept", Role::Button);
            let calls = applied();
            assert_eq!(calls.len(), 1, "{command}");
            assert!(calls[0].contains("--expect-preview approved-processed-2"));
            visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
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

        for request in [
            Request::Summarise {
                include_outdated: false,
            },
            Request::Recheck,
        ] {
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
            for (locale, deleted, problem) in [
                (
                    Locale::EnUs,
                    "Recordings deleted · 1",
                    "couldn’t save removal progress",
                ),
                (
                    Locale::PtBr,
                    "Gravações excluídas · 1",
                    "salvar o progresso da remoção",
                ),
                (
                    Locale::FrFr,
                    "Enregistrements supprimés · 1",
                    "enregistrer la progression de la suppression",
                ),
            ] {
                visual.update(|window, cx| {
                    i18n::apply_locale(locale, cx);
                    window.refresh();
                });
                visual.run_until_parked();
                visual.update(|window, cx| {
                    let has_receipt =
                        |words: &str| words.contains(deleted) && words.contains(problem);
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert!(
                        tree.nodes.iter().any(|node| has_receipt(&node.name)),
                        "{locale:?}"
                    );
                    let feed = state.read(cx).activity().read(cx);
                    assert!(
                        feed.items().iter().any(|item| {
                            item.state == ActivityState::DoneWithProblems
                                && has_receipt(&item.progress.words)
                        }),
                        "{locale:?}"
                    );
                });
            }
            visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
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
                let request = Request::Summarise {
                    include_outdated: false,
                };
                view.set_page(request.owning_pane(), window, cx);
                let approval = MaintenanceApproval {
                    request: request.clone(),
                    answer: Rc::new(answer.clone()),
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
                view.maintenance.feedback[&Summarise].render_in(Locale::EnUs, Summarise),
                vec![(
                    StatusKind::Attention,
                    "The confirmed action wasn’t run. Preview it again to continue.".into()
                )],
            );
        });
    }

    #[test]
    fn bulk_summary_confirmation_discloses_due_recordings_and_remote_search_input() {
        let spec = preview_spec(
            &Request::Summarise {
                include_outdated: false,
            },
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
        let sharing = &spec.warning.as_ref().unwrap().1;
        assert!(sharing.contains("can send meeting dates, transcript text"));
        assert!(spec.goes[0].1.contains("After the batch saves summaries"));
        assert!(spec.goes[0].1.contains("2 recordings due"));
        assert!(spec.goes[0].1.contains("7 days after the meeting started"));
        assert!(spec.goes[1].1.contains("after its jobs finish"));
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
                &Request::Summarise {
                    include_outdated: false,
                },
                &json!({ "dry_run": true, "meetings": 3 })
            )
            .is_err()
        );
    }

    #[gpui::test]
    fn f33_include_outdated_checkbox_flows_through_preview_disclosure_and_apply(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::tests::TestCli;
        use crate::ui::a11y_tree::draw_and_read;
        use crate::ui::kit::dialog_gate::{click, draw};

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("commands");
        let preview_file = dir.path().join("preview.json");
        let retention = json!({
            "dry_run": true, "policy": "keep", "recordings": 0, "bytes": 0,
            "kept_for_live_jobs": 0, "kept_for_live_jobs_bytes": 0,
            "enrollment_files_removed": 0, "leftovers_removed": 0,
            "due_dates_updated": 0, "unreadable": 0, "unreadable_people": 0,
            "unreadable_jobs": 0,
        });
        let make_preview = |scope: &str, missing: u64, replacing: u64, token: &str| {
            json!({
                "dry_run": true,
                "scope": scope,
                "meetings": missing + replacing,
                "missing": missing,
                "replacing": replacing,
                "summary_providers": ["Example Summary"],
                "provider_confirmation": "summary-approved",
                "preview_confirmation": token,
                "after_save": {
                    "remote_search_provider": null,
                    "search_confirmation": "search-approved",
                    "retention": retention,
                },
            })
        };
        std::fs::write(
            &preview_file,
            make_preview("missing_and_outdated", 1, 2, "outdated-token").to_string(),
        )
        .unwrap();

        let cli = TestCli::fake({
            let log = log.clone();
            let preview_file = preview_file.clone();
            move |req, _| {
                let full = req.full_joined();
                crate::test_support::append_log_line(&log, &full);
                if full.contains("--dry-run") {
                    let bytes = std::fs::read(&preview_file).unwrap();
                    crate::test_support::cli_result_raw(0, &bytes)
                } else {
                    // Include-outdated execution omits skipped_existing.
                    Ok(json!({
                        "status": "complete",
                        "enriched": [{}, {}, {}],
                        "queued": [],
                        "failed": [],
                    }))
                }
            }
        });

        let mut config = Config::default();
        config.providers.insert(
            "openai-http".into(),
            broscribe_core::config::ProviderConfig {
                enabled: true,
                consented_at: Some(broscribe_core::schema::now()),
                ..Default::default()
            },
        );
        let (_, view, visual) =
            super::super::tests::settings_root_window_with(cx, dir.path(), config, cli);
        visual.simulate_resize(gpui::size(px(960.), px(1200.)));
        view.update_in(visual, |view, window, cx| {
            view.set_page(SettingsPage::SummariesAndAi, window, cx);
        });
        visual.run_until_parked();
        draw(visual);

        // Default is missing-only (unchecked).
        assert!(!view.read_with(visual, |v, _| v.maintenance.include_outdated_summaries));
        assert!(
            Request::Summarise {
                include_outdated: false
            }
            .preview_args()
            .unwrap()
            .iter()
            .any(|arg| arg == "--missing-only")
        );
        assert!(
            Request::Summarise {
                include_outdated: true
            }
            .preview_args()
            .unwrap()
            .iter()
            .any(|arg| arg == "--include-outdated")
        );
        assert!(
            !Request::Summarise {
                include_outdated: true
            }
            .preview_args()
            .unwrap()
            .iter()
            .any(|arg| arg == "--missing-only")
        );

        // Toggle "Include outdated summaries" via the UI checkbox.
        let checkbox = visual
            .debug_bounds("settings-batch-summary-include-outdated")
            .expect("include-outdated checkbox");
        visual.simulate_click(checkbox.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        assert!(view.read_with(visual, |v, _| v.maintenance.include_outdated_summaries));

        // Request preview -> runs enrich --all --include-outdated --dry-run and
        // discloses library-wide scope, replacement count, and manual action edits.
        view.update_in(visual, |view, window, cx| {
            let include_outdated = view.maintenance.include_outdated_summaries;
            view.request_maintenance(Request::Summarise { include_outdated }, window, cx);
        });
        visual.run_until_parked();
        draw(visual);
        let (dialog_text, stays_text) = visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            let stays = tree.read(tree.find("settings-summary-stays")).1.to_owned();
            let dialog = tree
                .nodes
                .into_iter()
                .find(|node| node.role == "AlertDialog")
                .expect("bulk summary confirmation dialog")
                .description;
            (dialog, stays)
        });
        assert!(dialog_text.contains("whole library"), "{dialog_text}");
        assert!(
            dialog_text.contains("2 meetings with an outdated summary that will be replaced"),
            "{dialog_text}"
        );
        assert!(
            stays_text.contains("manual edits to action items"),
            "{stays_text}"
        );
        assert!(
            !stays_text.contains("ecordings"),
            "stays must not claim recordings stay: {stays_text}"
        );

        // Confirm -> refreshes preview, then applies without --missing-only and with --expect-preview.
        click(visual, "settings-operation-accept", Role::Button);
        let commands = std::fs::read_to_string(&log).unwrap();
        let preview_lines: Vec<_> = commands
            .lines()
            .filter(|line| line.contains("enrich") && line.contains("--dry-run"))
            .collect();
        let apply_lines: Vec<_> = commands
            .lines()
            .filter(|line| line.contains("enrich") && line.contains("--yes"))
            .collect();
        assert_eq!(preview_lines.len(), 2, "{commands}");
        assert!(
            preview_lines
                .iter()
                .all(|l| l.contains("--include-outdated") && !l.contains("--missing-only")),
            "{commands}"
        );
        assert_eq!(apply_lines.len(), 1, "{commands}");
        assert!(
            apply_lines[0].contains("--include-outdated")
                && !apply_lines[0].contains("--missing-only"),
            "{commands}"
        );
        assert!(
            apply_lines[0].contains("--expect-preview outdated-token"),
            "{commands}"
        );
        view.read_with(visual, |view, _| {
            assert_eq!(
                view.maintenance.feedback[&Summarise].render_in(Locale::EnUs, Summarise),
                vec![(
                    StatusKind::Done,
                    "Summarized 3 · Queued 0 · Failed 0.".into()
                )]
            );
        });

        // Toggling the checkbox clears prior batch feedback; reopening the
        // BulkSummaries shortcut resets the checkbox back to missing-only.
        let checkbox = visual
            .debug_bounds("settings-batch-summary-include-outdated")
            .expect("include-outdated checkbox");
        visual.simulate_click(checkbox.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        view.read_with(visual, |view, _| {
            assert!(!view.maintenance.include_outdated_summaries);
            assert!(!view.maintenance.feedback.contains_key(&Summarise));
        });
        view.update_in(visual, |view, window, cx| {
            view.maintenance.include_outdated_summaries = true;
            view.focus_summary_section(
                crate::state::SummarySettingsSection::BulkSummaries,
                window,
                cx,
            );
        });
        visual.run_until_parked();
        assert!(!view.read_with(visual, |v, _| v.maintenance.include_outdated_summaries));

        // Outdated-only preview disclosure and scope mismatch guards.
        let outdated_only = preview_spec(
            &Request::Summarise {
                include_outdated: true,
            },
            &make_preview("missing_and_outdated", 0, 4, "t2"),
        )
        .unwrap();
        assert!(outdated_only.changes[0].1.contains(
            "4 meetings across the whole library with an outdated summary that will be replaced"
        ));
        assert!(
            preview_spec(
                &Request::Summarise {
                    include_outdated: true,
                },
                &make_preview("missing_only", 2, 0, "wrong-scope"),
            )
            .is_err()
        );
        assert!(
            preview_spec(
                &Request::Summarise {
                    include_outdated: false,
                },
                &make_preview("missing_and_outdated", 1, 1, "wrong-scope"),
            )
            .is_err()
        );

        // Zero-match include-outdated notice distinguishes itself from missing-only.
        std::fs::write(
            &preview_file,
            make_preview("missing_and_outdated", 0, 0, "empty").to_string(),
        )
        .unwrap();
        view.update_in(visual, |view, window, cx| {
            view.request_maintenance(
                Request::Summarise {
                    include_outdated: true,
                },
                window,
                cx,
            );
        });
        visual.run_until_parked();
        view.read_with(visual, |view, _| {
            assert_eq!(
                view.maintenance.feedback[&Summarise].render_in(Locale::EnUs, Summarise),
                vec![(
                    StatusKind::Info,
                    t_in(Locale::EnUs, Key::MaintenanceNoSummaryOrOutdated).to_owned()
                )]
            );
        });
    }

    #[gpui::test]
    fn bulk_summary_surfaces_exit_one_refused_report_and_unreadable_counts(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::tests::TestCli;

        // 1. Final-row refusal on exit 1 after a saved result preserves partial
        //    completion, approval reason, unreadable count, and retention receipt.
        let dir = tempfile::tempdir().unwrap();
        let refused_final = json!({
            "status": "refused",
            "enriched": [{"meeting_id": "m-0000a1"}],
            "queued": [],
            "failed": [{"meeting_id": "m-0000a2", "code": "template_changed", "message": "changed"}],
            "refused": {"meeting_id": "m-0000a2", "code": "template_changed", "message": "changed"},
            "interrupted": null,
            "not_started": [],
            "skipped_existing": 0,
            "unreadable": 2,
            "retention": {
                "recordings": 1,
                "enrollment_files_removed": 0,
                "leftovers_removed": 0,
                "due_dates_updated": 0,
                "kept_for_live_jobs": 0,
                "unreadable": 0,
            },
        });
        let raw_final = serde_json::to_vec(&refused_final).unwrap();
        let cli = TestCli::fake(move |req, _| {
            let full = req.full_joined();
            if full.contains("enrich") && full.contains("--yes") {
                crate::test_support::cli_result_raw(1, &raw_final)
            } else {
                Ok(json!({}))
            }
        });
        let (state, view, visual) =
            super::super::tests::settings_root_window_with(cx, dir.path(), Config::default(), cli);
        let req = Request::Summarise {
            include_outdated: false,
        };
        view.update_in(visual, |view, window, cx| {
            view.set_page(req.owning_pane(), window, cx);
            view.run_maintenance(req.clone(), cx);
        });
        visual.run_until_parked();
        view.read_with(visual, |view, cx| {
            let rendered = view.maintenance.feedback[&Summarise].render_in(Locale::EnUs, Summarise);
            assert!(
                rendered
                    .iter()
                    .any(|(kind, text)| *kind == StatusKind::Attention
                        && text.contains("Summarized 1")
                        && text.contains("Failed 1")),
                "{rendered:?}"
            );
            assert!(
                rendered
                    .iter()
                    .any(|(kind, text)| *kind == StatusKind::Attention
                        && text.contains("chosen template changed")),
                "{rendered:?}"
            );
            assert!(
                rendered
                    .iter()
                    .any(|(kind, text)| *kind == StatusKind::Attention
                        && text.contains("2 meetings could not be read and were skipped")),
                "{rendered:?}"
            );
            assert!(
                rendered
                    .iter()
                    .any(|(_, text)| text.contains("Recordings deleted · 1")),
                "{rendered:?}"
            );
            let feed = state.read(cx).activity().read(cx);
            assert!(
                feed.items().iter().any(|item| {
                    item.state == ActivityState::DoneWithProblems
                        && item.progress.words.contains("chosen template changed")
                        && item.progress.words.contains("Recordings deleted · 1")
                }),
                "{:?}",
                feed.items()
            );
        });

        // 2. Mid-batch approval refusal with unstarted tail reports remaining count.
        let mid_refused = display_report(
            Summarise,
            &json!({
                "status": "refused",
                "enriched": [{}],
                "queued": [],
                "failed": [{"meeting_id": "m-0000a2", "code": "confirmation_changed", "message": "changed"}],
                "refused": {"meeting_id": "m-0000a2", "code": "confirmation_changed", "message": "changed"},
                "not_started": ["m-0000a3", "m-0000a4"],
                "skipped_existing": 0,
                "unreadable": 0,
            }),
        );
        let mid_feedback = feedback_in(
            Locale::EnUs,
            &Request::Summarise {
                include_outdated: false,
            },
            &mid_refused,
        )
        .unwrap();
        assert!(
            mid_feedback
                .iter()
                .any(|(_, text)| text.contains("approved settings changed")
                    && text.contains("2 remaining meetings were not started")),
            "{mid_feedback:?}"
        );

        // 3. Preview with `meetings: 0` and `unreadable > 0` shows an Attention notice
        //    (never the ordinary empty-info notice), and `meetings > 0` with `unreadable > 0`
        //    discloses the skipped count in the confirmation caveat without paths.
        let dir2 = tempfile::tempdir().unwrap();
        let cli2 = TestCli::fake(|req, _| {
            if req.full_joined().contains("--dry-run") {
                Ok(json!({
                    "dry_run": true,
                    "scope": "missing_only",
                    "meetings": 0,
                    "missing": 0,
                    "replacing": 0,
                    "unreadable": 1,
                    "preview_confirmation": "tok",
                }))
            } else {
                Ok(json!({}))
            }
        });
        let (_, view2, visual2) = super::super::tests::settings_root_window_with(
            cx,
            dir2.path(),
            Config::default(),
            cli2,
        );
        view2.update_in(visual2, |view, window, cx| {
            view.set_page(SettingsPage::SummariesAndAi, window, cx);
            view.request_maintenance(
                Request::Summarise {
                    include_outdated: false,
                },
                window,
                cx,
            );
        });
        visual2.run_until_parked();
        view2.read_with(visual2, |view, _| {
            assert_eq!(
                view.maintenance.feedback[&Summarise].render_in(Locale::EnUs, Summarise),
                vec![(
                    StatusKind::Attention,
                    t_in(Locale::EnUs, Key::MaintenanceNoSummaryUnreadable).to_owned()
                )]
            );
        });

        let preview_with_unreadable = preview_spec(
            &Request::Summarise {
                include_outdated: false,
            },
            &json!({
                "dry_run": true,
                "scope": "missing_only",
                "meetings": 2,
                "missing": 2,
                "replacing": 0,
                "unreadable": 1,
                "summary_providers": ["Example Summary"],
                "after_save": {
                    "remote_search_provider": null,
                    "retention": {
                        "dry_run": true, "policy": "days:7", "recordings": 2,
                        "kept_for_live_jobs": 0, "leftovers_removed": 0,
                        "due_dates_updated": 0, "enrollment_files_removed": 0,
                        "unreadable": 0, "unreadable_people": 0, "unreadable_jobs": 0,
                    },
                },
            }),
        )
        .unwrap();
        assert!(
            preview_with_unreadable.changes.iter().any(|(id, text)| {
                *id == gpui::ElementId::from("settings-summary-unreadable")
                    && text == "1 meeting could not be read and was skipped."
            }),
            "{:?}",
            preview_with_unreadable.changes
        );
        assert!(
            preview_with_unreadable
                .goes
                .iter()
                .any(|(_, text)| text.contains("2 recordings due")),
            "{:?}",
            preview_with_unreadable.goes
        );
        assert_eq!(
            preview_with_unreadable
                .caveat
                .as_ref()
                .map(|(id, text)| (id, text.as_str())),
            Some((
                &gpui::ElementId::from("settings-follow-up-backups"),
                ssd_caveat_in(Locale::EnUs)
            )),
            "unreadable count must not overwrite the retention SSD/backup caveat"
        );
    }
}
