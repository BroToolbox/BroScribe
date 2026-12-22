//! "Delete meeting": a confirmation shared by the meeting header and the
//! recording panel's saved-recording notice (design §4, §7.1).
//!
//! - Opening it runs `broscribe delete <id> --dry-run --json`; the dialog
//!   lists what that plan removes (transcript and generated results, owned
//!   recording files, voice samples learned from the meeting, caches, queued
//!   jobs) and what stays (people, original files outside the library,
//!   exports). A recording moved into the library is the user's only copy:
//!   that gets an explicit warning.
//! - Confirmation runs `delete <id> --yes` or the displayed request's
//!   fenced `cleanup dismiss --from-other-profile` as a CLI child.
//! - Cancel, or closing the host, leaves the meeting intact.

use std::collections::BTreeMap;
use std::ffi::OsString;

use broscribe_core::MeetingId;
use broscribe_core::cleanup::{self, Doubt, LeftItem};
use broscribe_core::config::MeetingDeleteActions;
use gpui::component::WindowExt as _;
use gpui::{
    AnyWindowHandle, App, Context, Entity, EventEmitter, FocusHandle, IntoElement,
    ParentElement as _, Render, Styled as _, Window,
};
use serde_json::Value;

use super::removal_result::LeftInPlace;
use crate::i18n::{self, Key, Locale, PluralKey};
use crate::jobs::{ChildKind, CliError, failure_text};
use crate::state::{AppEvent, AppState};
use crate::ui::kit::{self, StatusKind};

/// `delete <id> --dry-run` or `delete <id> --yes` (the runner adds
/// `--library <lib> --json`).
pub fn delete_args(meeting_id: &MeetingId, confirmed: bool) -> Vec<OsString> {
    let mut args = super::settings::args([
        "delete",
        meeting_id.as_str(),
        if confirmed { "--yes" } else { "--dry-run" },
    ]);
    if !confirmed {
        args.push("--record-refusal".into());
    }
    args
}

pub(super) fn show_meeting_folder(state: &Entity<AppState>, id: &MeetingId, cx: &mut App) {
    let lib = state.read(cx).library().clone();
    let id = id.clone();
    let folder = cx.background_executor().spawn(async move {
        broscribe_core::lifecycle::meeting_folder(&lib, &id)
            .ok()
            .flatten()
            .map(|(dir, _)| dir)
    });
    cx.spawn(async move |cx| {
        if let Some(dir) = folder.await {
            cx.update(|cx| super::export::reveal_file(&dir, cx));
        }
    })
    .detach();
}

fn count(report: &Value, key: &str) -> u64 {
    report[key].as_u64().unwrap_or(0)
}

fn listed(report: &Value, key: &str) -> usize {
    report[key].as_array().map_or(0, Vec::len)
}

/// The consequences of deleting this meeting, as reported by the dry run.
#[derive(Clone, Debug, PartialEq)]
pub struct DeletePlan {
    removals: [(u64, PluralKey); 4],
    people: u64,
    kept: u64,
    left: Option<(Vec<LeftItem>, bool)>,
    only_copy: bool,
    remove_actions: u64,
    keep_actions: u64,
    details: Option<String>,
    token: Option<String>,
    changed: bool,
    manual: Option<LinkedActions>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct LinkedActions {
    count: u64,
    ask: bool,
    delete: bool,
    remember: bool,
}

impl LinkedActions {
    fn disposition(self) -> MeetingDeleteActions {
        if self.delete {
            MeetingDeleteActions::Delete
        } else {
            MeetingDeleteActions::Keep
        }
    }

    fn should_save(self, report: &Value) -> bool {
        self.ask
            && self.remember
            && report["preview_changed"] != true
            && (report["state"] == "deleted"
                || (report["state"] == "cleanup_pending"
                    && report["manual_actions_admitted"] == true))
    }
}

pub(super) struct DeletePlanWords {
    pub goes: Vec<String>,
    pub changes: Vec<String>,
    pub stays: Vec<String>,
    pub warning: Option<String>,
}

impl DeletePlan {
    fn read(report: &Value) -> Self {
        let linked = count(report, "manual_actions");
        let disposition = report["manual_actions_disposition"].as_str();
        let admitted = report["manual_actions_admitted"] == true;
        let manual = (linked > 0 || admitted).then_some(LinkedActions {
            count: linked,
            ask: !admitted && !matches!(disposition, Some("keep" | "delete")),
            delete: matches!(disposition, Some("delete")),
            remember: false,
        });
        let (remove_actions, keep_actions) =
            if let Some(choice) = manual.filter(|choice| !choice.ask) {
                // A Delete retry keeps changed or newly linked actions. Its original
                // disposition still goes to the CLI, even when every action survives.
                let remove = report["manual_actions_to_delete"]
                    .as_u64()
                    .unwrap_or(if choice.delete { linked } else { 0 });
                let keep = report["manual_actions_to_keep"]
                    .as_u64()
                    .unwrap_or_else(|| linked.saturating_sub(remove));
                (remove, keep)
            } else {
                (0, 0)
            };
        let left = LeftInPlace::items(report);
        let details = left
            .as_ref()
            .map(|(items, _)| LeftInPlace::details(report, items));
        Self {
            removals: [
                (
                    listed(report, "owned_audio") as u64,
                    PluralKey::DeleteMeetingFiles,
                ),
                (
                    count(report, "voice_samples"),
                    PluralKey::DeleteMeetingSamples,
                ),
                (
                    count(report, "playback_caches"),
                    PluralKey::DeleteMeetingCaches,
                ),
                (
                    count(report, "jobs_cancelled"),
                    PluralKey::DeleteMeetingJobs,
                ),
            ],
            people: count(report, "people_affected"),
            kept: listed(report, "referenced_originals_kept") as u64,
            left,
            only_copy: report["moved_original"] == true,
            remove_actions,
            keep_actions,
            details,
            token: report["preview_confirmation"].as_str().map(str::to_owned),
            changed: report["preview_changed"] == true,
            manual,
        }
    }

    pub(super) fn words_in(&self, locale: Locale) -> DeletePlanWords {
        let mut goes = vec![i18n::t_in(locale, Key::DeleteMeetingContent).to_owned()];
        for (n, key) in self.removals {
            if n > 0 {
                goes.push(i18n::plural_in(locale, key, n));
            }
        }
        let mut changes = Vec::new();
        if self.people > 0 {
            changes.push(i18n::plural_in(
                locale,
                PluralKey::DeleteMeetingPeople,
                self.people,
            ));
        }
        let mut stays = vec![
            i18n::t_in(locale, Key::DeleteMeetingKeepPeople).to_owned(),
            i18n::t_in(locale, Key::DeleteMeetingKeepExports).to_owned(),
        ];
        let left = self
            .left
            .as_ref()
            .map(|(items, legacy)| LeftInPlace::preview_words_in(items, *legacy, locale));
        if let Some(words) = left.filter(|words| !words.is_empty()) {
            stays.push(words);
        } else if self.kept > 0 {
            stays.push(i18n::plural_in(
                locale,
                PluralKey::DeleteMeetingOriginals,
                self.kept,
            ));
        }
        if self.remove_actions > 0 {
            goes.insert(
                0,
                i18n::plural_in(locale, PluralKey::DeleteManualRemove, self.remove_actions),
            );
        }
        if self.keep_actions > 0 {
            stays.insert(
                0,
                i18n::plural_in(locale, PluralKey::DeleteManualRetain, self.keep_actions),
            );
        }
        DeletePlanWords {
            goes,
            changes,
            stays,
            warning: self
                .only_copy
                .then(|| i18n::t_in(locale, Key::DeleteMeetingOnlyCopy).to_owned()),
        }
    }
}

/// What a finished `--yes` report tells the user.
#[cfg(test)]
pub fn deleted_text(report: &Value) -> String {
    DeletedText::read(report, false).text_in(Locale::EnUs)
}

/// The panel may still be showing a receipt after the language changes.
/// Keep only the display operands. Support details travel separately.
#[derive(Clone, Debug, PartialEq)]
pub struct DeletedText {
    pending: Option<(Key, PendingReason)>,
    left: Option<(Vec<broscribe_core::cleanup::LeftItem>, bool)>,
    save_failed: bool,
}

impl DeletedText {
    fn read(report: &Value, save_failed: bool) -> Self {
        let pending = PendingReason::read(report).map(|reason| {
            let lead = if report["files_removed"] == 0 && report["pending"]["untouched"] == true {
                Key::MeetingFailureNothingDeleted
            } else {
                Key::DeleteInterrupted
            };
            (lead, reason)
        });
        Self {
            pending,
            left: LeftInPlace::items(report),
            save_failed,
        }
    }

    pub fn text_in(&self, locale: Locale) -> String {
        let mut lines = if let Some((lead, reason)) = &self.pending {
            vec![
                i18n::t_in(locale, *lead).to_owned(),
                reason.words_in(locale),
            ]
        } else {
            let mut lines = vec![i18n::t_in(locale, Key::DeleteDone).to_owned()];
            if let Some((items, legacy)) = &self.left {
                lines.push(LeftInPlace::words_in(items, *legacy, locale));
            }
            lines
        };
        if self.save_failed {
            lines.push(i18n::t_in(locale, Key::DeleteManualSaveFailed).into());
        }
        lines.retain(|line| !line.is_empty());
        lines.join(" ")
    }
}

/// Keep structured reasons only. The CLI's English summary, private paths and
/// job identifiers never become visible or spoken text.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingReason {
    counts: BTreeMap<Doubt, u64>,
    wait: Option<Key>,
    remedy: Key,
    save_failed: bool,
}

impl PendingReason {
    fn read(report: &Value) -> Option<Self> {
        use Doubt::*;
        let waiting = report["pending_wait"].is_string();
        if !waiting && !report["pending_summary"].is_string() {
            return None;
        }
        let mut counts = BTreeMap::new();
        let mut unknown = false;
        for item in report["pending"]["items"].as_array().into_iter().flatten() {
            if let Ok(reason) = serde_json::from_value::<Doubt>(item["reason"].clone()) {
                *counts.entry(reason).or_default() += 1;
            } else {
                unknown = true;
            }
        }
        let has = |reason| counts.contains_key(&reason);
        let recording =
            report["pending_recording"] == true || has(RecordingInUse) || has(LegacyRecordingInUse);
        let job = has(InUse) || has(LegacyJobInUse);
        // The CLI can omit pending_wait when it can't confirm the owning
        // profile. A list of held items still calls for waiting, never moving.
        let only_held = !unknown
            && !counts.is_empty()
            && counts.keys().all(|reason| {
                matches!(
                    reason,
                    InUse | LegacyJobInUse | RecordingInUse | LegacyRecordingInUse
                )
            });
        // Full and legacy ledger repairs share a reason. Only the former
        // allows deleting the folder. Match the fixed core protocol values,
        // never infer that permission from a localized message.
        let ledger = match report["pending"]["advice"].as_str() {
            Some(cleanup::MEETING_LEDGER_ADVICE) => Some(Key::DeleteAdviceLedger),
            Some(cleanup::LEGACY_MEETING_LEDGER_ADVICE) => Some(Key::DeleteAdviceLegacy),
            _ => None,
        };
        let wait_only = waiting || only_held;
        let wait = match (wait_only || ledger.is_some(), job, recording) {
            (true, _, _) | (false, false, false) => None,
            (false, true, true) => Some(Key::DeleteWaitBoth),
            (false, true, false) => Some(Key::DeleteWaitJob),
            (false, false, true) => Some(Key::DeleteWaitRecording),
        };
        let remedy = match ledger {
            _ if wait_only && recording => Key::DeleteWaitingRecording,
            _ if wait_only => Key::DeleteWaitingJob,
            Some(advice) => advice,
            _ if unknown || counts.is_empty() => Key::ActivityCleanupStillNeedsAttention,
            _ if has(RestoreVoiceprints) => Key::DeleteAdvicePeople,
            _ if has(RestoreProfile) => Key::DeleteAdviceProfile,
            _ if has(OtherProfile) => Key::DeleteAdviceOwner,
            _ if has(RestoreLedger) || has(RestoreRemovalRecord) => Key::DeleteAdviceRecords,
            _ if has(RestoreMeeting) => Key::DeleteAdviceMeeting,
            _ if has(DuplicateMeeting) => Key::DeleteAdviceDuplicate,
            _ if has(NotUpdated) => Key::DeleteAdviceAccess,
            _ if counts.len() == 1 && has(Waiting) => Key::DeleteAdviceFinish,
            _ if has(ConfirmDiscard) || has(LegacyCapture) || has(RetainedCapture) => {
                Key::ActivityCleanupStillNeedsAttention
            }
            _ => Key::DeleteAdviceMove,
        };
        if waiting {
            counts.clear();
        }
        Some(Self {
            counts,
            wait,
            remedy,
            save_failed: false,
        })
    }

    fn words_in(&self, locale: Locale) -> String {
        use Doubt::*;
        let mut sentences = Vec::new();
        for (&reason, &n) in &self.counts {
            let key = match reason {
                Unreadable => PluralKey::DeleteReasonUnreadable,
                Damaged => PluralKey::DeleteReasonDamaged,
                OwnerUnknown => PluralKey::DeleteReasonOwner,
                LegacyJobInUse | InUse => PluralKey::DeleteReasonInUse,
                NotRegular => PluralKey::DeleteReasonType,
                OnlyCopy => PluralKey::DeleteReasonOnlyCopy,
                NotRemoved => PluralKey::DeleteReasonNotRemoved,
                NotUpdated => PluralKey::DeleteReasonNotUpdated,
                UnlistedRecording => PluralKey::DeleteReasonUnlisted,
                Waiting => PluralKey::DeleteReasonWaiting,
                LegacyRecordingInUse => PluralKey::DeleteReasonRecording,
                RecordingInUse => PluralKey::DeleteReasonUnsaved,
                RestoreProfile => PluralKey::DeleteReasonProfile,
                RestoreMeeting => PluralKey::DeleteReasonMeeting,
                DuplicateMeeting => PluralKey::DeleteReasonDuplicate,
                RestoreRemovalRecord => PluralKey::DeleteReasonRemoval,
                RestoreLedger => PluralKey::DeleteReasonLedger,
                RestoreVoiceprints => PluralKey::DeleteReasonVoice,
                Legacy | LegacyMarkerRead => PluralKey::DeleteReasonLegacy,
                OtherProfile => PluralKey::DeleteReasonOtherProfile,
                // Session-only states cannot safely offer a meeting remedy.
                ConfirmDiscard | LegacyCapture | RetainedCapture => continue,
            };
            sentences.push(i18n::plural_in(locale, key, n));
        }
        if let Some(wait) = self.wait {
            sentences.push(i18n::t_in(locale, wait).to_owned());
        }
        sentences.push(i18n::t_in(locale, self.remedy).to_owned());
        if self.save_failed {
            sentences.push(i18n::t_in(locale, Key::DeleteManualSaveFailed).to_owned());
        }
        sentences.join(" ")
    }
}

fn deletion_started(report: &Value) -> bool {
    report["deletion_started"] == true
        || (report["pending"].is_object()
            && (report["pending"]["untouched"] != true || count(report, "files_removed") > 0))
}

fn pending_phase(report: &Value) -> Option<DeletePhase> {
    let started = deletion_started(report);
    if let Some(args) = report["dismiss_foreign"].as_array() {
        return Some(DeletePhase::DismissForeign {
            legacy: report["dismiss_legacy"] == true,
            args: args
                .iter()
                .map(|arg| arg.as_str().map(OsString::from))
                .collect::<Option<_>>()?,
            details: report["pending_details"]
                .as_str()
                .unwrap_or_default()
                .into(),
        });
    }
    let reason = PendingReason::read(report)?;
    let waiting = report["pending_wait"].is_string();
    Some(DeletePhase::Pending {
        reason,
        show_folder: report["show_folder"] == true,
        // raw-text-allowed: copied only on explicit request.
        details: report["pending_details"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        started,
        waiting,
    })
}

/// Which request of the dialog failed: the dry run that opens it, or the
/// deletion the user confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteStep {
    /// `delete --dry-run`: it never deletes anything.
    Preview,
    /// `delete --yes`, after the user confirmed.
    Delete,
}

/// What a refused plan or deletion tells the user: by its code, else why in
/// words, never the code. "Nothing was deleted" is said only where the app
/// knows it: a refusal the CLI makes before it deletes anything, or a
/// failed dry run. A deletion that failed otherwise may have begun, so it
/// promises nothing.
#[cfg(test)]
pub fn delete_refusal(step: DeleteStep, error: &CliError) -> String {
    delete_refusal_in(step, error, Locale::EnUs)
}

fn delete_refusal_in(step: DeleteStep, error: &CliError, locale: Locale) -> String {
    let t = |key| i18n::t_in(locale, key);
    match error.code.as_str() {
        "library_busy" => t(Key::DeleteBusy).to_owned(),
        "not_found" => t(Key::MeetingFailureGone).to_owned(),
        _ => match step {
            DeleteStep::Preview => failure_text(
                t(Key::DeleteCheckFailed),
                &error.user_text_in(locale),
                t(Key::MeetingFailureNothingDeleted),
            ),
            DeleteStep::Delete => {
                failure_text(t(Key::DeleteFailed), &error.user_text_in(locale), "")
            }
        },
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DeleteFailure {
    Refused(DeleteStep, CliError),
    Interrupted(CliError),
    Dismiss(CliError),
    Unconfirmed,
    OtherLibrary,
}

impl DeleteFailure {
    fn words_in(&self, locale: Locale) -> String {
        match self {
            Self::Refused(step, error) => delete_refusal_in(*step, error, locale),
            Self::Interrupted(error) => error.user_text_in(locale),
            Self::Dismiss(error) => failure_text(
                i18n::t_in(locale, Key::DeleteDismissFailed),
                &error.user_text_in(locale),
                "",
            ),
            Self::Unconfirmed => i18n::t_in(locale, Key::DeleteDismissUnconfirmed).to_owned(),
            Self::OtherLibrary => i18n::t_in(locale, Key::FeedbackAgentOtherLibrary).to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DeleteEvent {
    /// The meeting is gone (`text` says whether cleanup is still pending).
    Deleted {
        meeting_id: MeetingId,
        text: DeletedText,
        details: Option<String>,
        folder: Option<std::path::PathBuf>,
    },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DeletePhase {
    Planning,
    Planned(DeletePlan),
    Deleting,
    Dismissing,
    Dismissed {
        details: String,
    },
    Failed(DeleteFailure),
    DismissForeign {
        legacy: bool,
        args: Vec<OsString>,
        details: String,
    },
    /// Its removal is (or would be) pending: what needs attention, in plain
    /// words with the one instruction, and the items for Copy details.
    Pending {
        reason: PendingReason,
        details: String,
        /// A previous commit may already have removed items.
        started: bool,
        waiting: bool,
        show_folder: bool,
    },
}

pub struct DeleteMeetingPrompt {
    state: gpui::Entity<AppState>,
    meeting_id: MeetingId,
    title: Option<String>,
    /// Verified canonical library directory this prompt is bound to (when
    /// opened from an agent-linked recording panel action). Every preview,
    /// recovery recheck, and confirmation revalidates against this directory
    /// and passes `--expect-library` to the CLI so symlink retargeting can
    /// never cross library boundaries.
    expected_library: Option<std::path::PathBuf>,
    phase: DeletePhase,
    /// Bumped by every request; only the current one's answer applies.
    generation: u64,
    can_recheck: bool,
    interrupted: bool,
    waiting_session: Option<String>,
    duplicate_folder: Option<std::path::PathBuf>,
    dialog: Option<(AnyWindowHandle, FocusHandle)>,
}

impl EventEmitter<DeleteEvent> for DeleteMeetingPrompt {}

impl DeleteMeetingPrompt {
    /// Opens the confirmation and starts the dry run.
    pub fn new(
        state: gpui::Entity<AppState>,
        meeting_id: MeetingId,
        title: String,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_title(state, meeting_id, Some(title), cx)
    }

    /// Without a supplied title, read the meeting record during the dry run.
    pub(super) fn with_title(
        state: gpui::Entity<AppState>,
        meeting_id: MeetingId,
        title: Option<String>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_title_for_library(state, meeting_id, title, None, cx)
    }

    /// Same as [`Self::with_title`], additionally binding every preview,
    /// recovery recheck, and confirmation to `expected_library` (canonical path).
    pub(super) fn with_title_for_library(
        state: gpui::Entity<AppState>,
        meeting_id: MeetingId,
        title: Option<String>,
        expected_library: Option<std::path::PathBuf>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            state,
            meeting_id,
            title,
            expected_library,
            phase: DeletePhase::Planning,
            generation: 0,
            can_recheck: false,
            interrupted: false,
            waiting_session: None,
            duplicate_folder: None,
            dialog: None,
        };
        this.run(false, cx);
        this
    }

    fn library_matches_expected(state: &AppState, expected: &std::path::Path) -> bool {
        state.library().root().canonicalize().ok().as_deref() == Some(expected)
    }

    fn fail_other_library(&mut self) {
        self.can_recheck = false;
        self.waiting_session = None;
        self.duplicate_folder = None;
        self.phase = DeletePhase::Failed(DeleteFailure::OtherLibrary);
    }

    pub fn meeting_id(&self) -> &MeetingId {
        &self.meeting_id
    }

    pub fn phase(&self) -> &DeletePhase {
        &self.phase
    }

    fn run(&mut self, confirmed: bool, cx: &mut Context<Self>) {
        if let Some(expected) = self.expected_library.as_ref()
            && !Self::library_matches_expected(self.state.read(cx), expected)
        {
            self.generation += 1;
            self.fail_other_library();
            cx.notify();
            return;
        }
        let dismissing = confirmed && matches!(self.phase, DeletePhase::DismissForeign { .. });
        let mut linked = None;
        let mut args = match &self.phase {
            DeletePhase::DismissForeign { args, .. } if confirmed => args.clone(),
            DeletePhase::Planned(plan) if confirmed => {
                let Some(token) = &plan.token else { return };
                let mut args = delete_args(&self.meeting_id, true);
                args.extend(["--expect-preview".into(), token.into()]);
                linked = plan.manual;
                if let Some(choice) = linked {
                    // Send the displayed choice even when it came from a saved default.
                    args.extend([
                        "--manual-actions".into(),
                        if choice.delete { "delete" } else { "keep" }.into(),
                    ]);
                }
                args
            }
            _ => delete_args(&self.meeting_id, confirmed),
        };
        if let Some(expected) = self.expected_library.as_ref() {
            let mut flag_args = super::settings::args(["--expect-library"]);
            if let Some(flag) = flag_args.pop()
                && !args.iter().any(|arg| arg == &flag)
            {
                args.push(flag);
                args.push(broscribe_platform::library_fingerprint(expected).into());
            }
        }
        self.can_recheck = false;
        self.waiting_session = None;
        self.duplicate_folder = None;
        self.generation += 1;
        let generation = self.generation;
        self.phase = if dismissing {
            DeletePhase::Dismissing
        } else if confirmed {
            DeletePhase::Deleting
        } else {
            DeletePhase::Planning
        };
        cx.notify();
        let app_state = self.state.clone();
        let state = self.state.read(cx);
        let cli = state.cli().clone();
        let title_source = self.title.is_none().then(|| {
            (
                state.library().clone(),
                self.meeting_id.clone(),
                self.expected_library.clone(),
            )
        });
        let task = cx.background_executor().spawn(async move {
            let title = title_source
                .and_then(|(library, id, expected)| {
                    if let Some(expected_root) = expected {
                        // Open the verified canonical directory directly instead of
                        // re-following a mutable symlink on the app's open handle.
                        broscribe_core::Library::open_existing(expected_root)
                            .ok()
                            .and_then(|bound| bound.load_meeting_without_words(&id).ok())
                    } else {
                        library.load_meeting_without_words(&id).ok()
                    }
                })
                .map(|meeting| meeting.title);
            (title, cli.run_blocking(&args, ChildKind::Command))
        });
        cx.spawn(async move |this, cx| {
            let (title, result) = task.await;
            let save_failed = if let (Ok(report), Some(choice)) = (&result, linked)
                && choice.should_save(report)
            {
                cx.update(|cx| {
                    super::settings::update_config(
                        &app_state,
                        move |config| config.actions.on_meeting_delete = choice.disposition(),
                        cx,
                    )
                })
                .await
                .is_err()
            } else {
                false
            };
            this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                if let Ok(report) = &result
                    && let Some(expected) = this.expected_library.as_ref()
                    && !Self::library_matches_expected(this.state.read(cx), expected)
                    && (!confirmed
                        || report["preview_changed"] == true
                        || (!dismissing && pending_phase(report).is_some()))
                {
                    this.fail_other_library();
                    cx.notify();
                    return;
                }
                if !confirmed && result.is_ok() {
                    this.state
                        .update(cx, |state, cx| state.refresh_activity(cx));
                }
                if result.is_ok()
                    && let Some(title) = title
                {
                    this.title = Some(title.unwrap_or_default());
                }
                this.interrupted |= result.as_ref().is_ok_and(deletion_started);
                match result {
                    Ok(report) if dismissing && report["state"] != "dismissed" => {
                        this.phase = DeletePhase::Failed(DeleteFailure::Unconfirmed);
                    }
                    Err(e) if dismissing => {
                        this.phase = DeletePhase::Failed(DeleteFailure::Dismiss(e));
                    }
                    Ok(report)
                        if dismissing
                            && let Some(details) = super::activity::dismissal_details(&report) =>
                    {
                        this.phase = DeletePhase::Dismissed { details };
                        this.state.update(cx, |state, cx| state.refresh_all(cx));
                    }
                    Ok(report) if let Some(mut phase) = pending_phase(&report) => {
                        if let DeletePhase::Pending { reason, .. } = &mut phase {
                            reason.save_failed = save_failed;
                        }
                        this.can_recheck = matches!(phase, DeletePhase::Pending { .. });
                        this.duplicate_folder = report["duplicate_folder"].as_str().map(Into::into);
                        this.waiting_session = report["pending_recording_session"]
                            .as_str()
                            .map(str::to_owned);
                        this.phase = phase;
                        if confirmed {
                            this.state.update(cx, |state, cx| state.refresh_all(cx));
                        }
                    }
                    Ok(report)
                        if confirmed
                            && (dismissing || report["state"] == "deleted")
                            && report["preview_changed"] != true =>
                    {
                        if let Some((window, opener)) = this.dialog.take() {
                            let _ = window.update(cx, |_, window, cx| {
                                window.close_dialog(cx);
                                opener.focus(window, cx);
                            });
                        }
                        if dismissing {
                            this.state.update(cx, |state, cx| state.refresh_all(cx));
                            cx.emit(DeleteEvent::Cancelled);
                            return;
                        }
                        let cleanup = listed(&report, "cleanup_failures") as u64;
                        let text = DeletedText::read(&report, save_failed);
                        let (details, folder) =
                            text.left.as_ref().map_or((None, None), |(items, legacy)| {
                                (
                                    Some(LeftInPlace::details(&report, items)),
                                    LeftInPlace::folder(&report, items, *legacy),
                                )
                            });
                        this.state.update(cx, |state, cx| {
                            state.meeting_deleted(
                                this.meeting_id.clone(),
                                this.title.as_deref(),
                                cleanup,
                                &report,
                                save_failed,
                                cx,
                            );
                            state.refresh_all(cx);
                        });
                        cx.emit(DeleteEvent::Deleted {
                            meeting_id: this.meeting_id.clone(),
                            text,
                            details,
                            folder,
                        });
                    }
                    Ok(report) => {
                        if let Some(expected) = this.expected_library.as_ref()
                            && !Self::library_matches_expected(this.state.read(cx), expected)
                        {
                            this.fail_other_library();
                        } else {
                            this.phase = DeletePhase::Planned(DeletePlan::read(&report));
                        }
                    }
                    Err(e) => {
                        let step = if confirmed {
                            DeleteStep::Delete
                        } else {
                            DeleteStep::Preview
                        };
                        this.can_recheck = e.code == "library_busy";
                        this.phase = DeletePhase::Failed(if this.interrupted {
                            DeleteFailure::Interrupted(e)
                        } else {
                            DeleteFailure::Refused(step, e)
                        });
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Deletion and dismissal require confirmation.
    pub fn confirm(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.phase,
            DeletePhase::Planned(_) | DeletePhase::DismissForeign { .. }
        ) {
            self.run(true, cx);
        }
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.phase, DeletePhase::Deleting | DeletePhase::Dismissing) {
            self.generation += 1;
            cx.emit(DeleteEvent::Cancelled);
        }
    }

    /// Displays the prompt in its owner's window, without coupling the dry
    /// run or deletion to any particular view.
    pub fn present(prompt: &Entity<Self>, opener: FocusHandle, window: &mut Window, cx: &mut App) {
        prompt.update(cx, |prompt, _| {
            prompt.dialog = Some((window.window_handle(), opener.clone()))
        });
        let prompt = prompt.downgrade();
        let model = prompt.clone();
        let action = prompt.clone();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                model.upgrade().map(|prompt| {
                    let value = prompt.read(cx);
                    let mut spec = value.spec(cx);
                    if let DeletePhase::Planned(plan) = &value.phase
                        && plan.manual.is_some_and(|manual| manual.ask)
                    {
                        spec.footer_controls = Some(prompt.clone().into());
                    }
                    if value.can_recheck {
                        let prompt = model.clone();
                        spec.recovery.push((
                            kit::confirm_line("delete-recovery", i18n::t(Key::CommonTryAgain, cx)),
                            std::rc::Rc::new(move |_, cx| {
                                let _ = prompt.update(cx, |prompt, cx| prompt.run(false, cx));
                            }),
                        ));
                    }
                    if matches!(
                        value.phase,
                        DeletePhase::Pending {
                            show_folder: true,
                            ..
                        }
                    ) {
                        let state = value.state.clone();
                        let id = value.meeting_id.clone();
                        let duplicate = value.duplicate_folder.clone();
                        spec.recovery.push((
                            kit::confirm_line(
                                "delete-show-folder",
                                i18n::t(Key::ActivityActionShowFolder, cx),
                            ),
                            std::rc::Rc::new(move |_, cx| {
                                if let Some(folder) = &duplicate {
                                    super::export::reveal_file(folder, cx);
                                } else {
                                    show_meeting_folder(&state, &id, cx);
                                }
                            }),
                        ));
                    }
                    if let Some(session) = value.waiting_session.as_deref()
                        && value.can_open_session(session, cx)
                    {
                        let prompt = model.clone();
                        let session = session.to_owned();
                        spec.recovery.push((
                            kit::confirm_line(
                                "delete-session-controls",
                                i18n::t(Key::DeleteOpenControls, cx),
                            ),
                            std::rc::Rc::new(move |window, cx| {
                                let _ = prompt.update(cx, |prompt, cx| {
                                    if prompt.waiting_session.as_deref() != Some(&session) {
                                        return;
                                    }
                                    if !prompt.can_open_session(&session, cx) {
                                        prompt.run(false, cx);
                                        return;
                                    }
                                    window.close_dialog(cx);
                                    if let Some((_, opener)) = prompt.dialog.take() {
                                        opener.focus(window, cx);
                                    }
                                    prompt.cancel(cx);
                                    prompt.state.update(cx, |_, cx| {
                                        cx.emit(AppEvent::OpenRecordingSession(session.clone()));
                                    });
                                });
                            }),
                        ));
                    }
                    spec
                })
            },
            move |_, cx| Self::try_cancel(&prompt, cx),
            move |_, cx| {
                let _ = action.update(cx, |this, cx| this.confirm(cx));
                false
            },
        );
    }

    fn can_open_session(&self, session: &str, cx: &App) -> bool {
        self.state
            .read(cx)
            .daemon()
            .is_some_and(|daemon| daemon.read(cx).can_show_recording_session(session))
    }

    fn try_cancel(prompt: &gpui::WeakEntity<Self>, cx: &mut App) -> bool {
        prompt
            .update(cx, |this, cx| {
                if matches!(this.phase, DeletePhase::Deleting | DeletePhase::Dismissing) {
                    return false;
                }
                this.cancel(cx);
                true
            })
            .unwrap_or(true)
    }

    fn spec(&self, cx: &App) -> kit::ConfirmSpec {
        use kit::confirm_line;

        let locale = i18n::locale(cx);
        let t = |key| i18n::t_in(locale, key);
        let title = self.title.as_deref().map(|title| {
            if title.trim().is_empty() {
                t(Key::CommonUntitledMeeting)
            } else {
                title
            }
        });
        let heading = title.map_or_else(
            || i18n::t(Key::DeleteMeetingTitle, cx).to_owned(),
            |title| i18n::fmt(Key::DeleteMeetingNamed, &[("title", title)], cx),
        );
        let mut spec = kit::ConfirmSpec::new(
            confirm_line("delete-meeting-title", heading),
            "delete-meeting",
            "delete-meeting-footer",
            "delete-meeting-cancel",
            confirm_line(
                "delete-meeting-confirm",
                i18n::t(Key::ShortcutsLabelDeleteMeeting, cx),
            ),
        );
        // The full meeting title identifies what will be deleted, even at Largest.
        spec.scroll_title = true;
        if self.interrupted {
            spec.title.1 = t(Key::DeleteInterruptedTitle).into();
        }
        spec.action_enabled = false;
        spec.irreversible = matches!(&self.phase, DeletePhase::Planned(_) | DeletePhase::Deleting);
        match &self.phase {
            DeletePhase::Planning => {
                spec.status = Some((
                    confirm_line("delete-status", i18n::t(Key::DeleteMeetingChecking, cx)),
                    StatusKind::Pending,
                ));
            }
            DeletePhase::Deleting => {
                spec.cancel_enabled = false;
                spec.status = Some((
                    confirm_line("delete-status", i18n::t(Key::DeleteMeetingDeleting, cx)),
                    StatusKind::Pending,
                ));
            }
            DeletePhase::Planned(plan) => {
                spec.action_enabled = plan.token.is_some();
                if plan.changed {
                    spec.status = Some((
                        confirm_line("delete-status", i18n::t(Key::DeleteMeetingChanged, cx)),
                        StatusKind::Pending,
                    ));
                }
                let words = plan.words_in(locale);
                spec.warning = words
                    .warning
                    .map(|words| confirm_line("delete-moved-warning", words));
                let mut index = 0usize;
                let mut lines = |words: Vec<String>| {
                    words
                        .into_iter()
                        .map(|text| {
                            let entry = confirm_line(("delete-plan-line", index), text);
                            index += 1;
                            entry
                        })
                        .collect()
                };
                spec.goes = lines(words.goes);
                spec.changes = lines(words.changes);
                spec.stays = lines(words.stays);
                if let Some(manual) = plan.manual.filter(|choice| choice.ask) {
                    let (section, key) = if manual.delete {
                        (&mut spec.goes, PluralKey::DeleteManualRemove)
                    } else {
                        (&mut spec.stays, PluralKey::DeleteManualRetain)
                    };
                    section.insert(
                        0,
                        confirm_line("delete-manual-result", i18n::plural(key, manual.count, cx)),
                    );
                }
                spec.copy_details = plan.details.clone().map(Into::into);
            }
            DeletePhase::DismissForeign {
                details, legacy, ..
            } => {
                spec.title.1 = title
                    .map_or_else(
                        || t(Key::DeleteDismissTitle).to_owned(),
                        |title| i18n::fmt_in(locale, Key::DeleteDismissNamed, &[("title", title)]),
                    )
                    .into();
                let (action, explanation) = if *legacy {
                    (Key::ActivityActionDismissLegacy, Key::DeleteDismissLegacy)
                } else {
                    (Key::ActivityActionDismissForeign, Key::DeleteDismissForeign)
                };
                spec.action = confirm_line("delete-meeting-confirm", t(action));
                spec.action_enabled = true;
                spec.primary_action = true;
                if self.interrupted {
                    spec.warning = Some(confirm_line(
                        "delete-dismiss-interrupted",
                        t(Key::DeleteInterrupted),
                    ));
                    spec.changes.push(confirm_line(
                        "delete-dismiss-leftovers",
                        t(Key::DeleteDismissLeftovers),
                    ));
                }
                spec.caveat = Some(confirm_line("delete-dismiss-explanation", t(explanation)));
                spec.copy_details = Some(details.clone().into());
            }
            DeletePhase::Dismissing => {
                spec.title.1 = t(Key::DeleteDismissing).into();
                spec.action_visible = false;
                spec.cancel_enabled = false;
            }
            DeletePhase::Dismissed { details } => {
                spec.title.1 = t(Key::DeleteDismissed).into();
                let words = i18n::fmt_in(
                    locale,
                    Key::ActivityCleanupDismissedPlain,
                    &[("consequence", t(Key::DeleteDismissLeftovers))],
                );
                spec.status = Some((confirm_line("delete-dismissed", words), StatusKind::Done));
                spec.copy_details = Some(details.clone().into());
                spec.action_visible = false;
            }
            DeletePhase::Failed(error) => {
                spec.status = Some((
                    confirm_line("delete-error", error.words_in(locale)),
                    StatusKind::Failed,
                ));
            }
            DeletePhase::Pending {
                reason,
                details,
                started,
                waiting,
                ..
            } => {
                spec.status_wait_clock = false;
                let interrupted = *started || self.interrupted;
                spec.title.1 = t(if interrupted {
                    Key::DeleteInterruptedTitle
                } else {
                    Key::DeleteNothingTitle
                })
                .into();
                let lead = match (interrupted, title) {
                    (true, Some(title)) => {
                        i18n::fmt_in(locale, Key::DeleteUnfinishedNamed, &[("title", title)])
                    }
                    (false, Some(title)) => {
                        i18n::fmt_in(locale, Key::DeleteBlockedNamed, &[("title", title)])
                    }
                    (true, None) => t(Key::DeleteUnfinished).to_owned(),
                    (false, None) => t(Key::DeleteBlocked).to_owned(),
                };
                spec.status = Some((
                    confirm_line(
                        "delete-error",
                        format!("{lead} {}", reason.words_in(locale)),
                    ),
                    if *waiting {
                        StatusKind::Pending
                    } else {
                        StatusKind::Failed
                    },
                ));
                spec.copy_details = Some(details.clone().into());
            }
        }
        spec
    }
}

impl Render for DeleteMeetingPrompt {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body = kit::stack().gap(kit::SPACE_2);
        let DeletePhase::Planned(plan) = &self.phase else {
            return body;
        };
        let Some(manual) = plan.manual.filter(|choice| choice.ask) else {
            return body;
        };
        let title = i18n::plural(PluralKey::DeleteManualLinked, manual.count, cx);
        let mut choices = kit::ChoiceGroup::new(kit::choice_row(), "delete-manual", title.clone());
        for (delete, key) in [
            (false, Key::DeleteManualKeep),
            (true, Key::DeleteManualDelete),
        ] {
            choices = choices.option(kit::radio_option(
                if delete {
                    "delete-manual-delete"
                } else {
                    "delete-manual-keep"
                },
                i18n::t(key, cx),
                manual.delete == delete,
                true,
                cx,
                move |this, _, cx| {
                    if let DeletePhase::Planned(plan) = &mut this.phase
                        && let Some(manual) = &mut plan.manual
                    {
                        manual.delete = delete;
                        cx.notify();
                    }
                },
            ));
        }
        body.child(crate::ui::subheading("delete-manual-heading", title))
            .child(choices)
            .child(
                kit::Checkbox::new("delete-manual-remember")
                    .label(i18n::t(Key::DeleteManualRemember, cx))
                    .checked(manual.remember)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        if let DeletePhase::Planned(plan) = &mut this.phase
                            && let Some(manual) = &mut plan.manual
                        {
                            manual.remember = *checked;
                            cx.notify();
                        }
                    })),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOTHING_DELETED: &str = "Nothing was deleted";

    fn delete_plan(report: &Value) -> DeletePlanWords {
        DeletePlan::read(report).words_in(Locale::EnUs)
    }

    #[test]
    fn delete_retry_discloses_retained_actions_without_changing_the_admitted_choice() {
        for remove in [1, 0] {
            let plan = DeletePlan::read(&json!({
                "manual_actions": 3,
                "manual_actions_disposition": "delete",
                "manual_actions_admitted": true,
                "manual_actions_to_delete": remove,
                "manual_actions_to_keep": 3 - remove
            }));
            let choice = plan.manual.unwrap();
            let plan = plan.words_in(Locale::EnUs);
            assert!(!choice.ask);
            assert_eq!(choice.disposition(), MeetingDeleteActions::Delete);
            assert_eq!(
                plan.stays[0],
                format!(
                    "Keeps {} manual actions without the meeting link.",
                    3 - remove
                )
            );
            if remove == 0 {
                assert!(plan.goes.iter().all(|line| !line.contains("manual action")));
            } else {
                assert_eq!(
                    plan.goes[0],
                    "Deletes 1 manual action linked to this meeting."
                );
            }
        }
    }

    #[test]
    fn linked_actions_disclose_saved_choices_and_wait_for_admission() {
        assert!(DeletePlan::read(&json!({})).manual.is_none());
        for (disposition, delete, admitted) in [("keep", false, false), ("delete", true, true)] {
            let choice = DeletePlan::read(&json!({
                "manual_actions": 1, "manual_actions_disposition": disposition,
                "manual_actions_admitted": admitted
            }))
            .manual
            .unwrap();
            assert!(!choice.ask && !choice.remember);
            assert_eq!(choice.delete, delete);
        }
        let mut choice = DeletePlan::read(&json!({"manual_actions": 1}))
            .manual
            .unwrap();
        let deleted = json!({"state": "deleted"});
        assert!(!choice.should_save(&deleted));
        choice.remember = true;
        assert!(
            !choice.should_save(
                &json!({"state": "cleanup_pending", "manual_actions_admitted": false})
            )
        );
        assert!(choice.should_save(&deleted));
    }

    #[gpui::test]
    fn linked_actions_remember_only_the_confirmed_choice(cx: &mut gpui::TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        use broscribe_core::config::Config;
        use gpui::{AppContext as _, Role};
        use std::sync::{Arc, Mutex};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let runs = commands.clone();
        let (state, _, seed) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            move |req, _| {
                let mut preview = json!({
                    "manual_actions": 2, "manual_actions_disposition": "ask",
                    "preview_confirmation": "initial"
                });
                if req.args.iter().any(|arg| arg == "--yes") {
                    let mut runs = runs.lock().unwrap();
                    runs.push(req.joined());
                    if runs.len() == 1 {
                        preview["preview_changed"] = json!(true);
                        preview["preview_confirmation"] = json!("changed");
                    } else {
                        return Ok(json!({
                            "state": "cleanup_pending", "manual_actions_admitted": true,
                            "pending_summary": "Cleanup pending.", "pending": {"untouched": false}
                        }));
                    }
                }
                Ok(preview)
            },
        );
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let saved = || Config::load(&data_dir).unwrap().actions.on_meeting_delete;
        let (_, visual) = kit::root_window(cx, 880., 760., |_, cx| cx.new(|_| gpui::Empty));
        let open = |visual: &mut gpui::VisualTestContext| {
            let prompt = visual.update(|window, cx| {
                let prompt = cx.new(|cx| {
                    DeleteMeetingPrompt::new(
                        state.clone(),
                        seed.meeting.clone(),
                        "Project Aurora — prototype review and field trials for the upcoming expedition".into(),
                        cx,
                    )
                });
                DeleteMeetingPrompt::present(&prompt, cx.focus_handle(), window, cx);
                prompt
            });
            visual.run_until_parked();
            draw(visual);
            prompt
        };
        crate::ui::kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        let prompt = open(visual);
        let title = visual
            .debug_bounds("delete-meeting-title")
            .expect("full title in the scrolling body");
        assert!(
            title.size.height > visual.update(|window, _| window.rem_size() * 3.),
            "meeting title limited to two lines"
        );
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("delete-manual-result")).1,
                "Keeps 2 manual actions without the meeting link."
            );
            assert!(
                gpui::base::test_support::snapshots(window)
                    .iter()
                    .any(|n| n.label() == Some("Cancel") && n.focused() == Some(true))
            );
        });
        click(visual, "delete-manual-remember", Role::CheckBox);
        click(visual, "delete-meeting-cancel", Role::Button);
        assert!(commands.lock().unwrap().is_empty());
        assert_eq!(saved(), MeetingDeleteActions::Ask);
        drop(prompt);

        let _prompt = open(visual);
        click(visual, "delete-manual-remember", Role::CheckBox);
        click(visual, "delete-meeting-confirm", Role::Button);
        assert_eq!(saved(), MeetingDeleteActions::Ask);
        click(visual, "delete-manual-delete", Role::RadioButton);
        visual.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("delete-manual-result")).1,
                "Deletes 2 manual actions linked to this meeting."
            );
        });
        click(visual, "delete-manual-remember", Role::CheckBox);
        for locale in [Locale::PtBr, Locale::FrFr, Locale::EnUs] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("delete-manual-result")).1,
                    i18n::plural_in(locale, PluralKey::DeleteManualRemove, 2)
                );
                assert_eq!(
                    tree.read(tree.find("delete-plan-line-0")).1,
                    i18n::t_in(locale, Key::DeleteMeetingContent)
                );
                assert_eq!(
                    tree.read(tree.find("delete-manual-remember")).1,
                    i18n::t_in(locale, Key::DeleteManualRemember)
                );
            });
        }
        click(visual, "delete-meeting-confirm", Role::Button);
        assert_eq!(saved(), MeetingDeleteActions::Delete);
        let runs = commands.lock().unwrap();
        assert_eq!(runs.len(), 2);
        assert!(runs[0].ends_with("--expect-preview initial --manual-actions keep"));
        assert!(runs[1].ends_with("--expect-preview changed --manual-actions delete"));
    }

    #[test]
    fn r58_delete_words_match_primary_and_staged_audio_dispositions() {
        let mut report = json!({
            "owned_audio": ["synthetic/audio.m4a"],
            "legacy_recording_kept": null,
            "left_in_place": [
                {"path": "/synthetic/job", "reason": "legacy_job"},
                {"path": "/synthetic/job/audio.wav", "reason": "legacy_staged_audio"}
            ],
        });
        let preview = delete_plan(&report);
        assert!(
            preview
                .goes
                .join(" ")
                .contains("Removes 1 stored recording file.")
        );
        assert!(
            preview
                .stays
                .join(" ")
                .contains("Staged audio file “audio.wav”")
        );
        let result = super::super::removal_result::LeftInPlace::read(&report).unwrap();
        assert!(
            result.words.contains("were left in place") && result.words.contains("Staged audio")
        );
        assert_eq!(result.folder, Some("/synthetic/job".into()));

        report["owned_audio"] = json!([]);
        report["left_in_place"].as_array_mut().unwrap().pop();
        let preview = delete_plan(&report);
        assert_eq!(preview.stays.len(), 2);
        assert!(
            DeletePlan::read(&report)
                .details
                .unwrap()
                .contains("/synthetic/job")
        );
        assert_eq!(deleted_text(&report), "Meeting deleted.");
        assert!(
            super::super::removal_result::LeftInPlace::read(&report)
                .unwrap()
                .folder
                .is_none()
        );
    }

    #[test]
    fn r43_meeting_preview_and_result_name_retained_items_in_the_correct_tense() {
        let report = json!({
            "left_in_place": [
                {"path": "/private/meeting/notes.txt", "reason": "unlisted"},
                {"path": "/private/meeting", "reason": "not_empty"}
            ],
            "left_in_place_details": "/private/meeting/notes.txt — BroScribe has no record of creating it here\n/private/meeting — the folder isn’t empty"
        });
        let words = deleted_text(&report);
        assert!(
            words.contains("notes.txt") && words.contains("left in place"),
            "{words}"
        );
        assert!(
            words.contains("meeting folder") && words.contains("isn’t empty"),
            "{words}"
        );
        assert!(!words.contains("/private"), "{words}");
        let preview = delete_plan(&report).stays.join(" ");
        assert!(preview.contains("will be left in place"), "{preview}");
        assert!(!preview.contains("were left in place"), "{preview}");
        let details = crate::views::removal_result::LeftInPlace::read(&report)
            .unwrap()
            .details;
        assert_eq!(details, report["left_in_place_details"]);
    }

    #[test]
    fn r49_playback_copy_starts_its_sentence_in_uppercase() {
        let report = json!({
            "left_in_place": [
                {"path": "/private/cache/playback/2026-12-05-1255-abcdef01.wav", "reason": "changed"}
            ]
        });
        let words = super::super::removal_result::LeftInPlace::read(&report)
            .unwrap()
            .words;
        assert_eq!(
            words,
            "These items were left in place. The playback copy (changed since BroScribe created it)."
        );
    }

    #[test]
    fn r47_readable_playback_receipts_keep_filenames_in_copy_details() {
        let hash = "ab".repeat(32);
        let old = format!("/private/cache/playback/{hash}.wav");
        let alternate = format!("/private/cache/playback/{hash}.{}.wav", "cd".repeat(16));
        let new = "/private/cache/playback/2026-12-05-1255-abcdef01-2.wav";
        let report = json!({
            "left_in_place": [
                {"path": old, "reason": "unlisted"},
                {"path": alternate, "reason": "changed"},
                {"path": new, "reason": "shared"}
            ]
        });
        let result = super::super::removal_result::LeftInPlace::read(&report).unwrap();
        for words in [deleted_text(&report), delete_plan(&report).stays.join(" ")] {
            assert!(
                words.contains("An older playback copy of this meeting"),
                "{words}"
            );
            assert!(words.contains("the playback copy"), "{words}");
            assert!(
                !words.contains(&hash) && !words.contains("abcdef01"),
                "{words}"
            );
        }
        for path in [old.as_str(), alternate.as_str(), new] {
            assert!(result.details.contains(path));
        }
    }

    #[test]
    fn r27_order_legacy_preview_reports_interrupted_deletion() {
        let report = json!({
            "dry_run": true, "files_removed": 0, "pending_summary": "1 item was listed by an earlier removal.",
            "pending": {"untouched": false}
        });
        assert!(matches!(
            pending_phase(&report),
            Some(DeletePhase::Pending {
                started: true,
                waiting: false,
                show_folder: false,
                ..
            })
        ));
    }

    #[test]
    fn r27_order_wait_does_not_hide_interrupted_deletion() {
        let report = json!({
            "files_removed": 0, "pending_wait": "Waiting for the job to finish.",
            "pending": {"untouched": false}
        });
        assert!(matches!(
            pending_phase(&report),
            Some(DeletePhase::Pending {
                started: true,
                waiting: true,
                show_folder: false,
                ..
            })
        ));
    }

    #[test]
    fn r31_plan_lists_scope_and_warns_about_a_moved_only_copy() {
        let report = json!({
            "meeting_id": "m-synthetic", "dry_run": true,
            "owned_audio": ["m-synthetic/audio.m4a"],
            "referenced_originals_kept": ["/synthetic/original.wav", "/synthetic/second.wav"],
            "moved_original": true, "voice_samples": 3, "people_affected": 2,
            "playback_caches": 1, "jobs_cancelled": 2, "state": "planned",
            "cleanup_failures": []
        });
        let plan = delete_plan(&report);
        let goes = plan.goes.join("\n");
        assert!(goes.contains("bookmarks, notes"), "{goes}");
        assert!(goes.contains("Removes 1 stored recording file."));
        assert!(goes.contains("Removes 3 voice samples learned from this meeting."));
        assert!(goes.contains("Removes 1 playback cache file."));
        // The dry-run count includes both the queued and failed job folders.
        assert!(goes.contains("Removes 2 background job records and their files."));
        assert_eq!(plan.changes, ["Rechecks the voices of 2 people."]);
        let stays = plan.stays.join("\n");
        assert!(stays.contains("Keeps 2 original files that BroScribe only referenced"));
        assert!(stays.contains("Files you exported stay"));
        assert!(plan.warning.unwrap().contains("your only copy"));

        let no_audio = delete_plan(&json!({ "moved_original": false }));
        assert!(no_audio.warning.is_none());
        assert_eq!(no_audio.goes.len(), 1);
        assert!(no_audio.changes.is_empty());
    }

    #[gpui::test]
    fn r26_delete_meeting_warns_only_when_ready_or_deleting(cx: &mut gpui::TestAppContext) {
        use crate::ui::kit::dialog_gate::{Expected, cancel_both_ways, click};
        use gpui::component::{
            Root,
            button::{Button, ButtonVariants as _},
        };
        use gpui::{AppContext as _, IntoElement, ParentElement as _, Render, Role, div};

        struct Probe {
            prompt: Entity<DeleteMeetingPrompt>,
            opener: FocusHandle,
        }
        impl Render for Probe {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                let prompt = self.prompt.clone();
                let opener = self.opener.clone();
                div().child(
                    Button::new("delete-open")
                        .label("Delete meeting")
                        .danger()
                        .outline()
                        .track_focus(&self.opener)
                        .on_click(move |_, window, cx| {
                            DeleteMeetingPrompt::present(&prompt, opener.clone(), window, cx)
                        }),
                )
            }
        }
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let report = json!({
            "state": "cleanup_pending",
            "pending": {"untouched": true},
            "pending_wait": "Waiting for the recording to finish.",
            "pending_recording": true,
            "pending_recording_session": "synthetic-stopped",
            "pending_details": "Synthetic journal",
        });
        let (state, _, _) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            move |_, _| Ok(report.clone()),
        );
        let prompt = cx.new(|_| DeleteMeetingPrompt {
            state,
            meeting_id: MeetingId::random(),
            title: Some("Synthetic sync".into()),
            expected_library: None,
            phase: DeletePhase::Planned(DeletePlan::read(&json!({
                "owned_audio": ["synthetic.wav"], "jobs_cancelled": 2, "people_affected": 1,
                "moved_original": true, "preview_confirmation": "synthetic"
            }))),
            generation: 0,
            can_recheck: false,
            interrupted: false,
            waiting_session: None,
            duplicate_folder: None,
            dialog: None,
        });
        let clock = cx.executor().clone();
        let opener = cx.update(|cx| cx.focus_handle());
        let window = cx.add_window(|window, cx| {
            let view = cx.new(|_| Probe {
                prompt: prompt.clone(),
                opener: opener.clone(),
            });
            Root::new(view, window, cx)
        });
        let vcx = &mut gpui::VisualTestContext::from_window(window.into(), cx);
        vcx.update(|window, _| window.activate_window());
        cancel_both_ways(
            vcx,
            "delete-open",
            Expected {
                title: "Delete “Synthetic sync” permanently?",
                cancel_id: "delete-meeting-cancel",
                action_id: "delete-meeting-confirm",
                action: "Delete meeting",
                lines: &[
                    ("delete-plan-line-1", "Removes 1 stored recording file."),
                    (
                        "delete-plan-line-2",
                        "Removes 2 background job records and their files.",
                    ),
                    ("delete-plan-line-3", "Rechecks the voices of 1 person."),
                    (
                        "delete-plan-line-4",
                        "The people and their other voice samples stay.",
                    ),
                    ("confirmation-irreversible", "This can't be undone."),
                ],
                headings: &["What goes", "What changes", "What stays"],
            },
            |vcx| click(vcx, "delete-open", Role::Button),
        );
        click(vcx, "delete-open", Role::Button);
        kit::resize(vcx, 1440., 900.);
        kit::use_text_size(vcx, broscribe_core::config::ReadingSize::Largest);
        let ledger_advice = broscribe_core::cleanup::MEETING_LEDGER_ADVICE;
        vcx.update(|_, cx| {
            prompt.update(cx, |this, cx| {
                this.phase = pending_phase(&json!({
                    "pending_summary": "1 item needs readable records of the files BroScribe created.",
                    "pending": {"advice": ledger_advice, "untouched": true,
                                "items": [{"reason":"restore_ledger"}]},
                    "show_folder": true,
                }))
                .unwrap();
                cx.notify();
            });
        });
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("delete-show-folder")),
                ("Button", "Show folder")
            );
            assert!(
                tree.read(tree.find("delete-error"))
                    .1
                    .ends_with(ledger_advice)
            );
        });
        let waiting = |recording| {
            pending_phase(&json!({
                "pending_wait": "Synthetic wait", "pending_recording": recording,
                "pending": {"untouched": true}
            }))
            .unwrap()
        };
        for phase in [
            DeletePhase::DismissForeign {
                args: Vec::new(),
                details: "Synthetic journal".into(),
                legacy: false,
            },
            waiting(false),
            waiting(true),
            DeletePhase::Planning,
            DeletePhase::Deleting,
            DeletePhase::Failed(DeleteFailure::Refused(
                DeleteStep::Preview,
                CliError::new("internal", ""),
            )),
        ] {
            vcx.update(|window, cx| {
                prompt.update(cx, |this, cx| {
                    this.phase = phase.clone();
                    this.can_recheck = matches!(phase, DeletePhase::Pending { .. });
                    cx.notify();
                });
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                let alert = tree
                    .nodes
                    .iter()
                    .find(|node| node.role == "AlertDialog")
                    .unwrap();
                if matches!(phase, DeletePhase::DismissForeign { .. }) {
                    assert_eq!(
                        alert.name,
                        "Dismiss the meeting deletion request for “Synthetic sync”?"
                    );
                }
                if let DeletePhase::Pending { reason, .. } = &phase {
                    let words = reason.words_in(Locale::EnUs);
                    assert_eq!(alert.name, NOTHING_DELETED);
                    let (_, status) = tree.read(tree.find("delete-error"));
                    assert_eq!(status.matches(&words).count(), 1, "{status}");
                }
                let deleting = phase == DeletePhase::Deleting;
                assert_eq!(
                    !tree.all("confirmation-irreversible").is_empty(),
                    deleting,
                    "{phase:?}"
                );
                assert_eq!(
                    alert.description.contains("This can't be undone."),
                    deleting,
                    "{phase:?}"
                );
            });
            if matches!(&phase, DeletePhase::Pending { waiting: true, .. }) {
                clock.advance_clock(std::time::Duration::from_secs(3));
                vcx.update(|window, cx| {
                    let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                    assert_eq!(
                        (
                            tree.read(tree.find("delete-recovery")).1,
                            tree.all("pending-elapsed").len()
                        ),
                        ("Try again", 0)
                    );
                });
            }
        }
        prompt.update(vcx, |this, cx| this.run(false, cx));
        vcx.run_until_parked();
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let (_, words) = tree.read(tree.find("delete-error"));
            assert!(
                words.ends_with("Waiting for the recording to finish. Try again when it finishes."),
                "{words}"
            );
            assert_eq!(
                tree.read(tree.find("delete-recovery")),
                ("Button", "Try again")
            );
            assert!(tree.all("delete-session-controls").is_empty());
        });
        vcx.simulate_keystrokes("escape");
        let summary = "1 item may be the only copy of an original file.";
        let words = format!("{summary} {}", broscribe_core::cleanup::ADVICE);
        let details = format!(
            "/synthetic/library/.queue/j-synthetic/move.json — may be the only copy of an \
             original file\n{}",
            broscribe_core::cleanup::ADVICE
        );
        let message = format!("BroScribe can’t delete “Synthetic sync” yet. {words}");
        vcx.update(|_, cx| {
            prompt.update(cx, |this, cx| {
                this.phase = pending_phase(&json!({
                    "pending": {"untouched": true, "items": [{"reason": "only_copy"}], "advice": cleanup::ADVICE},
                    "pending_summary": summary,
                    "pending_details": details,
                })).unwrap();
                this.can_recheck = true;
                cx.notify();
            });
        });
        click(vcx, "delete-open", Role::Button);
        kit::resize(vcx, 520., 420.);
        kit::use_text_size(vcx, broscribe_core::config::ReadingSize::Largest);
        vcx.update(|window, cx| {
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            let alert = tree
                .nodes
                .iter()
                .find(|node| node.role == "AlertDialog")
                .unwrap();
            assert_eq!(alert.name, NOTHING_DELETED);
            assert!(alert.description.contains(&message));
            assert!(
                !alert.description.contains("j-synthetic"),
                "no paths in words"
            );
            let button = &tree.nodes[tree.find("delete-meeting-confirm")];
            assert_eq!(button.description, message);
            assert_eq!(
                tree.read(tree.find("delete-recovery")),
                ("Button", "Try again")
            );
            assert_eq!(
                tree.read(tree.find("confirm-copy-details")),
                ("Button", "Copy details")
            );
            let outcome = gpui::base::test_support::texts(window)
                .into_iter()
                .find(|text| text.text() == NOTHING_DELETED)
                .expect("the outcome is drawn");
            let viewport = gpui::Bounds::new(gpui::Point::default(), window.viewport_size());
            assert!(
                outcome.visible() && viewport.intersect(&outcome.bounds()) == outcome.bounds(),
                "{outcome:?} in {viewport:?}"
            );
        });
        kit::assert_tab_stops(
            vcx,
            "Deletion refused in a short window",
            &["Try again", "Copy details", "Cancel"],
        );
        click(vcx, "confirm-copy-details", Role::Button);
        assert_eq!(
            vcx.read_from_clipboard().and_then(|item| item.text()),
            Some(details)
        );
    }

    /// Opening the dialog runs the dry run: its failure says the check
    /// failed and that nothing was deleted, never that the deletion failed.
    #[gpui::test]
    fn a_failed_preview_says_nothing_was_deleted(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;
        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
        let paths = broscribe_platform::resolve_paths(&broscribe_platform::fakes::FakePaths::new(
            dir.path(),
        ))
        .unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    paths,
                    Default::default(),
                    lib,
                    dir.path().join("missing-cli"),
                ),
                cx,
            )
        });
        let prompt = cx
            .new(|cx| DeleteMeetingPrompt::new(state, MeetingId::random(), "Synthetic".into(), cx));
        cx.run_until_parked();
        prompt.read_with(cx, |prompt, _| {
            let DeletePhase::Failed(error) = prompt.phase() else {
                panic!("expected a failed preview");
            };
            assert_eq!(
                error.words_in(Locale::EnUs),
                "Couldn't check what would be deleted. BroScribe's command-line tool \
                     couldn't start. Nothing was deleted."
            );
            for locale in [Locale::PtBr, Locale::FrFr] {
                let message = error.words_in(locale);
                assert!(message.starts_with(i18n::t_in(locale, Key::DeleteCheckFailed)));
                assert!(message.ends_with(i18n::t_in(locale, Key::MeetingFailureNothingDeleted)));
                assert!(!message.contains("missing-cli"));
            }
        });
    }

    /// A plan or deletion that is pending says why in plain words with the
    /// one instruction; the items (paths) are only behind Copy details.
    #[test]
    fn r23_a_pending_plan_or_deletion_says_why_in_plain_words() {
        let report = json!({
            "state": "cleanup_pending",
            "files_removed": 0,
            "pending_summary": "1 item may still be in use.",
            "pending_details": "/x/.queue/j-1 — may still be in use\nMove…",
            "pending": { "advice": broscribe_core::cleanup::ADVICE, "untouched": true,
                         "items":[{"reason":"in_use"},{"reason":"not_removed"}] },
        });
        let text = deleted_text(&report);
        assert!(text.starts_with("Nothing was deleted."), "{text}");
        assert!(text.contains("may still be in use"), "{text}");
        assert!(text.contains(broscribe_core::cleanup::ADVICE), "{text}");
        assert!(!text.contains(".queue"), "{text}");

        // A profile mismatch can suppress pending_wait even when every item
        // is held. Moving these files is unsafe until the work has stopped.
        let mut held = report;
        for (reason, remedy) in [
            ("in_use", Key::DeleteWaitingJob),
            ("legacy_job_in_use", Key::DeleteWaitingJob),
            ("recording_in_use", Key::DeleteWaitingRecording),
            ("legacy_recording_in_use", Key::DeleteWaitingRecording),
        ] {
            held["pending"]["items"] = json!([{"reason": reason}]);
            let pending = PendingReason::read(&held).unwrap();
            assert_eq!(pending.remedy, remedy);
            assert_eq!(pending.wait, None);
        }
        held["pending"]["items"] = json!([{"reason": "in_use"}, {"reason": "restore_ledger"}]);
        held["pending"]["advice"] = json!(cleanup::LEGACY_MEETING_LEDGER_ADVICE);
        let pending = PendingReason::read(&held).unwrap();
        assert_eq!(pending.remedy, Key::DeleteAdviceLegacy);
        assert_eq!(pending.wait, None);
    }

    #[test]
    fn pending_recovery_relabels_counts_without_revealing_diagnostics() {
        let report = json!({
            "pending_summary": "Private synthetic summary.",
            "pending_details": "/synthetic/private/path",
            "pending": {
                "untouched": false,
                "items": [{"reason":"duplicate_meeting"}, {"reason":"duplicate_meeting"}],
                "advice": "Private synthetic advice."
            }
        });
        let DeletePhase::Pending {
            reason,
            details,
            started,
            ..
        } = pending_phase(&report).unwrap()
        else {
            panic!("expected a pending removal");
        };
        assert!(started);
        assert_eq!(details, "/synthetic/private/path");
        let receipt = DeletedText::read(&report, true);
        for (locale, start, retry) in [
            (Locale::EnUs, "2 items", "Try again"),
            (Locale::PtBr, "2 itens", "Tentar novamente"),
            (Locale::FrFr, "2 éléments", "Réessayer"),
        ] {
            let text = reason.words_in(locale);
            assert!(text.starts_with(start) && text.contains(retry), "{text}");
            let words = receipt.text_in(locale);
            assert!(words.starts_with(i18n::t_in(locale, Key::DeleteInterrupted)));
            assert!(
                words.contains(&text) && !words.contains("synthetic"),
                "{words}"
            );
            assert!(words.ends_with(i18n::t_in(locale, Key::DeleteManualSaveFailed)));
        }
    }

    #[test]
    fn refusals_and_results_explain_what_happened() {
        let refusal = |code: &str, message: &str| {
            delete_refusal(DeleteStep::Delete, &CliError::new(code, message))
        };
        // A refusal before anything changed says nothing was deleted (§4.2).
        assert!(refusal("library_busy", "x").contains("othing was deleted"));
        assert_eq!(
            refusal("invalid_input", "invalid input: bad id."),
            "Couldn't delete the meeting. Bad id."
        );
        // A failed deletion may have begun: it promises nothing.
        assert!(!refusal("invalid_input", "x").contains("othing was deleted"));
        // The dry run that opens the dialog never deletes: its failure says
        // so, and never that the deletion failed.
        let preview = |code: &str, message: &str| {
            delete_refusal(DeleteStep::Preview, &CliError::new(code, message))
        };
        assert_eq!(
            preview("exit", "the CLI exited with exit status: 1"),
            "Couldn't check what would be deleted. BroScribe's command-line tool stopped \
             unexpectedly. Nothing was deleted."
        );
        assert_eq!(
            preview("internal", ""),
            "Couldn't check what would be deleted. Nothing was deleted."
        );
        assert!(!preview("invalid_input", "x").contains("Couldn't delete"));
        // WRT-04: no code reaches the line.
        assert_eq!(
            refusal("exit", "the CLI exited with exit status: 1"),
            "Couldn't delete the meeting. BroScribe's command-line tool stopped unexpectedly."
        );
        assert_eq!(
            deleted_text(&json!({ "state": "deleted" })),
            "Meeting deleted."
        );
        assert!(
            deleted_text(&json!({
                "state": "cleanup_pending",
                "files_removed": 1,
                "pending_summary": "1 item couldn't be removed.",
                "pending": { "advice": "Move…" },
            }))
            .contains("isn’t fully deleted")
        );
        let id = MeetingId::random();
        assert_eq!(
            delete_args(&id, false),
            vec![
                OsString::from("delete"),
                id.as_str().into(),
                "--dry-run".into(),
                "--record-refusal".into()
            ]
        );
        assert_eq!(delete_args(&id, true)[2], OsString::from("--yes"));
    }
}
