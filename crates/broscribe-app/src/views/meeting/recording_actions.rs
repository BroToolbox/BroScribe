//! Per-meeting recording retention and deliberate reprocessing.

use super::*;
use crate::i18n::{self, Key, MenuKey};
use crate::state::{AppEvent, SettingsPage};
use crate::ui::format::{LANGUAGE_NAMES, language_display_name_in};
use crate::ui::select::{AUTO_LANGUAGE_TAG, OptionItem, Picker};
use crate::views::removal_result::LeftInPlace;
use broscribe_core::cleanup::PendingEntry;
use broscribe_core::config::Retention;
use broscribe_core::confirmation::Preview;
use broscribe_core::model_languages::supports_language;
use broscribe_core::retention::{
    self, KeepReason, ReprocessRetention, RetentionStatus, Verdict, reprocess_preview,
};
#[cfg(test)]
use broscribe_core::schema::TrackRole;
use broscribe_core::schema::{Handling, RetentionOverride};
use chrono::{DateTime, FixedOffset};

#[derive(Clone, Copy, PartialEq, Eq)]
enum TranscriptionMode {
    WordsOnly,
    Full,
}

impl TranscriptionMode {
    fn for_meeting(meeting: &Meeting) -> Self {
        if meeting.has_mic_system_pair() {
            Self::Full
        } else {
            Self::WordsOnly
        }
    }

    fn effect(self) -> Key {
        match self {
            Self::WordsOnly => Key::MeetingReprocessWordsOnly,
            Self::Full => Key::MeetingReprocessFull,
        }
    }
}

/// An installed speech model offered to transcribe the meeting again.
struct SpeechChoice {
    profile: Option<String>,
    name: Option<String>,
    fingerprint: String,
    /// The languages it can be told to recognise; `None` when it ignores the
    /// choice.
    languages: Option<Vec<String>>,
}

/// The spoken language to transcribe again in. Nothing chosen keeps the
/// languages saved on the meeting.
struct SpokenLanguage {
    supported: Vec<String>,
    preferred: Vec<String>,
    chosen: String,
}

impl SpokenLanguage {
    /// The app's named languages and the user's own, as far as the model knows
    /// them.
    fn options(&self, locale: Locale) -> Vec<OptionItem> {
        let text = |key| i18n::t_in(locale, key);
        let mut options = vec![
            // Every empty value answers to "auto", which is the next one here.
            OptionItem::new("", text(Key::MeetingReprocessLanguageKeep)).searchable(false),
            OptionItem::new(AUTO_LANGUAGE_TAG, text(Key::SelectLanguageAutomatic)),
        ];
        for tag in self
            .preferred
            .iter()
            .map(String::as_str)
            .chain(LANGUAGE_NAMES.iter().map(|(tag, _)| *tag))
        {
            if supports_language(&self.supported, tag) && !options.iter().any(|o| o.value == tag) {
                options.push(OptionItem::new(tag, language_display_name_in(locale, tag)));
            }
        }
        options
    }
}

impl Render for SpokenLanguage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let text = |key| i18n::t_in(locale, key);
        let options = self.options(locale);
        kit::field(
            "transcribe-again-language-label",
            text(Key::LiveSpokenLanguage),
            Some((
                "transcribe-again-language-help".into(),
                text(Key::MeetingReprocessLanguageHelp).into(),
            )),
            |label| {
                Picker::new(
                    "transcribe-again-language",
                    label,
                    options,
                    &self.chosen,
                    cx,
                    |this, value, _, cx| {
                        this.chosen = value.to_owned();
                        cx.notify();
                    },
                )
            },
            cx,
        )
    }
}

#[derive(Clone)]
struct TranscriptionConfirmation {
    profile: Option<String>,
    name: Option<String>,
    expected_profile: String,
    search: Preview<Option<String>>,
    mode: TranscriptionMode,
    /// `None` when the model ignores the choice.
    language: Option<Entity<SpokenLanguage>>,
    retention: Preview<ReprocessRetention>,
}

#[derive(Clone)]
struct RecordingKeepRequest {
    keep: bool,
    expected: broscribe_core::schema::Recording,
    redo: Option<bool>,
    approved: Option<ops::StopKeepingEffect>,
    opener: gpui::FocusHandle,
}

pub(super) fn can_manage_recording(data: &MeetingData) -> bool {
    matches!(data.audio, AudioSource::Available { .. })
        && data
            .meeting
            .recording
            .as_ref()
            .is_some_and(|recording| recording.handling != Handling::Reference)
}

pub(super) fn can_delete_recording(data: &MeetingData) -> bool {
    can_manage_recording(data) || data.failed_missing_recording
}

pub(super) fn is_kept(data: &MeetingData) -> bool {
    data.meeting
        .recording
        .as_ref()
        .is_some_and(|recording| recording.retention_override == Some(RetentionOverride::Keep))
}

pub(super) fn is_referenced(data: &MeetingData) -> bool {
    data.meeting
        .recording
        .as_ref()
        .is_some_and(|recording| recording.handling == Handling::Reference)
}

pub(super) fn keep_recording_label(kept: bool, locale: i18n::Locale) -> &'static str {
    let key = if kept {
        MenuKey::MenuMeetingStopKeepingRecording
    } else {
        MenuKey::MenuMeetingKeepRecording
    };
    i18n::t_menu_in(locale, key, false)
}

pub(super) fn retention_description(
    data: &MeetingData,
    config: &broscribe_core::config::Config,
    locale: i18n::Locale,
) -> String {
    let text = |key| i18n::t_in(locale, key).to_owned();
    if let Some(entry) = &data.retention_pending {
        return text(if entry.needs_confirmation() {
            Key::MeetingHeaderConfirm
        } else if !entry.untouched {
            Key::MeetingHeaderInterrupted
        } else {
            Key::MeetingHeaderAttention
        });
    }
    match data.audio {
        AudioSource::NoRecording => return text(Key::MeetingNoRecording),
        AudioSource::Missing { .. } => return text(Key::MeetingRecordingMissing),
        AudioSource::Deleted => return text(Key::MeetingHeaderDeleted),
        AudioSource::Available { .. } => {}
    }
    if !is_referenced(data) && data.recording_legacy {
        return text(Key::MeetingHeaderLegacy);
    }
    if !is_referenced(data) && is_kept(data) {
        return text(Key::MeetingHeaderKept);
    }
    let now = broscribe_core::schema::now();
    let status =
        broscribe_core::retention::explain(&data.meeting, config, now, data.recording_in_use);
    text(match status.verdict {
        Verdict::Keep(KeepReason::NoRecording) => Key::MeetingNoRecording,
        Verdict::Keep(KeepReason::NotAvailable) => Key::MeetingRecordingMissing,
        Verdict::Keep(KeepReason::Reference) => Key::MeetingHeaderReference,
        Verdict::Keep(KeepReason::Legacy) => Key::MeetingHeaderLegacy,
        Verdict::Keep(KeepReason::NotProcessed) => Key::MeetingHeaderProcessing,
        Verdict::Keep(KeepReason::LiveJobs) => Key::MeetingHeaderInUse,
        Verdict::Keep(KeepReason::Override) => Key::MeetingHeaderOverride,
        Verdict::Keep(KeepReason::Policy) => Key::MeetingHeaderPolicy,
        Verdict::Keep(KeepReason::WaitingForNames) => Key::MeetingHeaderReview,
        Verdict::Keep(KeepReason::NotYetDue) => {
            if let Some(date) = status.due_at {
                return i18n::fmt_in(
                    locale,
                    Key::MeetingHeaderUntil,
                    &[(
                        "date",
                        &crate::ui::format::local_date_time_in(locale, &date),
                    )],
                );
            }
            Key::MeetingHeaderPolicy
        }
        Verdict::Delete(_) => Key::MeetingHeaderDue,
    })
}

fn sweep_timing(locale: Locale) -> String {
    let hours = retention::SWEEP_INTERVAL.as_secs() / 3600;
    i18n::fmt_in(
        locale,
        Key::MeetingRetentionTiming,
        &[("hours", &crate::ui::format::count_in(locale, hours))],
    )
}

fn stop_keeping_confirmation(locale: Locale, effect: &ops::StopKeepingEffect) -> kit::ConfirmSpec {
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line(
            "stop-keeping-title",
            i18n::t_in(locale, Key::MeetingRetentionStopTitle),
        ),
        "stop-keeping-body",
        "stop-keeping-footer",
        "stop-keeping-cancel",
        kit::confirm_line(
            "stop-keeping-confirm",
            i18n::t_in(locale, Key::MeetingStopKeeping),
        ),
    );
    spec.irreversible = false;
    let after = policy_effect(
        locale,
        &effect.status,
        effect.policy,
        broscribe_core::schema::now(),
    );
    spec.changes.push(kit::confirm_line(
        "stop-keeping-effect",
        i18n::fmt_in(
            locale,
            Key::MeetingRetentionStopEffect,
            &[("after", &after)],
        ),
    ));
    spec.stays.push(kit::confirm_line(
        "stop-keeping-stays",
        i18n::t_in(locale, Key::MeetingRetentionStays),
    ));
    spec
}

fn policy_effect(
    locale: Locale,
    status: &RetentionStatus,
    policy: Retention,
    now: DateTime<FixedOffset>,
) -> String {
    let text = |key| i18n::t_in(locale, key).to_owned();
    if status.verdict == Verdict::Keep(KeepReason::Legacy) {
        return text(Key::MeetingRetentionLegacy);
    }
    if status.verdict.is_delete() {
        return i18n::fmt_in(
            locale,
            Key::MeetingRetentionDue,
            &[("timing", &sweep_timing(locale))],
        );
    }
    let schedule = match policy {
        Retention::KeepForever => text(Key::MeetingRetentionForever),
        Retention::DeleteImmediately { wait_until_named } => text(if wait_until_named {
            Key::MeetingRetentionAfterReview
        } else {
            Key::MeetingRetentionAfterTranscription
        }),
        Retention::DeleteAfterDays { .. } => status.due_at.map_or_else(
            || text(Key::MeetingRetentionNoDate),
            |date| {
                let key = if date <= now {
                    Key::MeetingRetentionDatePast
                } else {
                    Key::MeetingRetentionDateFuture
                };
                i18n::fmt_in(
                    locale,
                    key,
                    &[(
                        "date",
                        &crate::ui::format::local_date_time_in(locale, &date),
                    )],
                )
            },
        ),
    };
    if policy == Retention::KeepForever {
        schedule
    } else if matches!(status.verdict, Verdict::Keep(KeepReason::LiveJobs)) {
        i18n::fmt_in(
            locale,
            Key::MeetingRetentionBusy,
            &[("schedule", &schedule), ("timing", &sweep_timing(locale))],
        )
    } else if matches!(status.verdict, Verdict::Keep(KeepReason::NotProcessed))
        && matches!(policy, Retention::DeleteAfterDays { .. })
    {
        i18n::fmt_in(
            locale,
            Key::MeetingRetentionProcessing,
            &[("schedule", &schedule)],
        )
    } else {
        schedule
    }
}

fn recording_retention_explanation(
    locale: Locale,
    data: &MeetingData,
    config: &Config,
    other_profile: bool,
) -> String {
    if let Some(pending) = &data.retention_pending {
        use crate::views::activity::removal_words_in;
        if !data.retention_pending_saved {
            return i18n::fmt_in(
                locale,
                Key::MeetingRetentionNewRequest,
                &[("summary", &removal_words_in(&pending.summary(), locale))],
            );
        }
        if other_profile {
            return removal_words_in(&pending.other_profile_message(), locale);
        }
        if pending.needs_confirmation() {
            return removal_words_in(&pending.advice, locale);
        }
        return removal_words_in(&pending.message(), locale);
    }
    if !matches!(data.audio, AudioSource::Available { .. }) {
        return i18n::t_in(locale, Key::MeetingRetentionUnavailable).into();
    }
    if is_referenced(data) {
        return i18n::t_in(locale, Key::MeetingRetentionReference).into();
    }
    if data.recording_legacy {
        return format!(
            "{} {}",
            i18n::t_in(locale, Key::ActivityFeedbackLegacyLeftInPlace),
            i18n::t_in(locale, Key::RetentionScope)
        );
    }
    let now = broscribe_core::schema::now();
    if is_kept(data) {
        let without_keep = retention::explain_after_stop_keeping(
            &data.meeting,
            config,
            now,
            data.recording_in_use,
        );
        let after = policy_effect(locale, &without_keep, config.retention, now);
        return i18n::fmt_in(locale, Key::MeetingRetentionKept, &[("after", &after)]);
    }
    let status = retention::explain(&data.meeting, config, now, data.recording_in_use);
    if data
        .meeting
        .recording
        .as_ref()
        .is_some_and(|recording| recording.retention_override == Some(RetentionOverride::DeleteNow))
        && !matches!(status.verdict, Verdict::Delete(_))
    {
        return i18n::fmt_in(
            locale,
            Key::MeetingRetentionScheduled,
            &[("timing", &sweep_timing(locale))],
        );
    }
    let effect = policy_effect(locale, &status, config.retention, now);
    i18n::fmt_in(locale, Key::MeetingRetentionPolicy, &[("effect", &effect)])
}

// These are individual file labels. Copy details still uses the original
// paths and the command's diagnostic wording.
fn recovery_reason(reason: broscribe_core::cleanup::Doubt) -> Key {
    use broscribe_core::cleanup::Doubt::*;
    match reason {
        Unreadable => Key::MeetingRecoveryUnreadable,
        Damaged => Key::MeetingRecoveryDamaged,
        OwnerUnknown => Key::MeetingRecoveryOwner,
        InUse | LegacyJobInUse => Key::MeetingRecoveryInUse,
        NotRegular => Key::MeetingRecoveryType,
        OnlyCopy => Key::MeetingRecoveryOnlyCopy,
        NotRemoved => Key::MeetingRecoveryNotRemoved,
        NotUpdated => Key::MeetingRecoveryNotUpdated,
        UnlistedRecording => Key::MeetingRecoveryUnlisted,
        Waiting => Key::MeetingRecoveryWaiting,
        RecordingInUse => Key::MeetingRecoveryUnsaved,
        LegacyRecordingInUse => Key::MeetingRecoveryRecording,
        RestoreProfile => Key::MeetingRecoveryProfile,
        RestoreVoiceprints => Key::MeetingRecoveryVoice,
        RestoreMeeting => Key::MeetingRecoveryMeeting,
        DuplicateMeeting => Key::MeetingRecoveryDuplicate,
        RestoreRemovalRecord => Key::MeetingRecoveryRemoval,
        RestoreLedger => Key::MeetingRecoveryLedger,
        Legacy | LegacyMarkerRead => Key::MeetingRecoveryLegacy,
        RetainedCapture => Key::MeetingRecoveryRetained,
        LegacyCapture => Key::MeetingRecoveryOld,
        ConfirmDiscard => Key::MeetingRecoveryNewConfirmation,
        OtherProfile => Key::MeetingRecoveryOtherProfile,
    }
}

fn recording_file_facts(data: &MeetingData, cx: &App) -> Option<String> {
    let AudioSource::Available { ref path, .. } = data.audio else {
        return None;
    };
    let recording = data.meeting.recording.as_ref()?;
    let name = path.file_name()?.to_string_lossy();
    let size = crate::ui::format::bytes_in(i18n::locale(cx), recording.bytes);
    let location = if is_referenced(data) {
        i18n::t(Key::MeetingFileOriginal, cx)
    } else {
        i18n::t(Key::MeetingFileLibrary, cx)
    };
    Some(format!("{name} · {size} · {location}"))
}

fn retention_label(consequence: &ReprocessRetention, locale: Locale) -> Option<String> {
    let key = match consequence {
        ReprocessRetention::Unavailable
        | ReprocessRetention::Reference
        | ReprocessRetention::Legacy => return None,
        ReprocessRetention::DeleteOnCompletion => Key::MeetingReprocessDeleteOnCompletion,
        ReprocessRetention::DeleteAfterReview => Key::MeetingReprocessDeleteAfterReview,
        ReprocessRetention::DeleteFrom(due) => {
            let date = crate::ui::format::local_date_time_in(locale, due);
            return Some(i18n::fmt_in(
                locale,
                Key::MeetingReprocessDeleteFrom,
                &[("date", &date)],
            ));
        }
        ReprocessRetention::Keep => Key::MeetingReprocessKeep,
    };
    Some(i18n::t_in(locale, key).to_owned())
}

#[derive(Clone)]
enum RecordingName {
    Title(Option<String>),
    Date(DateTime<FixedOffset>),
}

impl RecordingName {
    fn from_plan(plan: &serde_json::Value) -> Option<Self> {
        if let Some(title) = plan["meeting_title"]
            .as_str()
            .filter(|title| !title.trim().is_empty())
        {
            return Some(Self::Title(Some(title.to_owned())));
        }
        let started = DateTime::parse_from_rfc3339(plan["meeting_started_at"].as_str()?).ok()?;
        Some(Self::Date(started))
    }

    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Title(title) => shown_title_in(locale, title.as_deref()),
            Self::Date(at) => crate::ui::format::recording_from_in(locale, at),
        }
    }
}

/// Keep only the display fields of the preview. The approval fence is bound
/// separately to the action and never derived from translated text.
struct RecordingPlan {
    name: Option<RecordingName>,
    blocked: Option<String>,
    audio_stays: bool,
    items: Option<u64>,
    legacy: bool,
    already_absent: bool,
    changed: bool,
    moved: bool,
    left: Option<(Vec<broscribe_core::cleanup::LeftItem>, bool)>,
}

impl RecordingPlan {
    fn read(plan: &serde_json::Value) -> Self {
        let audio_stays = plan["audio_stays"] == true;
        let left = LeftInPlace::items(plan);
        let legacy = plan.get("legacy_recording_kept").map_or_else(
            || {
                audio_stays
                    && plan["left_in_place"].as_array().is_some_and(|items| {
                        items.iter().any(|item| item["reason"] == "legacy_audio")
                    })
            },
            serde_json::Value::is_string,
        );
        Self {
            name: RecordingName::from_plan(plan),
            blocked: plan["delete_blocked"].as_str().map(str::to_owned),
            audio_stays,
            items: plan["items_to_remove"].as_u64(),
            legacy,
            already_absent: plan["recording_outcome"] == "already_absent",
            changed: plan["preview_changed"] == true,
            moved: plan["moved_original"] == true,
            left,
        }
    }

    fn spec_in(&self, locale: Locale) -> kit::ConfirmSpec {
        let text = |key| i18n::t_in(locale, key);
        let just_keep = self.audio_stays && self.items == Some(0) && !self.legacy;
        let (plain, named, action) = if just_keep {
            (
                Key::MeetingRecordingKeepTitle,
                Key::MeetingRecordingKeepNamed,
                Key::ActivityActionKeepRecording,
            )
        } else if self.audio_stays {
            (
                Key::MeetingRecordingCleanTitle,
                Key::MeetingRecordingCleanNamed,
                Key::MeetingRecordingConfirmCleanup,
            )
        } else {
            (
                Key::MeetingRecordingDeleteTitle,
                Key::MeetingRecordingDeleteNamed,
                Key::MeetingDeleteRecording,
            )
        };
        let question = match &self.name {
            Some(name) => i18n::fmt_in(locale, named, &[("meeting", &name.text_in(locale))]),
            None => text(plain).into(),
        };
        let mut spec = kit::ConfirmSpec::new(
            kit::confirm_line("delete-recording-title", question),
            "delete-recording-body",
            "delete-recording-footer",
            "delete-recording-cancel",
            kit::confirm_line("delete-recording-confirm", text(action)),
        );
        spec.scroll_title = true;
        spec.irreversible = !just_keep && self.blocked.is_none();
        spec.primary_action = just_keep;
        if let Some(words) = &self.blocked {
            // The CLI has no separate reason code. Only translate known refusals.
            let reason = [
                Key::MeetingRecordingBlockTranscription,
                Key::MeetingRecordingBlockJob,
                Key::MeetingRecordingBlockPending,
                Key::MeetingRecordingBlockLive,
                Key::MeetingRecordingBlockFolder,
            ]
            .into_iter()
            .find(|key| words == i18n::t_in(Locale::EnUs, *key))
            .map_or(words.as_str(), text);
            spec.title.1 = text(Key::MeetingRecordingBlocked).into();
            spec.cancel_key = Key::CommonClose;
            spec.action_visible = false;
            spec.status = Some((
                kit::confirm_line("delete-recording-blocked", reason.to_owned()),
                StatusKind::Failed,
            ));
        } else {
            if self.changed {
                spec.status = Some((
                    kit::confirm_line(
                        "delete-recording-plan-changed",
                        text(Key::MeetingRecordingPlanChanged),
                    ),
                    StatusKind::Attention,
                ));
            }
            let removes = if self.audio_stays {
                match self.items {
                    Some(0) => None,
                    Some(count) => Some(i18n::plural_in(
                        locale,
                        i18n::PluralKey::MeetingRecordingRelated,
                        count,
                    )),
                    None => Some(text(Key::MeetingRecordingCopies).to_owned()),
                }
            } else {
                Some(
                    text(if self.already_absent {
                        Key::MeetingRecordingAlreadyAbsent
                    } else {
                        Key::MeetingRecordingPermanent
                    })
                    .to_owned(),
                )
            };
            if let Some(words) = removes {
                spec.goes
                    .push(kit::confirm_line("delete-recording-removes", words));
            }
            if let Some((items, legacy)) = &self.left {
                spec.stays.push(kit::confirm_line(
                    "delete-recording-retained",
                    LeftInPlace::describe_in(items, *legacy, true, self.audio_stays, locale),
                ));
            } else if self.audio_stays {
                spec.stays.push(kit::confirm_line(
                    "delete-recording-effect",
                    text(Key::MeetingRecordingFileStays),
                ));
            }
            if self.audio_stays && !self.legacy {
                spec.changes.push(kit::confirm_line(
                    "delete-recording-keep-override",
                    text(Key::MeetingRecordingSaveKeep),
                ));
            }
            if self.moved {
                spec.warning = Some(kit::confirm_line(
                    "delete-recording-only-copy",
                    text(Key::MeetingRecordingOnlyCopy),
                ));
            }
        }
        spec.stays.push(kit::confirm_line(
            "delete-recording-keeps",
            text(Key::MeetingRecordingStays),
        ));
        spec
    }
}

fn plan_has_dialog(plan: &serde_json::Value) -> bool {
    plan["delete_blocked"].is_string()
        || (plan["recording_fence"].is_string()
            && plan["verdict"].as_str() != Some("cannot_inspect")
            && plan["reason"].as_str() == Some("override"))
}

/// Retain the operands of a recording receipt. Support details and folder paths
/// stay verbatim, while visible words follow the language of the open meeting.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum RecordingResult {
    StoppedKeeping(Box<ops::StopKeepingEffect>),
    Pending {
        lead: Key,
        summary: String,
        advice: String,
    },
    Interrupted {
        reason: Key,
        present: bool,
    },
    Left {
        items: Vec<broscribe_core::cleanup::LeftItem>,
        legacy: bool,
        deleted: Option<Key>,
        kept: bool,
        details: String,
        folder: Option<PathBuf>,
    },
    Cleanup {
        reply: serde_json::Value,
        details: Option<String>,
        done: bool,
    },
}

impl RecordingResult {
    pub(super) fn kind(&self) -> StatusKind {
        match self {
            Self::StoppedKeeping(_) | Self::Left { .. } => StatusKind::Done,
            Self::Cleanup {
                details: Some(_), ..
            }
            | Self::Cleanup { done: true, .. } => StatusKind::Done,
            _ => StatusKind::Failed,
        }
    }

    pub(super) fn details(&self) -> Option<(&str, Option<&PathBuf>)> {
        match self {
            Self::Left {
                details, folder, ..
            } => Some((details, folder.as_ref())),
            Self::Cleanup {
                details: Some(details),
                ..
            } => Some((details, None)),
            _ => None,
        }
    }

    pub(super) fn text_in(&self, locale: Locale) -> String {
        let text = |key| i18n::t_in(locale, key);
        match self {
            Self::StoppedKeeping(effect) => {
                let key = if effect.status.verdict == Verdict::Keep(KeepReason::Legacy) {
                    Key::MeetingRecordingCleared
                } else {
                    Key::MeetingRecordingResumed
                };
                let timing = policy_effect(
                    locale,
                    &effect.status,
                    effect.policy,
                    broscribe_core::schema::now(),
                );
                i18n::fmt_in(locale, key, &[("timing", &timing)])
            }
            Self::Pending {
                lead,
                summary,
                advice,
            } => {
                use crate::views::activity::removal_words_in;
                [
                    text(*lead).into(),
                    removal_words_in(summary, locale),
                    removal_words_in(advice, locale),
                ]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" ")
            }
            Self::Interrupted { reason, present } => {
                let message = i18n::fmt_in(
                    locale,
                    Key::MeetingRecordingStop,
                    &[("reason", text(*reason))],
                );
                if *present {
                    format!("{} {message}", text(Key::MeetingRecordingPresent))
                } else {
                    message
                }
            }
            Self::Left {
                items,
                legacy,
                deleted,
                kept,
                ..
            } => {
                let words = LeftInPlace::words_in(items, *legacy, locale);
                if let Some(done) = deleted {
                    format!("{} {words}", text(*done))
                } else if *kept {
                    format!("{words} {}", text(Key::MaintenanceSavedOverride))
                } else {
                    words
                }
            }
            Self::Cleanup { reply, .. } => {
                crate::views::activity::cleanup_feedback_in(reply, locale).1
            }
        }
    }
}

fn recording_left(reply: &serde_json::Value, deleted: Option<Key>) -> Option<RecordingResult> {
    let (items, legacy) = LeftInPlace::items(reply)?;
    Some(RecordingResult::Left {
        details: LeftInPlace::details(reply, &items),
        folder: LeftInPlace::folder(reply, &items, legacy),
        items,
        legacy,
        deleted,
        kept: reply["retention_override"] == "keep",
    })
}

fn delete_recording_notice(reply: &serde_json::Value) -> Notice {
    let deleted = reply["deleted"] == true || reply["state"] == "deleted";
    let removed = reply["files_removed"].as_u64().unwrap_or_default() > 0;
    let done = if reply["recording_outcome"] == "already_absent" {
        if removed {
            Key::MeetingRecordingAbsentCopies
        } else {
            Key::MeetingRecordingAbsent
        }
    } else {
        Key::MeetingRecordingDeleted
    };
    let pending = &reply["pending"];
    if pending.is_null()
        && let Some(left) = recording_left(reply, deleted.then_some(done))
    {
        Notice::Recording(left)
    } else if deleted {
        Notice::Done(done)
    } else if pending.is_object() {
        let lead = if pending["untouched"] == true && !removed {
            Key::MeetingFailureNothingDeleted
        } else {
            Key::MeetingRecordingPartial
        };
        let summary = reply["pending_summary"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                serde_json::from_value::<PendingEntry>(pending.clone())
                    .ok()
                    .map(|entry| entry.summary())
            })
            .unwrap_or_default();
        Notice::Recording(RecordingResult::Pending {
            lead,
            summary,
            advice: pending["advice"].as_str().unwrap_or_default().into(),
        })
    } else if let Ok(stop) =
        serde_json::from_value::<retention::Interruption>(reply["interruption"].clone())
    {
        use retention::StopReason;
        let reason = match stop.reason {
            StopReason::TargetChanged => Key::MeetingRecordingStopChanged,
            StopReason::PolicyChanged => Key::MeetingRecordingStopPolicy,
            StopReason::PendingWriteFailed => Key::MeetingRecordingStopPending,
            StopReason::ProgressWriteFailed => Key::MeetingRecordingStopProgress,
            StopReason::Failed { code, .. } if code == "library_busy" => {
                Key::MeetingRecordingStopBusy
            }
            StopReason::Failed { .. } => Key::MeetingRecordingStopFailed,
        };
        Notice::Recording(RecordingResult::Interrupted {
            reason,
            present: reply["recording_present"] == true,
        })
    } else if reply["retention_error"].is_object() {
        Notice::Failure(Key::MeetingRecordingCheckActivity)
    } else if reply["retention_override"].as_str() == Some("delete_now") {
        Notice::Done(Key::MeetingRecordingRequested)
    } else if reply["recording_state"] == "available" {
        Notice::Failure(Key::MeetingRecordingUnconfirmed)
    } else {
        Notice::Done(Key::MeetingRecordingGone)
    }
}

impl MeetingView {
    #[cfg(test)]
    pub(crate) fn emit_test_recording_result(&self, cx: &mut Context<Self>) {
        let reply = serde_json::json!({
            "retention_override": "keep",
            "left_in_place": [{"path": "/synthetic/audio.wav", "reason": "changed"}],
            "left_in_place_details": "Synthetic recording cleanup details",
        });
        self.emit_write_result(&delete_recording_notice(&reply), cx);
        self.emit_write_result(
            &Notice::Saved {
                edit: SavedEdit::Message(Key::MeetingEditUndone),
                refresh_failed: false,
            },
            cx,
        );
    }

    pub(super) fn recording_request_block(&self, data: &MeetingData, cx: &App) -> Option<Key> {
        let entry = data
            .retention_pending
            .as_ref()
            .filter(|_| data.retention_pending_saved)?;
        if entry.check_profile(self.state.read(cx).library()).is_err() {
            Some(Key::MenuReasonKeepOtherProfile)
        } else {
            (!entry.untouched).then_some(Key::MenuReasonKeepRemovalStarted)
        }
    }

    pub(super) fn recording_keep_reason(&self, data: &MeetingData, cx: &App) -> Option<Key> {
        if let Some(reason) = self.recording_request_block(data, cx) {
            Some(reason)
        } else if is_referenced(data) {
            Some(Key::MenuReasonKeepOutsideLibrary)
        } else if data.failed_missing_recording {
            Some(Key::MenuReasonKeepMissingRecording)
        } else if !can_manage_recording(data) {
            Some(Key::MenuReasonKeepNoRecording)
        } else if data.meeting.recording.as_ref().is_some_and(|recording| {
            recording.retention_override == Some(RetentionOverride::DeleteNow)
        }) {
            Some(Key::MenuReasonKeepScheduledDeletion)
        } else if self.dialog_open() {
            Some(Key::MenuReasonKeepCloseDialog)
        } else {
            self.busy.as_ref().map(|(_, wait)| *wait)
        }
    }

    pub(crate) fn set_recording_keep_choice(
        &mut self,
        keep: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.embedded && !self.on_current_meeting(cx) {
            return;
        }
        let Some(data) = self.data.as_ref() else {
            return;
        };
        if keep == is_kept(data)
            || self.recording_keep_reason(data, cx).is_some()
            || window.has_active_dialog(cx)
        {
            return;
        }
        let Some(expected) = data.meeting.recording.clone() else {
            return;
        };
        self.run_recording_keep(keep, expected, None, window, cx);
    }

    fn confirm_stop_keeping(
        &mut self,
        mut request: RecordingKeepRequest,
        effect: ops::StopKeepingEffect,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_recording_retention(window, cx);
        let opener = request.opener.clone();
        request.approved = Some(effect.clone());
        self.recording_options_open = true;
        cx.notify();
        let cancel = cx.weak_entity();
        let confirm = cancel.clone();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| Some(stop_keeping_confirmation(i18n::locale(cx), &effect)),
            move |_, cx| {
                let _ = cancel.update(cx, |view, cx| {
                    view.recording_options_open = false;
                    cx.notify();
                });
                true
            },
            move |window, cx| {
                let _ = confirm.update(cx, |view, cx| {
                    view.recording_options_open = false;
                    view.write_recording_keep(request.clone(), window, cx);
                    cx.notify();
                });
                true
            },
        );
    }

    pub(super) fn run_recording_keep(
        &mut self,
        keep: bool,
        expected: broscribe_core::schema::Recording,
        redo: Option<bool>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog_open() {
            return;
        }
        let opener = if self.recording_retention_more.is_open(cx) {
            self.delete_focus.clone()
        } else if self.recording_retention.is_open(cx) {
            self.recording_retention_focus.clone()
        } else {
            window
                .focused(cx)
                .unwrap_or_else(|| self.delete_focus.clone())
        };
        self.write_recording_keep(
            RecordingKeepRequest {
                keep,
                expected,
                redo,
                approved: None,
                opener,
            },
            window,
            cx,
        );
    }

    fn write_recording_keep(
        &mut self,
        request: RecordingKeepRequest,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.embedded && !self.on_current_meeting(cx) {
            return;
        }
        let id = self.meeting_id.clone();
        let data_dir = self.state.read(cx).paths().data_dir.clone();
        let write = request.clone();
        let redo = request.redo;
        self.run_write_then_maybe(
            EditTarget::Recording,
            Key::MeetingWaitKeep,
            window,
            cx,
            move |lib| {
                let check = ops::RecordingKeepCheck {
                    approved: write.approved.as_ref(),
                    probe: &*NativePlatform::process_probe(),
                };
                ops::set_recording_keep_checked(
                    lib,
                    &data_dir,
                    &id,
                    write.keep,
                    Some(&write.expected),
                    Some(check),
                )
            },
            move |view, result, window, cx| {
                let notice = match result {
                    Ok(ops::RecordingKeepOutcome::Confirm(effect)) => {
                        if (!view.embedded || view.on_current_meeting(cx))
                            && !view.dialog_open()
                            && !window.has_active_dialog(cx)
                        {
                            view.confirm_stop_keeping(request, effect, window, cx);
                        }
                        return None;
                    }
                    Ok(ops::RecordingKeepOutcome::Changed(edit, effect)) => {
                        if let Some(redo) = redo {
                            view.finish_recording_keep_replay(redo, Ok(edit.recording))
                        } else {
                            let (kind, notice) = if let Some(effect) = effect {
                                (
                                    MeetingEditKind::StopKeeping,
                                    Notice::Recording(RecordingResult::StoppedKeeping(Box::new(
                                        effect,
                                    ))),
                                )
                            } else {
                                (
                                    MeetingEditKind::KeepRecording,
                                    Notice::Done(Key::MeetingRecordingKept),
                                )
                            };
                            view.remember_recording_keep(kind, edit.recording);
                            notice
                        }
                    }
                    Err(error) => {
                        if let Some(redo) = redo {
                            view.finish_recording_keep_replay(redo, Err(error))
                        } else {
                            Notice::FailedWithCause(
                                Some(Key::MeetingFailureKeep),
                                MeetingCause::from_core(&error),
                            )
                        }
                    }
                };
                Some(notice)
            },
        );
    }

    pub(super) fn offer_delete_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.offer_delete_recording_from(self.delete_focus.clone(), window, cx);
    }

    fn offer_delete_recording_from(
        &mut self,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.dialog_open()
            || window.has_active_dialog(cx)
            || !self.data.as_ref().is_some_and(|data| {
                can_delete_recording(data) && self.recording_request_block(data, cx).is_none()
            })
            || self.write_refused_while_busy(&EditTarget::Recording, cx)
        {
            return;
        }
        self.recording_options_open = true;
        self.edit_status.remove(&EditTarget::Recording);
        cx.notify();
        let task = self.state.read(cx).run_cli(
            super::super::settings::args([
                "retention",
                "delete-now",
                self.meeting_id.as_str(),
                "--dry-run",
                "--record-refusal",
            ]),
            ChildKind::Command,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |view, window, cx| {
                if !view.on_current_meeting(cx) || window.has_active_dialog(cx) {
                    view.recording_options_open = false;
                    cx.notify();
                    return;
                }
                let plan = match result {
                    Ok(plan) if plan_has_dialog(&plan) => plan,
                    Ok(plan) => {
                        view.recording_options_open = false;
                        if let Ok(pending) =
                            serde_json::from_value::<PendingEntry>(plan["pending"].clone())
                            && let Some(data) = view.data.as_mut()
                        {
                            data.retention_pending_saved = pending.preview_only;
                            data.retention_pending = Some(pending);
                            view.recording_action_error(
                                Notice::Failure(Key::MeetingFailureNothingDeleted),
                                cx,
                            );
                            if !view.recording_retention_open(cx) {
                                view.show_recording_retention_from(false, &opener, window, cx);
                            }
                            // Supersede any load that started before the CLI saved the refusal.
                            view.reload(window, cx);
                        } else {
                            view.recording_action_error(
                                Notice::Failure(Key::MeetingRecordingRefused),
                                cx,
                            );
                        }
                        return;
                    }
                    Err(error) => {
                        view.recording_options_open = false;
                        view.recording_action_error(
                            Notice::FailedWithCause(
                                Some(Key::MeetingFailureDeleteCheck),
                                MeetingCause::Command(error),
                            ),
                            cx,
                        );
                        return;
                    }
                };
                view.show_delete_recording_confirmation(opener, &plan, window, cx);
            });
        })
        .detach();
    }

    pub(crate) fn confirm_recording_retry(
        &mut self,
        plan: &serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.dialog_open()
            || self.busy.is_some()
            || (self.data.is_none() && self.load_error.is_none())
        {
            return false;
        }
        if plan_has_dialog(plan) {
            self.dismiss_recording_retention(window, cx);
            let opener = window
                .focused(cx)
                .unwrap_or_else(|| self.detail_focus().clone());
            self.recording_options_open = true;
            self.edit_status.remove(&EditTarget::Recording);
            self.show_delete_recording_confirmation(opener, plan, window, cx);
        } else {
            self.recording_action_error(Notice::Failure(Key::MeetingRecordingRefused), cx);
        }
        true
    }

    fn show_delete_recording_confirmation(
        &mut self,
        opener: gpui::FocusHandle,
        plan: &serde_json::Value,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let preview = RecordingPlan::read(plan);
        if preview.blocked.is_none() && preview.legacy && preview.items == Some(0) {
            self.recording_options_open = false;
            if let Some(left) = recording_left(plan, None) {
                self.recording_receipt(&left, preview.name, cx);
                self.edit_status
                    .insert(EditTarget::Recording, Notice::Recording(left));
                self.last_edit = Some(EditTarget::Recording);
                cx.notify();
            }
            return;
        }
        let fence = plan["recording_fence"]
            .as_str()
            .filter(|_| preview.blocked.is_none())
            .map(str::to_owned);
        self.recording_confirmation_fence.clone_from(&fence);
        let cancel = cx.weak_entity();
        let confirm = cancel.clone();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| Some(preview.spec_in(i18n::locale(cx))),
            move |_, cx| {
                let _ = cancel.update(cx, |view, cx| {
                    view.recording_options_open = false;
                    view.recording_confirmation_fence = None;
                    cx.notify();
                });
                true
            },
            move |window, cx| {
                let _ = confirm.update(cx, |view, cx| {
                    view.recording_options_open = false;
                    view.recording_confirmation_fence = None;
                    if let Some(fence) = fence.clone()
                        && view.on_current_meeting(cx)
                    {
                        view.delete_recording(fence, window, cx);
                    }
                    cx.notify();
                });
                true
            },
        );
    }

    fn recording_receipt(
        &self,
        result: &RecordingResult,
        name: Option<RecordingName>,
        cx: &mut Context<Self>,
    ) {
        let RecordingResult::Left {
            items,
            legacy,
            details,
            folder,
            ..
        } = result
        else {
            return;
        };
        let items = items.clone();
        let legacy = *legacy;
        self.state
            .read(cx)
            .activity()
            .clone()
            .update(cx, |feed, cx| {
                feed.maintenance_removal_completed(
                    details.clone(),
                    folder.clone(),
                    move |locale| {
                        let label = match &name {
                            Some(name) => i18n::fmt_in(
                                locale,
                                Key::MeetingRecordingCleanupFor,
                                &[("name", &name.text_in(locale))],
                            ),
                            None => i18n::t_in(locale, Key::MeetingRecordingCleanup).to_owned(),
                        };
                        (label, LeftInPlace::words_in(&items, legacy, locale))
                    },
                    cx,
                );
            });
    }

    fn delete_recording(&mut self, fence: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.write_refused_while_busy(&EditTarget::Recording, cx) {
            return;
        }
        self.stop_owned_playback(cx);
        self.samples.stop(&self.state, cx);
        let cli = self.state.read(cx).cli().clone();
        let args = super::super::settings::args([
            "retention",
            "delete-now",
            self.meeting_id.as_str(),
            "--yes",
            "--expected-recording",
            &fence,
        ]);
        self.run_write_then_maybe(
            EditTarget::Recording,
            Key::MeetingWaitDelete,
            window,
            cx,
            move |_| Ok(cli.run_blocking(&args, ChildKind::Command)),
            |view, result, window, cx| match result {
                Ok(Ok(reply)) if reply["preview_changed"] == true && plan_has_dialog(&reply) => {
                    view.confirm_recording_retry(&reply, window, cx);
                    view.reload(window, cx);
                    None
                }
                Ok(Ok(reply)) if reply["preview_changed"] == true => {
                    Some(Notice::Failure(Key::MeetingRecordingChangedBlocked))
                }
                Ok(Ok(reply)) => {
                    if reply["deleted"].as_bool() == Some(true)
                        && view.details_delete_focus.is_focused(window)
                    {
                        view.focus_about(about::Section::Details, window, cx);
                    }
                    let notice = delete_recording_notice(&reply);
                    // A partial deletion can leave files behind and a pending
                    // request at the same time. Activity still needs its receipt.
                    let name = RecordingName::Title(view.saved_title().map(str::to_owned));
                    if let Notice::Recording(left @ RecordingResult::Left { .. }) = &notice {
                        view.recording_receipt(left, Some(name), cx);
                    } else if !reply["pending"].is_null()
                        && let Some(left) = recording_left(&reply, None)
                    {
                        view.recording_receipt(&left, Some(name), cx);
                    }
                    Some(notice)
                }
                Ok(Err(e)) => Some(Notice::FailedWithCause(
                    Some(Key::MeetingFailureDelete),
                    MeetingCause::Command(e),
                )),
                Err(e) => Some(Notice::FailedWithCause(
                    Some(Key::MeetingFailureDelete),
                    MeetingCause::from_core(&e),
                )),
            },
        );
    }

    pub(crate) fn offer_transcribe_again(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_open()
            || window.has_active_dialog(cx)
            || !self.data.as_ref().is_some_and(|data| {
                matches!(data.audio, AudioSource::Available { .. }) && data.processing_job.is_none()
            })
            || self.write_refused_while_busy(&EditTarget::Processing, cx)
        {
            return;
        }
        self.recording_options_open = true;
        cx.notify();
        let task = self.state.read(cx).run_cli(
            super::super::settings::args(["models", "list"]),
            ChildKind::Command,
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let selection = this
                .update_in(cx, |view, window, cx| {
                    if !view.on_current_meeting(cx) || window.has_active_dialog(cx) {
                        view.recording_options_open = false;
                        cx.notify();
                        return None;
                    }
                    let reply = match result {
                        Ok(reply) => reply,
                        Err(error) => {
                            view.recording_options_open = false;
                            view.edit_status.insert(
                                EditTarget::Processing,
                                Notice::FailedWithCause(
                                    Some(Key::MeetingFailureModels),
                                    MeetingCause::Command(error),
                                ),
                            );
                            cx.notify();
                            return None;
                        }
                    };
                    let Some(search_confirmation) = reply["search"]["search_confirmation"].as_str()
                    else {
                        view.recording_options_open = false;
                        view.edit_status.insert(
                            EditTarget::Processing,
                            Notice::Failure(Key::MeetingFailureSearch),
                        );
                        cx.notify();
                        return None;
                    };
                    let search = Preview {
                        label: reply["search"]["remote_search_provider"]
                            .as_str()
                            .map(str::to_owned),
                        token: search_confirmation.to_owned(),
                    };
                    let list = super::super::settings::parse_models_list(&reply);
                    let installed = |id: &str| {
                        list.rows.iter().any(|model| {
                            model.id == id
                                && model.installed()
                                && model.platform_supported
                                && model.license_verified
                        })
                    };
                    let mut used = std::collections::HashSet::new();
                    let named = reply["profiles"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|entry| Some((Some(entry["id"].as_str()?), entry)));
                    let mut options: Vec<_> =
                        std::iter::once((None, &reply["active_speech_profile"]))
                            .chain(named)
                            .filter_map(|(profile, entry)| {
                                let asr = entry["asr"].as_str()?;
                                let fingerprint = entry["speech_profile_fingerprint"].as_str()?;
                                (installed(asr) && used.insert(asr)).then(|| SpeechChoice {
                                    profile: profile.map(str::to_owned),
                                    name: list.registry_name(asr).map(str::to_owned),
                                    fingerprint: fingerprint.to_owned(),
                                    languages: list
                                        .rows
                                        .iter()
                                        .find(|model| model.id == asr)
                                        .and_then(|model| model.language_choices.clone()),
                                })
                            })
                            .collect();
                    if options.len() == 1 {
                        let choice = options.pop().unwrap();
                        view.prepare_transcription_confirmation(choice, search, window, cx);
                        return None;
                    }
                    if options.is_empty() {
                        view.recording_options_open = false;
                        view.edit_status.insert(
                            EditTarget::Processing,
                            Notice::Failure(Key::MeetingReprocessDownloadModel),
                        );
                        cx.notify();
                        return None;
                    }
                    let buttons: Vec<_> =
                        std::iter::once(gpui::PromptButton::cancel(i18n::t(Key::CommonCancel, cx)))
                            .chain(options.iter().map(|choice| {
                                gpui::PromptButton::new(choice.name.clone().unwrap_or_else(|| {
                                    i18n::t(Key::SetupUnnamedModel, cx).to_owned()
                                }))
                            }))
                            .collect();
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "choosing an installed model or cancelling"
                    )]
                    let prompt = window.prompt(
                        gpui::PromptLevel::Info,
                        i18n::t(Key::MeetingReprocessChooseModel, cx),
                        None,
                        &buttons,
                        cx,
                    );
                    Some((prompt, options, search))
                })
                .ok()
                .flatten();
            if let Some((prompt, options, search)) = selection {
                let choice = prompt.await.ok().and_then(|choice| choice.checked_sub(1));
                let _ = this.update_in(cx, |view, window, cx| {
                    if view.on_current_meeting(cx) && !window.has_active_dialog(cx) {
                        if let Some(choice) =
                            choice.and_then(|choice| options.into_iter().nth(choice))
                        {
                            view.prepare_transcription_confirmation(choice, search, window, cx);
                            return;
                        }
                        view.delete_focus.focus(window, cx);
                    }
                    view.recording_options_open = false;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn prepare_transcription_confirmation(
        &mut self,
        choice: SpeechChoice,
        search: Preview<Option<String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(data) = self.data.as_ref() else {
            return;
        };
        if !matches!(data.audio, AudioSource::Available { .. }) {
            self.recording_options_open = false;
            cx.notify();
            return;
        }
        let Ok(retention) = retention::reprocess_preview_with_origin(
            &data.meeting,
            self.state.read(cx).config(),
            broscribe_core::schema::now(),
            data.recording_legacy,
        ) else {
            self.recording_options_open = false;
            self.edit_status.insert(
                EditTarget::Processing,
                Notice::Failure(Key::MeetingFailureRetention),
            );
            cx.notify();
            return;
        };
        let mode = TranscriptionMode::for_meeting(&data.meeting);
        let preferred = self.state.read(cx).config().effective_preferred_languages();
        let approval = TranscriptionConfirmation {
            profile: choice.profile,
            name: choice.name,
            expected_profile: choice.fingerprint,
            search,
            mode,
            language: choice.languages.map(|supported| {
                cx.new(|_| SpokenLanguage {
                    supported,
                    preferred,
                    chosen: String::new(),
                })
            }),
            retention,
        };
        self.confirm_transcription(approval, false, window, cx);
    }

    fn transcription_spec(
        approval: &TranscriptionConfirmation,
        changed: bool,
        locale: Locale,
    ) -> kit::ConfirmSpec {
        let text = |key| i18n::t_in(locale, key);
        let name = approval
            .name
            .as_deref()
            .unwrap_or_else(|| text(Key::SetupUnnamedModel));
        let search = approval.search.label.as_deref().map_or_else(
            || text(Key::MeetingReprocessSearchLocal).to_owned(),
            |destination| {
                i18n::fmt_in(
                    locale,
                    Key::MeetingReprocessSearchRemote,
                    &[("destination", destination)],
                )
            },
        );
        let mut spec = kit::ConfirmSpec::new(
            kit::confirm_line("transcribe-again-title", text(Key::MeetingReprocessTitle)),
            "transcribe-again-body",
            "transcribe-again-footer",
            "transcribe-again-cancel",
            kit::confirm_line(
                "transcribe-again-confirm",
                text(Key::MeetingReprocessConfirm),
            ),
        );
        spec.warning = Some(kit::confirm_line(
            "transcribe-again-effect",
            text(approval.mode.effect()),
        ));
        spec.changes.push(kit::confirm_line(
            "transcribe-again-model",
            i18n::fmt_in(locale, Key::MeetingReprocessModel, &[("model", name)]),
        ));
        match &approval.language {
            Some(language) => spec.footer_controls = Some(language.clone().into()),
            None => spec.changes.push(kit::confirm_line(
                "transcribe-again-language-ignored",
                text(Key::MeetingReprocessLanguageIgnored),
            )),
        }
        spec.changes.push(kit::confirm_line(
            "transcribe-again-corrections",
            text(Key::MeetingReprocessCorrections),
        ));
        spec.changes.push(kit::confirm_line(
            "transcribe-again-samples",
            text(Key::MeetingReprocessSamples),
        ));
        spec.changes.push(kit::confirm_line(
            "transcribe-again-results",
            text(Key::MeetingReprocessResults),
        ));
        spec.changes
            .push(kit::confirm_line("transcribe-again-search", search));
        if approval.retention.label == ReprocessRetention::Legacy {
            spec.stays.push(kit::confirm_line(
                "transcribe-again-retention",
                text(Key::MeetingReprocessLegacy),
            ));
        } else if let Some(retention) = retention_label(&approval.retention.label, locale) {
            spec.changes
                .push(kit::confirm_line("transcribe-again-retention", retention));
            spec.caveat = Some(kit::confirm_line(
                "transcribe-again-retention-completion",
                text(Key::MeetingReprocessRetentionCompletion),
            ));
        }
        if changed {
            spec.status = Some((
                kit::confirm_line(
                    "transcribe-again-retention-changed",
                    text(Key::MeetingReprocessRetentionChanged),
                ),
                StatusKind::Attention,
            ));
        }
        spec
    }

    fn confirm_transcription(
        &self,
        approval: TranscriptionConfirmation,
        changed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let display = approval.clone();
        let cancel = cx.weak_entity();
        let confirm = cancel.clone();
        kit::confirm_dialog(
            self.delete_focus.clone(),
            window,
            cx,
            move |cx| {
                Some(Self::transcription_spec(
                    &display,
                    changed,
                    i18n::locale(cx),
                ))
            },
            move |_, cx| {
                let _ = cancel.update(cx, |view, cx| {
                    view.recording_options_open = false;
                    cx.notify();
                });
                true
            },
            move |window, cx| {
                let _ = confirm.update(cx, |view, cx| {
                    view.check_transcription_confirmation(approval.clone(), window, cx);
                });
                true
            },
        );
    }

    fn check_transcription_confirmation(
        &mut self,
        mut approval: TranscriptionConfirmation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.read(cx);
        let library = state.library().clone();
        let data_dir = state.paths().data_dir.clone();
        let meeting_id = self.meeting_id.clone();
        let check = cx.background_executor().spawn(async move {
            let config = Config::load(&data_dir)?;
            let meeting = library.load_meeting_without_words(&meeting_id)?;
            if !meeting
                .recording
                .as_ref()
                .is_some_and(|recording| recording.state == RecordingState::Available)
                || !ops::recording_path(&library, &meeting)?.is_some_and(|path| path.is_file())
            {
                return Ok(None);
            }
            Ok::<_, Error>(Some((
                TranscriptionMode::for_meeting(&meeting),
                reprocess_preview(&library, &meeting, &config, broscribe_core::schema::now())?,
            )))
        });
        cx.spawn_in(window, async move |view, cx| {
            let check = check.await;
            let _ = view.update_in(cx, |view, window, cx| {
                if view.on_current_meeting(cx) && !window.has_active_dialog(cx) {
                    let error = match check {
                        Ok(Some((mode, retention))) if mode == approval.mode => {
                            if retention.token != approval.retention.token {
                                approval.retention = retention;
                                view.confirm_transcription(approval, true, window, cx);
                                return;
                            }
                            let language = approval
                                .language
                                .as_ref()
                                .map(|language| language.read(cx).chosen.clone())
                                .filter(|language| !language.is_empty());
                            view.queue_transcription(
                                approval.profile.as_deref(),
                                Some((
                                    &approval.expected_profile,
                                    &approval.search.token,
                                    &approval.retention.token,
                                )),
                                mode == TranscriptionMode::WordsOnly,
                                language.as_deref(),
                                window,
                                cx,
                            );
                            None
                        }
                        Ok(_) => Some(Key::MeetingReprocessRecordingChanged),
                        Err(_) => Some(Key::MeetingFailureRetention),
                    };
                    if let Some(error) = error {
                        view.edit_status
                            .insert(EditTarget::Processing, Notice::Failure(error));
                    }
                }
                view.recording_options_open = false;
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn on_current_meeting(&self, cx: &App) -> bool {
        matches!(self.state.read(cx).route(), Route::Meeting { id } if *id == self.meeting_id)
    }

    fn recording_action_error(&mut self, notice: Notice, cx: &mut Context<Self>) {
        self.edit_status.insert(EditTarget::Recording, notice);
        cx.notify();
    }

    pub(super) fn retention_choices(&self, data: &MeetingData, cx: &Context<Self>) -> Div {
        let enabled = self.busy.is_none() && !self.recording_options_open;
        kit::stack()
            .child(kit::fact_row(
                "meeting-retention",
                i18n::t(Key::MeetingHeaderRetention, cx),
                retention_description(data, self.state.read(cx).config(), i18n::locale(cx)),
                cx,
            ))
            .when(
                !is_referenced(data) && self.recording_request_block(data, cx).is_none(),
                |details| {
                    details.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(kit::SPACE_2)
                            .child(self.recording_keep_button(data, false, cx))
                            .when(can_delete_recording(data), |row| {
                                row.child(
                                    self.recording_delete_button(
                                        "details-delete-recording",
                                        enabled,
                                        cx,
                                        |view, window, cx| {
                                            view.offer_delete_recording_from(
                                                view.details_delete_focus.clone(),
                                                window,
                                                cx,
                                            );
                                        },
                                    )
                                    .track_focus(&self.details_delete_focus),
                                )
                            }),
                    )
                },
            )
    }

    fn recording_delete_button(
        &self,
        id: &'static str,
        enabled: bool,
        cx: &Context<Self>,
        run: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Button {
        kit::design_button(
            id,
            i18n::t(Key::MeetingDeleteRecording, cx),
            kit::ActionStyle {
                variant: kit::ActionVariant::Outline,
                size: kit::ActionSize::Small,
                disabled_reason: (!enabled).then(|| i18n::t(Key::MeetingWaitCurrent, cx).into()),
                ..Default::default()
            },
            cx,
            run,
        )
    }

    fn recording_keep_button(
        &self,
        data: &MeetingData,
        in_popover: bool,
        cx: &Context<Self>,
    ) -> Button {
        let kept = is_kept(data);
        let id = if in_popover {
            "popover-keep-recording"
        } else {
            "details-keep-recording"
        };
        let full_label = keep_recording_label(kept, i18n::locale(cx));
        let label = if in_popover && kept {
            i18n::t(Key::MeetingStopKeeping, cx)
        } else {
            full_label
        };
        kit::design_button(
            id,
            label,
            kit::ActionStyle {
                variant: kit::ActionVariant::Outline,
                size: kit::ActionSize::Small,
                disabled_reason: self
                    .recording_keep_reason(data, cx)
                    .map(|reason| i18n::t(reason, cx).into()),
                ..Default::default()
            },
            cx,
            move |view, window, cx| view.set_recording_keep_choice(!kept, window, cx),
        )
        .accessibility_label(full_label)
    }

    pub(super) fn show_recording_retention(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show_recording_retention_from(
            false,
            &self.recording_retention_focus.clone(),
            window,
            cx,
        );
    }

    pub(super) fn show_recording_retention_from_more(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_recording_retention_from(true, &self.delete_focus.clone(), window, cx);
    }

    fn show_recording_retention_from(
        &mut self,
        from_more: bool,
        opener: &gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recording_retention_open(cx) {
            self.dismiss_recording_retention(window, cx);
        } else {
            let view = cx.weak_entity();
            let popover = if from_more {
                &self.recording_retention_more
            } else {
                &self.recording_retention
            };
            popover.open_focused_from(
                opener,
                self.recording_retention_close.clone(),
                move |_, cx| {
                    let _ = view.update(cx, |_, cx| cx.notify());
                },
                window,
                cx,
            );
        }
        cx.notify();
    }

    pub(super) fn recording_retention_open(&self, cx: &App) -> bool {
        self.recording_retention.is_open(cx) || self.recording_retention_more.is_open(cx)
    }

    fn dismiss_recording_retention(&self, window: &mut Window, cx: &mut App) {
        if self.recording_retention_more.is_open(cx) {
            self.recording_retention_more.dismiss(window, cx);
        } else if self.recording_retention.is_open(cx) {
            self.recording_retention.dismiss(window, cx);
        }
    }

    pub(super) fn recording_retention_on_more(
        &self,
        trigger: impl IntoElement,
        data: &MeetingData,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        self.recording_retention_more.render(
            "more-recording-retention",
            trigger,
            i18n::t(Key::MeetingRecordingTitle, cx),
            || self.recording_retention_panel(data, cx),
            window,
            cx,
        )
    }

    pub(super) fn recording_retention_status(
        &self,
        id: &'static str,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let status = self.edit_line(&EditTarget::Recording, id, cx)?;
        let undo = self.undo_edits.last().filter(|step| {
            self.busy.is_none()
                && self.last_edit.as_ref() == Some(&EditTarget::Recording)
                && matches!(
                    step.kind,
                    MeetingEditKind::KeepRecording | MeetingEditKind::StopKeeping
                )
                && matches!(
                    self.edit_status.get(&EditTarget::Recording),
                    Some(Notice::Done(_) | Notice::Recording(RecordingResult::StoppedKeeping(_)))
                )
        });
        match undo {
            Some(step) => Some(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(status)
                    .child(
                        kit::text_action(
                            "recording-keep-undo",
                            i18n::t(Key::MenuEditUndo, cx),
                            cx,
                            |view, window, cx| {
                                view.replay_edit(false, window, cx);
                            },
                        )
                        .accessibility_label(i18n::fmt(
                            Key::MenuEditUndoNamed,
                            &[("step", step.kind.label_in(i18n::locale(cx)))],
                            cx,
                        )),
                    )
                    .into_any_element(),
            ),
            None => Some(status.into_any_element()),
        }
    }

    pub(super) fn recording_retention_line(
        &self,
        data: &MeetingData,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let config = self.state.read(cx).config();
        let reason = retention_description(data, config, i18n::locale(cx));
        let why = kit::text_action(
            "meeting-recording-why",
            i18n::t(Key::MeetingHeaderWhy, cx),
            cx,
            Self::show_recording_retention,
        )
        .track_focus(&self.recording_retention_focus)
        .accessibility_label(i18n::t(Key::MeetingHeaderWhyLabel, cx))
        .tooltip(i18n::t(Key::MeetingHeaderWhyHelp, cx));
        let popover = self.recording_retention.render(
            "meeting-recording-retention",
            why,
            i18n::t(Key::MeetingRecordingTitle, cx),
            || self.recording_retention_panel(data, cx),
            window,
            cx,
        );
        div()
            .flex()
            .flex_wrap()
            .min_w_0()
            .max_w_full()
            .items_center()
            .gap(kit::SPACE_2)
            .child(
                text_line(
                    "meeting-recording-retention-label",
                    Role::Label,
                    i18n::fmt(Key::MeetingHeaderRecording, &[("reason", &reason)], cx),
                )
                .debug_selector(|| "meeting-recording-retention-label".into())
                .min_w_0()
                .max_w_full()
                .whitespace_normal()
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground),
            )
            .child(popover)
    }

    fn recording_retention_panel(&self, data: &MeetingData, cx: &Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let config = state.config();
        let blocked = self.recording_request_block(data, cx);
        let other_profile = blocked == Some(Key::MenuReasonKeepOtherProfile);
        let can_manage = !is_referenced(data) && blocked.is_none();
        let reason = retention_description(data, config, i18n::locale(cx));
        let notice = self.edit_status.get(&EditTarget::Recording);
        let duplicates_advice = matches!(
            notice,
            Some(Notice::Recording(RecordingResult::Pending { advice, .. }))
                if data.retention_pending.as_ref().is_some_and(|entry| advice == entry.current_advice())
        );
        let writing_recording = matches!(&self.busy, Some((EditTarget::Recording, _)));
        kit::stack()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(kit::SPACE_2)
                    .child(
                        text_line(
                            "meeting-recording-title",
                            Role::Heading,
                            i18n::t(Key::MeetingRecordingTitle, cx),
                        )
                        .text_role(TextRole::Subheading),
                    )
                    .child(
                        kit::design_button(
                            "meeting-recording-close",
                            i18n::t(Key::CommonClose, cx),
                            kit::ActionStyle {
                                variant: kit::ActionVariant::Ghost,
                                size: kit::ActionSize::Small,
                                ..Default::default()
                            },
                            cx,
                            |view, window, cx| view.dismiss_recording_retention(window, cx),
                        )
                        .track_focus(&self.recording_retention_close),
                    ),
            )
            .when_some(recording_file_facts(data, cx), |body, facts| {
                body.child(
                    text_line("meeting-recording-file", Role::Label, facts)
                        .text_role(TextRole::Caption)
                        .text_color(cx.theme().muted_foreground),
                )
            })
            .child(
                text_line("meeting-recording-reason", Role::Label, reason)
                    .text_role(TextRole::Label),
            )
            .when(!duplicates_advice || writing_recording, |panel| {
                panel.children(self.recording_retention_status("popover-retention-write", cx))
            })
            .child(
                text_line(
                    "meeting-recording-explanation",
                    Role::Label,
                    recording_retention_explanation(i18n::locale(cx), data, config, other_profile),
                )
                .text_role(TextRole::Body),
            )
            .when_some(data.retention_pending.as_ref(), |body, entry| {
                body.child(self.recording_pending_actions(
                    entry,
                    data.retention_pending_saved,
                    other_profile,
                    cx,
                ))
            })
            .when(can_manage, |body| {
                body.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(kit::SPACE_2)
                        .child(self.recording_keep_button(data, true, cx))
                        .when(can_delete_recording(data), |actions| {
                            actions.child(self.recording_delete_button(
                                "popover-delete-recording",
                                self.busy.is_none(),
                                cx,
                                |view, window, cx| {
                                    view.dismiss_recording_retention(window, cx);
                                    let opener = window
                                        .focused(cx)
                                        .unwrap_or_else(|| view.recording_retention_focus.clone());
                                    view.offer_delete_recording_from(opener, window, cx);
                                },
                            ))
                        }),
                )
            })
            .child(kit::text_action(
                "recording-retention-storage-settings",
                i18n::t(Key::MeetingRecordingStorage, cx),
                cx,
                |view, window, cx| {
                    view.dismiss_recording_retention(window, cx);
                    view.state.update(cx, |_, cx| {
                        cx.emit(AppEvent::OpenSettings(Some(SettingsPage::Storage)));
                    });
                },
            ))
            .into_any_element()
    }

    fn recording_pending_actions(
        &self,
        entry: &PendingEntry,
        saved: bool,
        foreign: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let details = if saved {
            entry.details_for_profile(self.state.read(cx).library())
        } else {
            entry.details()
        };
        let args = super::super::settings::args(entry.retry_args());
        let foreign_args = super::super::settings::args(entry.dismiss_args());
        kit::stack()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(kit::SPACE_2)
                    .child(kit::text_action(
                        "recording-pending-copy",
                        i18n::t(Key::CommonCopyDetails, cx),
                        cx,
                        move |_, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(details.clone()));
                        },
                    ))
                    .children(
                        entry
                            .ledger_repair_meeting_in(self.state.read(cx).library().root())
                            .filter(|_| !foreign)
                            .map(|id| {
                                let id = id.clone();
                                kit::text_action(
                                    "recording-show-folder",
                                    i18n::t(Key::ActivityActionShowFolder, cx),
                                    cx,
                                    move |view, _, cx| {
                                        crate::views::delete_meeting::show_meeting_folder(
                                            &view.state,
                                            &id,
                                            cx,
                                        );
                                    },
                                )
                            }),
                    )
                    .children(foreign.then(|| {
                        let name = entry
                            .title
                            .as_deref()
                            .or_else(|| self.data.as_ref()?.meeting.title.as_deref())
                            .filter(|name| !name.trim().is_empty())
                            .map(str::to_owned);
                        let target = entry.target.clone();
                        let warning = entry.interruption_warning();
                        let dismissal = entry.details_for_profile(self.state.read(cx).library());
                        button(
                            "recording-pending-dismiss-foreign",
                            crate::views::activity::CleanupDismissKind::Foreign
                                .label_in(i18n::locale(cx)),
                            self.busy.is_none(),
                            cx,
                            move |view, window, cx| {
                                view.dismiss_recording_retention(window, cx);
                                let entity = cx.weak_entity();
                                let args = foreign_args.clone();
                                crate::views::activity::confirm_cleanup_dismissal(
                                    (&target, name.as_deref(), None),
                                    crate::views::activity::CleanupDismissKind::Foreign,
                                    warning,
                                    dismissal.clone(),
                                    window,
                                    cx,
                                    move |window, cx| {
                                        let _ = entity.update(cx, |view, cx| {
                                            if view.on_current_meeting(cx) {
                                                view.retry_recording_cleanup(
                                                    args.clone(),
                                                    window,
                                                    cx,
                                                );
                                            }
                                        });
                                    },
                                );
                            },
                        )
                        .outline()
                        .small()
                    }))
                    .children((saved && !foreign).then(|| {
                        button(
                            "recording-pending-retry",
                            i18n::t(Key::CommonTryAgain, cx),
                            self.busy.is_none(),
                            cx,
                            move |view, window, cx| {
                                view.retry_recording_cleanup(args.clone(), window, cx);
                            },
                        )
                        .outline()
                        .small()
                    })),
            )
            .children(entry.recovery_items().enumerate().map(|(index, item)| {
                let name = item.path.file_name().unwrap_or_default().to_string_lossy();
                text_line(
                    format!("recording-pending-item-{index}"),
                    Role::Label,
                    format!("{name} — {}", i18n::t(recovery_reason(item.reason), cx)),
                )
                .text_role(TextRole::Body)
            }))
    }

    fn retry_recording_cleanup(
        &mut self,
        args: Vec<std::ffi::OsString>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if args.last().is_none_or(|arg| arg != "--from-other-profile") {
            self.stop_owned_playback(cx);
            self.samples.stop(&self.state, cx);
        }
        let cli = self.state.read(cx).cli().clone();
        self.run_write_then_maybe(
            EditTarget::Recording,
            Key::MeetingWaitCleanup,
            window,
            cx,
            move |_| Ok(cli.run_blocking(&args, ChildKind::Command)),
            |view, result, _, cx| {
                if matches!(result, Ok(Ok(_))) {
                    view.state
                        .update(cx, |state, cx| state.refresh_activity(cx));
                }
                Some(match result {
                    Ok(Ok(reply)) if reply["state"] == "confirm_recording" => {
                        if view.on_current_meeting(cx) {
                            view.state.update(cx, |state, cx| {
                                state.open_cleanup_retry_confirmation(&reply, cx)
                            });
                        }
                        return None;
                    }
                    Ok(Ok(reply))
                        if reply["pending"].is_object()
                            || reply["state"] == "deleted"
                            || reply["left_in_place"]
                                .as_array()
                                .is_some_and(|items| !items.is_empty()) =>
                    {
                        delete_recording_notice(&reply)
                    }
                    Ok(Ok(mut reply)) => {
                        let details = crate::views::activity::dismissal_details(&reply);
                        // Keep only the operands used for a non-pending cleanup reply.
                        if let Some(fields) = reply.as_object_mut() {
                            fields.retain(|key, _| {
                                matches!(
                                    key.as_str(),
                                    "state"
                                        | "target"
                                        | "message"
                                        | "consequence"
                                        | "storage_rule"
                                        | "waiting"
                                )
                            });
                        }
                        let done =
                            crate::views::activity::cleanup_feedback_in(&reply, i18n::locale(cx)).0
                                == StatusKind::Done;
                        Notice::Recording(RecordingResult::Cleanup {
                            reply,
                            details,
                            done,
                        })
                    }
                    Ok(Err(err)) if err.code == "cleanup_not_pending" => {
                        Notice::Failure(Key::MeetingFailureCleanup)
                    }
                    Ok(Err(err)) => Notice::FailedWithCause(None, MeetingCause::Command(err)),
                    Err(err) => Notice::FailedWithCause(None, MeetingCause::from_core(&err)),
                })
            },
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::ui::a11y_tree::draw_and_read;
    use crate::ui::kit::dialog_gate::{click, draw};
    use crate::views::meeting::lane_tests::focused;
    use crate::views::meeting::tests as fixture;
    use broscribe_core::config::{ProviderConfig, Retention};
    use broscribe_core::queue::{JobState, Queue};
    use broscribe_core::schema::{Source, Track};
    use broscribe_pipeline::reprocess::{
        ReprocessJobInput, ReprocessOptions, SpeechProfile, enqueue_reprocess_request,
        profile_named,
    };
    use gpui::{TestAppContext, VisualTestContext};

    fn pending_recording_view(
        cx: &mut TestAppContext,
        dir: &Path,
        other_profile: bool,
    ) -> (
        Entity<AppState>,
        broscribe_core::cleanup::PendingEntry,
        VisualTestContext,
    ) {
        use broscribe_core::cleanup::{Doubt, PendingItem, Target};

        cx.update(crate::ui::theme::init);
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir,
            fixture::fake_cli(dir),
        );
        let id = synthetic.meeting.clone();
        let mut meeting = lib.load_meeting(&id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        let audio = lib.meeting_dir(&id).unwrap().join("audio.m4a");
        std::fs::write(&audio, b"synthetic").unwrap();
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let entry = PendingEntry {
            target: Target::Recording(id.clone()),
            title: None,
            items: vec![PendingItem {
                path: audio,
                reason: Doubt::InUse,
            }],
            advice: "Try again when it finishes.".into(),
            at: broscribe_core::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: true,
            preview_only: false,
        };
        if other_profile {
            lib.with_cleanup_profile(&dir.join("other-profile"))
                .write(|tx| broscribe_core::cleanup::put_pending(tx, &entry))
                .unwrap();
        }
        app.update(cx, |state, cx| state.open_meeting(id, cx));
        let (_, window) = fixture::meeting_test_shell(
            cx,
            app.clone(),
            gpui::size(1440_u32.into(), 900_u32.into()),
        );
        (app, entry, VisualTestContext::from_window(window, cx))
    }

    #[gpui::test]
    fn r27_profiles_foreign_recording_controls(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (_, _, mut visual) = pending_recording_view(cx, dir.path(), true);
        click(&mut visual, "meeting-more", Role::Button);
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            let menu = tree.assert_menu("More meeting actions");
            assert!(!menu.iter().any(|label| label == "Delete recording"));
            assert!(!menu.iter().any(|label| label == "Keep this recording"));
        });
    }

    #[gpui::test]
    fn r31_foreign_recording_dismiss_requires_confirmation(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (state, _, mut visual) = pending_recording_view(cx, dir.path(), true);
        click(&mut visual, "meeting-recording-why", Role::Button);
        click(&mut visual, "recording-pending-copy", Role::Button);
        let details = visual
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap();
        assert!(
            details.starts_with(broscribe_core::cleanup::OTHER_PROFILE)
                && details.contains("Dismissing this request deletes nothing."),
            "{details}"
        );
        click(
            &mut visual,
            "recording-pending-dismiss-foreign",
            Role::Button,
        );
        assert!(visual.update(|window, cx| window.has_active_dialog(cx)));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        draw(&mut visual);
        assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));

        let locale = crate::i18n::Locale::FrFr;
        state.update(&mut visual, |state, cx| {
            let mut config = state.config().clone();
            config.app.language = broscribe_core::config::AppLanguage::Fixed(locale);
            state.set_config(config, cx);
        });
        visual.run_until_parked();
        fixture::reply(
            dir.path(),
            serde_json::json!({
                "state": "dismissed",
            }),
        );
        click(&mut visual, "meeting-recording-why", Role::Button);
        click(
            &mut visual,
            "recording-pending-dismiss-foreign",
            Role::Button,
        );
        click(&mut visual, "cleanup-dismiss-confirm", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert!(tree.all("delete-recording-confirm").is_empty());
            let expected = crate::views::activity::cleanup_feedback_in(
                &serde_json::json!({"state":"dismissed"}),
                locale,
            )
            .1;
            assert_eq!(tree.read(tree.find("meeting-retention-write")).1, expected);
        });
    }

    #[gpui::test]
    fn r25_why_is_read_only_for_another_profiles_request(cx: &mut TestAppContext) {
        use broscribe_core::cleanup;

        let dir = tempfile::tempdir().unwrap();
        let (_, _, mut visual) = pending_recording_view(cx, dir.path(), true);
        click(&mut visual, "meeting-recording-why", Role::Button);
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert!(tree.all("recording-pending-retry").is_empty());
            assert!(tree.all("popover-keep-recording").is_empty());
            assert!(tree.all("popover-delete-recording").is_empty());
            assert_eq!(
                tree.read(tree.find("recording-pending-copy")).1,
                "Copy details"
            );
            let why = tree.read(tree.find("meeting-recording-explanation")).1;
            assert!(why.starts_with(cleanup::OTHER_PROFILE), "{why}");
            assert!(
                why.contains("You can only dismiss this request here."),
                "{why}"
            );
            assert!(!why.contains("Try again"), "{why}");
            assert_eq!(
                tree.read(tree.find("meeting-recording-reason")).1,
                "Recording deletion needs attention"
            );
            assert!(why.contains("may still be in use"), "{why}");
            assert!(!why.to_ascii_lowercase().contains("waiting"), "{why}");
        });
    }

    #[gpui::test]
    fn r28_why_reopens_with_interruption_during_wait(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, mut entry, mut visual) = pending_recording_view(cx, dir.path(), false);
        app.update(&mut visual, |state, cx| {
            let mut config = state.config().clone();
            config.appearance.reading_size = broscribe_core::config::ReadingSize::Largest;
            state.set_config(config, cx);
        });
        kit::use_text_size(&mut visual, broscribe_core::config::ReadingSize::Largest);
        entry.untouched = false;
        app.read_with(&visual, |state, _| state.library().clone())
            .write(|tx| broscribe_core::cleanup::put_pending(tx, &entry))
            .unwrap();
        app.update(&mut visual, |state, cx| {
            state.library_changed(
                &crate::watch::Changes {
                    pending: true,
                    ..Default::default()
                },
                cx,
            );
        });
        visual.run_until_parked();
        click(&mut visual, "meeting-recording-why", Role::Button);
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            let reason = tree.read(tree.find("meeting-recording-reason")).1;
            assert_eq!(reason, "Recording deletion interrupted");
            let why = tree.read(tree.find("meeting-recording-explanation")).1;
            assert!(
                why.contains("Some items may already have been removed"),
                "{why}"
            );
            assert!(!why.to_ascii_lowercase().contains("waiting"), "{why}");
            assert_eq!(
                why.matches("Try again when it finishes").count(),
                1,
                "{why}"
            );
        });
    }

    #[gpui::test]
    fn r91_delete_recording_refused_while_queued_and_deletes_when_idle(cx: &mut TestAppContext) {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let id = &synthetic.meeting;
        let mut meeting = lib.load_meeting(id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        let audio = lib
            .meeting_dir(id)
            .unwrap()
            .join(&meeting.recording.as_ref().unwrap().path);
        std::fs::write(&audio, b"synthetic").unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| {
                tx.save_meeting(&meeting)?;
                queue.enqueue(
                    tx,
                    broscribe_core::queue::REPROCESS_KIND,
                    id.as_str(),
                    json!({ "meeting_id": id }),
                )
            })
            .unwrap();
        app.update(cx, |state, cx| state.open_meeting(id.clone(), cx));
        let (shell, window) =
            fixture::meeting_test_shell(cx, app, gpui::size(1440_u32.into(), 900_u32.into()));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let visual = &mut VisualTestContext::from_window(window, cx);
        visual.run_until_parked();

        // Queued job: Delete recording opens a Close-only refusal dialog and saves nothing.
        let blocked = "BroScribe is still using this recording. Delete it after the job finishes.";
        fixture::reply(
            dir.path(),
            json!({
                "verdict": "keep", "reason": "live_jobs", "recording_fence": "queued",
                "delete_blocked": blocked,
                "meeting_started_at": meeting.started_at,
            }),
        );
        view.update_in(visual, |view, window, cx| {
            view.offer_delete_recording(window, cx)
        });
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(tree.all("delete-recording-confirm").is_empty());
        assert!(tree.all("delete-recording-removes").is_empty());
        assert!(tree.all("confirmation-irreversible").is_empty());
        assert_eq!(tree.read(tree.find("delete-recording-blocked")).1, blocked);
        assert_eq!(tree.read(tree.find("delete-recording-cancel")).1, "Close");
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            let tree = visual.update(draw_and_read);
            assert_eq!(
                tree.read(tree.find("delete-recording-blocked")).1,
                i18n::t_in(locale, Key::MeetingRecordingBlockJob)
            );
            assert_eq!(
                tree.read(tree.find("delete-recording-cancel")).1,
                i18n::t_in(locale, Key::CommonClose)
            );
            assert!(tree.all("delete-recording-confirm").is_empty());
        }
        click(visual, "delete-recording-cancel", Role::Button);
        visual.run_until_parked();
        let calls = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert!(!calls.contains("--yes"), "{calls}");
        assert!(
            !lib.root()
                .join(broscribe_core::cleanup::PENDING_FILE)
                .exists()
        );
        assert!(audio.is_file());

        // Once the job finishes, Delete recording opens confirmation and deletes on confirm.
        lib.write(|tx| queue.set_state(tx, &job, JobState::Done, None))
            .unwrap();
        fixture::reply(
            dir.path(),
            json!({
                "verdict": "delete", "reason": "override", "recording_fence": "idle-fence",
                "recording_outcome": "removed",
                "meeting_title": meeting.title, "meeting_started_at": meeting.started_at,
            }),
        );
        view.update_in(visual, |view, window, cx| {
            view.offer_delete_recording(window, cx)
        });
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("delete-recording-removes")).1,
            "The recording will be permanently deleted."
        );
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("delete-recording-removes")).1,
            i18n::t_in(Locale::FrFr, Key::MeetingRecordingPermanent)
        );
        fixture::reply(dir.path(), json!({ "deleted": true }));
        click(visual, "delete-recording-confirm", Role::Button);
        visual.run_until_parked();
        let calls = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert!(
            calls
                .matches("--yes --expected-recording idle-fence")
                .count()
                == 1
                && calls.matches("--dry-run").count() == 2,
            "{calls}"
        );
    }

    #[gpui::test]
    fn r86_restored_folder_confirmation_uses_plan_not_cached_missing_view(cx: &mut TestAppContext) {
        use broscribe_core::lifecycle::{RECORD_MEETING_ID_FILE, journal_root};
        use broscribe_core::queue::{Queue, RECORD_FINAL_KIND};
        use broscribe_core::schema::Source;
        use broscribe_platform::fakes::FakeProcessProbe;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let id = &synthetic.meeting;
        let folder = lib.meeting_dir(id).unwrap();
        let mut meeting = lib.load_meeting(id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        let session = "r86-failed-final-save";
        let journal =
            journal_root(&app.read_with(cx, |s, _| s.paths().data_dir.clone())).join(session);
        meeting.source = Source::Recording;
        meeting.source_id = Some(format!("recording:{session}"));
        let audio = folder.join(&meeting.recording.as_ref().unwrap().path);
        std::fs::write(&audio, b"synthetic primary audio").unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| {
                tx.save_meeting(&meeting)?;
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    json!({"session_id": session, "journal_dir": journal}),
                )
            })
            .unwrap();
        let lease = queue
            .claim(&lib, &job, &FakeProcessProbe::new(100))
            .unwrap()
            .unwrap();
        std::fs::write(lease.job_dir().join(RECORD_MEETING_ID_FILE), id.as_str()).unwrap();
        lease
            .fail_terminal(&lib, "synthetic final save failure")
            .unwrap();
        lease.release(&lib).unwrap();

        let backup = dir.path().join("meeting-backup");
        std::fs::create_dir_all(&backup).unwrap();
        for entry in std::fs::read_dir(&folder).unwrap() {
            let entry = entry.unwrap();
            std::fs::copy(entry.path(), backup.join(entry.file_name())).unwrap();
        }
        std::fs::remove_file(&audio).unwrap();
        app.update(cx, |s, cx| {
            s.set_local_jobs_allowed(false, cx);
            s.open_meeting(id.clone(), cx);
        });
        let (shell, window) =
            fixture::meeting_test_shell(cx, app, gpui::size(1440_u32.into(), 900_u32.into()));
        let view = shell.read_with(cx, |s, _| s.meeting_view().unwrap().clone());
        let visual = &mut VisualTestContext::from_window(window, cx);
        visual.run_until_parked();
        assert!(view.read_with(visual, |v, _| {
            v.data.as_ref().unwrap().failed_missing_recording
        }));

        // Restore the folder on disk without refreshing the open view.
        std::fs::rename(&folder, dir.path().join("before-restore")).unwrap();
        std::fs::rename(&backup, &folder).unwrap();
        assert!(audio.is_file());

        let plan = |fence: &str, outcome: &str, changed: bool| {
            json!({
                "verdict": "delete", "reason": "override", "recording_fence": fence,
                "recording_outcome": outcome, "preview_changed": changed,
                "meeting_title": "Restored standup", "meeting_started_at": meeting.started_at,
            })
        };
        // First dialog: view still says missing, plan removes the restored primary.
        fixture::reply(dir.path(), plan("restored-fence", "removed", false));
        view.update_in(visual, |v, w, cx| v.offer_delete_recording(w, cx));
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("delete-recording-removes")).1,
            "The recording will be permanently deleted."
        );
        assert_eq!(
            tree.read(tree.find("delete-recording-title")).1,
            "Delete the recording of “Restored standup”?"
        );
        click(visual, "delete-recording-cancel", Role::Button);
        visual.run_until_parked();

        // Renewed dialog: first preview said missing, confirming gets preview_changed = removed.
        fixture::reply(dir.path(), plan("missing-fence", "already_absent", false));
        view.update_in(visual, |v, w, cx| v.offer_delete_recording(w, cx));
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(
            tree.read(tree.find("delete-recording-removes"))
                .1
                .contains("saved recording is missing")
        );
        fixture::reply(dir.path(), plan("renewed-restored-fence", "removed", true));
        click(visual, "delete-recording-confirm", Role::Button);
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("delete-recording-plan-changed")).1,
            "The deletion plan changed. Review it before confirming again."
        );
        assert_eq!(
            tree.read(tree.find("delete-recording-removes")).1,
            "The recording will be permanently deleted."
        );
        click(visual, "delete-recording-cancel", Role::Button);
        visual.run_until_parked();

        // Reverse: reloaded view sees the primary, yet an already_absent plan says missing.
        assert!(!view.read_with(visual, |v, _| {
            v.data.as_ref().unwrap().failed_missing_recording
        }));
        fixture::reply(dir.path(), plan("absent-fence", "already_absent", false));
        view.update_in(visual, |v, w, cx| v.offer_delete_recording(w, cx));
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(
            tree.read(tree.find("delete-recording-removes"))
                .1
                .contains("saved recording is missing")
        );
        click(visual, "delete-recording-cancel", Role::Button);
    }

    #[gpui::test]
    fn r86_kept_recording_with_failed_transcription_shows_close_only_refusal(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::ProcessingStatus;
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let id = &synthetic.meeting;
        let mut meeting = lib.load_meeting(id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        meeting.processing.status = ProcessingStatus::Failed;
        let rec = meeting.recording.as_mut().unwrap();
        rec.retention_override = Some(RetentionOverride::Keep);
        std::fs::write(lib.meeting_dir(id).unwrap().join(&rec.path), b"synthetic").unwrap();
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        app.update(cx, |s, cx| s.open_meeting(id.clone(), cx));
        let (shell, window) =
            fixture::meeting_test_shell(cx, app, gpui::size(1440_u32.into(), 900_u32.into()));
        let view = shell.read_with(cx, |s, _| s.meeting_view().unwrap().clone());
        let visual = &mut VisualTestContext::from_window(window, cx);
        visual.run_until_parked();

        let blocked = "Transcription failed for this recording, so it can’t be deleted now. Retry transcription, then delete it after it finishes.";
        fixture::reply(
            dir.path(),
            json!({
                "verdict": "keep", "reason": "not_processed", "transcription_failed": true,
                "recording_fence": "failed", "delete_blocked": blocked,
                "meeting_started_at": meeting.started_at,
            }),
        );
        view.update_in(visual, |v, w, cx| v.offer_delete_recording(w, cx));
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(tree.all("delete-recording-confirm").is_empty());
        assert!(tree.all("delete-recording-removes").is_empty());
        assert!(tree.all("confirmation-irreversible").is_empty());
        assert_eq!(tree.read(tree.find("delete-recording-blocked")).1, blocked);
        assert_eq!(tree.read(tree.find("delete-recording-cancel")).1, "Close");
        click(visual, "delete-recording-cancel", Role::Button);
        assert!(
            !std::fs::read_to_string(dir.path().join("args.log"))
                .unwrap()
                .contains("--yes")
        );
        assert!(
            !lib.root()
                .join(broscribe_core::cleanup::PENDING_FILE)
                .exists()
        );
    }

    #[gpui::test]
    fn r87_held_job_cannot_inspect_shows_close_only_refusal(cx: &mut TestAppContext) {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let id = &synthetic.meeting;
        let mut meeting = lib.load_meeting(id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        let rec = meeting.recording.as_mut().unwrap();
        rec.retention_override = Some(RetentionOverride::Keep);
        std::fs::write(lib.meeting_dir(id).unwrap().join(&rec.path), b"synthetic").unwrap();
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        app.update(cx, |s, cx| s.open_meeting(id.clone(), cx));
        let (shell, window) =
            fixture::meeting_test_shell(cx, app, gpui::size(1440_u32.into(), 900_u32.into()));
        let view = shell.read_with(cx, |s, _| s.meeting_view().unwrap().clone());
        let visual = &mut VisualTestContext::from_window(window, cx);
        visual.run_until_parked();

        let blocked = "BroScribe is briefly using this recording’s job folder. Try Delete recording again shortly.";
        let reply = json!({
            "verdict": "cannot_inspect", "reason": "cleanup_pending",
            "recording_fence": "held", "delete_blocked": blocked,
            "moved_original": true, "meeting_started_at": meeting.started_at,
        });
        assert!(plan_has_dialog(&reply));
        assert!(!plan_has_dialog(&json!({
            "verdict": "cannot_inspect", "reason": "cleanup_pending",
            "recording_fence": "damaged-ledger",
        })));
        fixture::reply(dir.path(), reply);
        view.update_in(visual, |v, w, cx| v.offer_delete_recording(w, cx));
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(tree.all("delete-recording-confirm").is_empty());
        assert!(tree.all("delete-recording-removes").is_empty());
        assert!(tree.all("delete-recording-only-copy").is_empty());
        assert_eq!(tree.read(tree.find("delete-recording-blocked")).1, blocked);
        assert_eq!(tree.read(tree.find("delete-recording-cancel")).1, "Close");
        click(visual, "delete-recording-cancel", Role::Button);
        assert!(
            !std::fs::read_to_string(dir.path().join("args.log"))
                .unwrap()
                .contains("--yes")
        );
    }

    #[gpui::test]
    fn r28_why_retry_notice_preserves_reason_and_advice(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::Doubt;

        let dir = tempfile::tempdir().unwrap();
        let (_, mut entry, _) = pending_recording_view(cx, dir.path(), false);
        entry.items[0].reason = Doubt::Unreadable;
        entry.advice = broscribe_core::cleanup::ADVICE.into();
        let reply = serde_json::json!({"state": "pending", "pending": entry});
        let Notice::Recording(receipt @ RecordingResult::Pending { .. }) =
            delete_recording_notice(&reply)
        else {
            panic!("expected a pending removal");
        };
        let words = receipt.text_in(Locale::EnUs);
        assert!(words.contains("couldn't be read"), "{words}");
        assert!(words.contains(&entry.advice), "{words}");

        for locale in [Locale::PtBr, Locale::FrFr] {
            let translated = receipt.text_in(locale);
            assert!(translated.starts_with(i18n::t_in(locale, Key::MeetingFailureNothingDeleted)));
            assert!(!translated.contains("couldn't be read"));
            assert!(!translated.contains(&entry.advice));
        }
        entry.untouched = false;
        entry.items[0].reason = Doubt::InUse;
        entry.advice = "Try again when it finishes.".into();
        let reply = serde_json::json!({"state": "pending", "pending": entry});
        let Notice::Recording(receipt @ RecordingResult::Pending { .. }) =
            delete_recording_notice(&reply)
        else {
            panic!("expected a pending recording deletion");
        };
        let words = receipt.text_in(Locale::EnUs);
        assert!(
            words.contains("The recording isn’t fully deleted"),
            "{words}"
        );
        assert!(words.contains(&entry.advice), "{words}");
        assert!(!words.to_ascii_lowercase().contains("waiting"), "{words}");
    }

    #[gpui::test]
    fn r58_open_why_follows_the_pending_file_and_protects_unverified_audio(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::cleanup;

        let dir = tempfile::tempdir().unwrap();
        let (app, mut entry, mut visual) = pending_recording_view(cx, dir.path(), false);
        click(&mut visual, "meeting-recording-why", Role::Button);
        let changed = |visual: &mut VisualTestContext| {
            app.update(visual, |state, cx| {
                state.library_changed(
                    &crate::watch::Changes {
                        pending: true,
                        ..Default::default()
                    },
                    cx,
                );
            });
            visual.run_until_parked();
        };
        let lib = app.read_with(&visual, |state, _| state.library().clone());
        for (reason, summary) in [
            (cleanup::Doubt::InUse, "1 item may still be in use."),
            (
                cleanup::Doubt::RecordingInUse,
                "1 item belongs to an unsaved recording.",
            ),
        ] {
            entry.items[0].reason = reason;
            lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
            changed(&mut visual);
            visual.update(|window, cx| {
                let tree = draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("meeting-recording-retention-label")).1,
                    "Recording · Recording deletion needs attention"
                );
                assert_eq!(
                    tree.read(tree.find("meeting-recording-reason")).1,
                    "Recording deletion needs attention"
                );
                let why = tree.read(tree.find("meeting-recording-explanation")).1;
                assert!(why.contains(summary), "{why}");
                assert!(!why.to_ascii_lowercase().contains("waiting"), "{why}");
                assert!(!tree.all("recording-pending-retry").is_empty());
            });
        }
        fixture::reply(
            dir.path(),
            serde_json::json!({
                "state": "in_use",
                "message": "Still in use. Try again when it finishes."
            }),
        );
        click(&mut visual, "recording-pending-retry", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("popover-retention-write")),
                ("Alert", "Still in use. Try again when it finishes.")
            );
        });

        let cleanup::Target::Recording(id) = &entry.target else {
            unreachable!()
        };
        let data_dir = app.read_with(&visual, |state, _| state.paths().data_dir.clone());
        ops::set_recording_keep(&lib, &data_dir, id, true, None).unwrap();
        changed(&mut visual);
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("meeting-recording-retention-label")).1,
                "Recording · Kept whatever Storage settings say"
            );
            assert_eq!(
                tree.read(tree.find("meeting-recording-reason")).1,
                "Kept whatever Storage settings say"
            );
            assert!(tree.all("recording-pending-retry").is_empty());
            assert!(tree.all("popover-retention-write").is_empty());
        });
        entry.items[0].reason = cleanup::Doubt::RestoreLedger;
        entry.items[0].path = broscribe_core::ledger::Store::library(lib.root())
            .file(&broscribe_core::ledger::Owner::Meeting(id.clone()));
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        changed(&mut visual);
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("recording-show-folder")),
                ("Button", "Show folder")
            );
            let words = tree.read(tree.find("meeting-recording-explanation")).1;
            assert!(
                words.contains(cleanup::LEGACY_RECORDING_LEDGER_ADVICE),
                "{words}"
            );
            assert!(
                !words.contains("Deleting the whole meeting folder"),
                "{words}"
            );
            assert!(!words.contains("Remove leftovers"), "{words}");
        });
    }

    #[gpui::test]
    fn r27_recording_preview_retry_survives_reload(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Target};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let id = &synthetic.meeting;
        let mut meeting = lib.load_meeting(id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        let audio = lib.meeting_dir(id).unwrap().join("audio.m4a");
        std::fs::write(&audio, b"synthetic").unwrap();
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        app.update(cx, |state, cx| state.open_meeting(id.clone(), cx));
        let profile = app.read_with(cx, |state, _| {
            broscribe_core::lifecycle::journal_root(&state.paths().data_dir.canonicalize().unwrap())
        });
        let (shell, window) = fixture::meeting_test_shell(
            cx,
            app.clone(),
            gpui::size(1440_u32.into(), 900_u32.into()),
        );
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let visual = &mut VisualTestContext::from_window(window, cx);
        let pending = json!({
            "target": Target::Recording(id.clone()),
            "items": [{"path": lib.root().join(".queue/j-synthetic"), "reason": "unreadable"}],
            "advice": cleanup::ADVICE,
            "at": broscribe_core::schema::now(),
            "profile": profile,
            "untouched": true,
            "preview_only": true,
        });
        fixture::reply(
            dir.path(),
            json!({"verdict": "cannot_inspect", "reason": "cleanup_pending", "pending": pending}),
        );
        // Emulate the CLI recording the refusal as it returns the first plan.
        std::fs::write(
            lib.root().join(cleanup::PENDING_FILE),
            json!([pending]).to_string(),
        )
        .unwrap();
        view.update_in(visual, |view, window, cx| {
            view.offer_delete_recording(window, cx)
        });
        visual.run_until_parked();

        // Load it off disk as a normal meeting refresh would before Try again.
        let reload = |visual: &mut VisualTestContext| {
            view.update_in(visual, |view, window, cx| view.reload(window, cx));
            visual.run_until_parked();
        };
        let assert_cleanup_commands = |retries| {
            let args = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
            let commands: Vec<_> = args
                .lines()
                .filter_map(|line| line.split_once(" --json ").map(|(_, command)| command))
                .filter(|command| {
                    command.starts_with("retention delete-now")
                        || command.starts_with("cleanup retry")
                })
                .collect();
            let entry: PendingEntry = serde_json::from_value(pending.clone()).unwrap();
            let mut expected = vec![format!(
                "retention delete-now {id} --dry-run --record-refusal"
            )];
            expected.extend(std::iter::repeat_n(entry.retry_args().join(" "), retries));
            assert_eq!(commands, expected);
        };
        reload(visual);
        fixture::reply(dir.path(), json!({"state": "pending", "pending": pending}));
        click(visual, "recording-pending-retry", Role::Button);
        assert_cleanup_commands(1);
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("recording-pending-retry")).1,
            "Try again"
        );
        assert!(tree.all("delete-recording-title").is_empty());

        reload(visual);
        let plan = json!({
            "verdict": "delete", "reason": "override", "recording_fence": "synthetic-fence",
            "meeting_title": meeting.title, "meeting_started_at": meeting.started_at,
        });
        let confirmation = json!({
            "state": "confirm_recording",
            "target": format!("recording:{id}"),
            "recording_preview": plan,
        });
        fixture::reply(dir.path(), confirmation.clone());
        click(visual, "recording-pending-retry", Role::Button);
        assert_cleanup_commands(2);
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("delete-recording-title")).1,
            "Delete the recording of “Synthetic sync”?"
        );
        assert!(focused(visual, "delete-recording-cancel"));
        assert!(audio.is_file());

        click(visual, "delete-recording-cancel", Role::Button);
        visual.run_until_parked();
        app.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        fixture::reply(dir.path(), confirmation);
        draw(visual);
        let activity_trigger = visual.debug_bounds("nav-activity").unwrap();
        visual.simulate_click(activity_trigger.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        click(visual, "job-try-again", Role::Button);
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("delete-recording-title")).1,
            "Delete the recording of “Synthetic sync”?"
        );
        click(visual, "delete-recording-cancel", Role::Button);
        click(visual, "meeting-recording-why", Role::Button);
        let entry: PendingEntry = serde_json::from_value(pending).unwrap();
        let foreign = lib
            .clone()
            .with_cleanup_profile(&dir.path().join("foreign"));
        foreign
            .write(|tx| cleanup::dismiss_foreign(tx, &entry))
            .unwrap();
        fixture::reply(
            dir.path(),
            json!({"error": {"code": "cleanup_not_pending"}}),
        );
        // The open popover still has the old request until the reply reloads it.
        click(visual, "recording-pending-retry", Role::Button);
        assert!(
            cleanup::pending_entry(lib.root(), &entry.target)
                .unwrap()
                .is_none()
        );
        let tree = visual.update(draw_and_read);
        assert!(tree.all("recording-pending-retry").is_empty());
        assert!(tree.all("delete-recording-title").is_empty());
        assert!(!tree.all("popover-delete-recording").is_empty());
        assert!(audio.is_file());
    }

    #[gpui::test]
    fn r23_recording_why_shows_pending_recovery_once(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state(cx, dir.path());
        let id = &synthetic.meeting;
        let mut meeting = lib.load_meeting(id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        let audio = lib.meeting_dir(id).unwrap().join("audio.m4a");
        std::fs::write(&audio, b"synthetic").unwrap();
        let pending = PendingEntry {
            target: Target::Recording(id.clone()),
            title: None,
            items: vec![PendingItem {
                path: audio,
                reason: Doubt::OwnerUnknown,
            }],
            advice: cleanup::ADVICE.into(),
            at: broscribe_core::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: false,
            preview_only: false,
        };
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        let owned = app.read_with(cx, |state, _| state.library().clone());
        let pending = owned
            .write(|tx| cleanup::put_pending(tx, &pending))
            .unwrap();
        app.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.appearance.reading_size = broscribe_core::config::ReadingSize::Largest;
            state.set_config(config, cx);
            state.open_meeting(id.clone(), cx);
        });
        let (shell, window) =
            fixture::meeting_test_shell(cx, app, gpui::size(1440_u32.into(), 900_u32.into()));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let visual = &mut VisualTestContext::from_window(window, cx);
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        view.update_in(visual, |view, _, cx| {
            view.edit_status.insert(
                EditTarget::Recording,
                delete_recording_notice(&serde_json::json!({
                    "pending_summary": pending.summary(),
                    "pending": pending,
                })),
            );
            cx.notify();
        });
        click(visual, "meeting-recording-why", Role::Button);
        let (_, spoken) = crate::ui::spoken_log::while_building(|| {
            visual.update(|window, cx| window.draw(cx).clear(cx));
        });
        let occurrences: usize = spoken
            .iter()
            .filter(|(id, _, _)| {
                matches!(
                    id.as_str(),
                    "meeting-recording-explanation" | "popover-retention-write"
                )
            })
            .map(|(_, _, words)| words.matches(cleanup::ADVICE).count())
            .sum();
        assert_eq!(occurrences, 1, "{spoken:?}");
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("recording-pending-copy")).1,
                "Copy details"
            );
            assert_eq!(
                tree.read(tree.find("recording-pending-retry")).1,
                "Try again"
            );
            assert!(
                tree.read(tree.find("recording-pending-item-0"))
                    .1
                    .contains("audio.m4a")
            );
        });
        for locale in [Locale::PtBr, Locale::FrFr] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            let tree = visual.update(draw_and_read);
            let line = tree.read(tree.find("recording-pending-item-0")).1;
            assert_eq!(
                line,
                format!(
                    "audio.m4a — {}",
                    i18n::t_in(locale, Key::MeetingRecoveryOwner)
                )
            );
        }
        click(visual, "recording-pending-copy", Role::Button);
        assert_eq!(
            visual.read_from_clipboard().and_then(|item| item.text()),
            Some(pending.details()),
        );
    }

    #[gpui::test]
    fn keep_recording_menu_explains_missing_audio_after_failed_final_save(cx: &mut TestAppContext) {
        use broscribe_core::lifecycle::{RECORD_MEETING_ID_FILE, journal_root};
        use broscribe_core::queue::RECORD_FINAL_KIND;
        use broscribe_platform::fakes::FakeProcessProbe;

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let (app, _, synthetic) = crate::views::person_picker::fixtures::state(cx, dir.path());
        let (lib, journals) = app.read_with(cx, |state, _| {
            (
                state.library().clone(),
                journal_root(&state.paths().data_dir),
            )
        });
        let id = synthetic.meeting.clone();
        let session = "failed-final-save";
        let journal = journals.join(session);
        let mut meeting = lib.load_meeting(&id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        meeting.source = Source::Recording;
        meeting.source_id = Some(format!("recording:{session}"));
        meeting.processing.status = ProcessingStatus::Done;
        let queue = Queue::open(lib.root()).unwrap();
        let job = lib
            .write(|tx| {
                tx.save_meeting(&meeting)?;
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({ "session_id": session, "journal_dir": journal }),
                )
            })
            .unwrap();
        let lease = queue
            .claim(&lib, &job, &FakeProcessProbe::new(100))
            .unwrap()
            .unwrap();
        std::fs::write(lease.job_dir().join(RECORD_MEETING_ID_FILE), id.as_str()).unwrap();
        lease
            .fail_terminal(&lib, "synthetic final save failure")
            .unwrap();
        lease.release(&lib).unwrap();

        app.update(cx, |state, cx| state.open_meeting(id, cx));
        let (_, window) =
            fixture::meeting_test_shell(cx, app, gpui::size(1440_u32.into(), 900_u32.into()));
        let mut visual = VisualTestContext::from_window(window, cx);
        click(&mut visual, "meeting-more", Role::Button);
        visual.update(|window, cx| {
            let tree = draw_and_read(window, cx);
            assert!(
                tree.assert_menu("More meeting actions")
                    .iter()
                    .any(|label| label == "Delete recording")
            );
            let keep = tree
                .nodes
                .iter()
                .find(|node| node.role == "MenuItem" && node.name == "Keep this recording")
                .unwrap();
            assert_eq!(
                keep.description,
                "The saved recording is missing. Delete recording can remove leftover capture files and keep the transcript."
            );
        });
    }

    #[gpui::test]
    fn recording_keep_menu_and_popover_round_trip_with_undo_and_retention(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        use broscribe_pipeline::retention::{RetentionOptions, apply};
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, synthetic) = crate::views::person_picker::fixtures::state(cx, dir.path());
        let id = &synthetic.meeting;
        let data_dir = app.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (config, ()) = Config::update(&data_dir, |current| {
            current.retention = Retention::DeleteAfterDays { days: 1 };
            Ok(())
        })
        .unwrap();
        app.update(cx, |state, cx| {
            state.set_config(config.clone(), cx);
            state.open_meeting(id.clone(), cx);
        });
        let (shell, window) = fixture::meeting_test_shell(
            cx,
            app.clone(),
            gpui::size(1440_u32.into(), 900_u32.into()),
        );
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let visual = &mut VisualTestContext::from_window(window, cx);
        let draw = |visual: &mut VisualTestContext| visual.update(draw_and_read);
        click(visual, "meeting-more", Role::Button);
        let menu = draw(visual);
        assert!(
            menu.assert_menu("More meeting actions")
                .iter()
                .any(|label| label == "Keep this recording")
        );
        assert!(menu.nodes.iter().any(|node| {
            node.description == "There is no recording to keep or delete."
                || node
                    .name
                    .contains("There is no recording to keep or delete.")
        }));
        let retention_command = menu
            .nodes
            .iter()
            .find(|node| node.name == "When the recording is deleted")
            .unwrap()
            .element_id
            .as_deref()
            .unwrap();
        click(visual, retention_command, Role::MenuItem);
        let button_bounds = |visual: &mut VisualTestContext, id: &str| {
            visual.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.role() == Some(Role::Button)
                            && node
                                .path()
                                .last()
                                .is_some_and(|part| part.to_string() == id)
                    })
                    .unwrap()
                    .bounds()
            })
        };
        let more = button_bounds(visual, "meeting-more");
        let panel = visual.debug_bounds("kit-popover-panel").unwrap();
        assert!(panel.top() >= more.bottom(), "{panel:?} {more:?}");
        assert!(
            panel.top() < button_bounds(visual, "meeting-recording-why").top(),
            "{panel:?} {more:?}",
        );
        assert!((panel.right() - more.right()).abs() <= 1_u32.into());

        visual.simulate_keystrokes("escape");
        assert!(visual.update(|window, cx| view.read(cx).delete_focus.is_focused(window)));
        click(visual, "meeting-recording-why", Role::Button);
        let disabled = draw(visual);
        assert_eq!(
            disabled
                .assert_button_label("popover-keep-recording", "Keep this recording")
                .description,
            "There is no recording to keep or delete."
        );
        visual.simulate_keystrokes("escape");
        view.update_in(visual, |view, window, cx| {
            assert!(!view.recording_retention.is_open(cx));
            assert!(view.recording_retention_focus.is_focused(window));
        });

        let mut meeting = lib.load_meeting(id).unwrap();
        fixture::with_recording(&mut meeting, &synthetic);
        meeting.processing.status = ProcessingStatus::Done;
        let audio = lib.meeting_dir(id).unwrap().join("audio.m4a");
        std::fs::write(&audio, b"synthetic").unwrap();
        lib.write(|tx| tx.save_meeting(&meeting)).unwrap();
        // As the import that places it lists it.
        broscribe_core::ledger::Store::library(lib.root())
            .record(
                &broscribe_core::ledger::Owner::Meeting(id.clone()),
                &audio,
                broscribe_core::ledger::Kind::Recording,
            )
            .unwrap();
        visual.update(|window, cx| view.update(cx, |view, cx| view.reload(window, cx)));
        visual.run_until_parked();

        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            fixture::shell_text_size(&app, visual, size);
            view.update_in(visual, |view, window, cx| {
                assert!(!view.recording_retention.is_open(cx));
                view.show_recording_retention(window, cx);
            });
            let tree = draw(visual);
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.name.contains("audio.m4a"))
            );
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.name.contains("within about 6 hours"))
            );
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.role == "Dialog" && node.name == "The recording")
            );
            kit::assert_tab_region(
                visual,
                "The recording",
                "meeting-recording-retention-panel",
                &[
                    "Close",
                    "Keep this recording",
                    "Delete recording",
                    "Storage settings",
                ],
            );
            visual.simulate_keystrokes("escape");
            view.update_in(visual, |view, window, cx| {
                assert!(!view.recording_retention.is_open(cx));
                assert!(view.recording_retention_focus.is_focused(window));
            });
            click(visual, "meeting-more", Role::Button);
            let menu = draw(visual);
            let retention_command = menu
                .nodes
                .iter()
                .find(|node| node.name == "When the recording is deleted")
                .unwrap()
                .element_id
                .as_deref()
                .unwrap();
            click(visual, retention_command, Role::MenuItem);
            let more = button_bounds(visual, "meeting-more");
            let panel = visual.debug_bounds("kit-popover-panel").unwrap();
            let aligned = (panel.right() - more.right()).abs() <= 1_u32.into();
            let beside = panel.top() >= more.bottom() || panel.bottom() <= more.top();
            let viewport = visual.update(|window, _| window.viewport_size());
            let sheet = size == ReadingSize::Largest
                && panel.center().x == viewport.width / 2.
                && panel.bottom() > viewport.height - 16_u32.into();
            assert!((aligned && beside) || sheet, "{panel:?} {more:?}");
            kit::assert_tab_region(
                visual,
                "The recording",
                "more-recording-retention-panel",
                &[
                    "Close",
                    "Keep this recording",
                    "Delete recording",
                    "Storage settings",
                ],
            );
            visual.simulate_keystrokes("escape");
            assert!(visual.update(|window, cx| view.read(cx).delete_focus.is_focused(window)));
        }
        fixture::shell_text_size(&app, visual, ReadingSize::Standard);
        click(visual, "meeting-more", Role::Button);
        assert!(
            draw(visual)
                .assert_menu("More meeting actions")
                .iter()
                .any(|label| label == "Keep this recording")
        );
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            window.activate_window();
            crate::menu::install_app_menu(Some(&app), |_, _| {}, cx);
        });
        draw(visual);
        visual.run_until_parked();
        let native_action = |visual: &mut VisualTestContext, menu_name: &str, title: &str| {
            visual.run_until_parked();
            visual.update(|_, cx| {
                cx.get_menus()
                    .unwrap()
                    .into_iter()
                    .find(|menu| menu.name.as_ref() == menu_name)
                    .unwrap()
                    .items
                    .into_iter()
                    .find_map(|item| match item {
                        gpui::OwnedMenuItem::Action {
                            name,
                            action,
                            disabled: false,
                            ..
                        } if name.eq_ignore_ascii_case(title) => Some(action),
                        _ => None,
                    })
                    .unwrap_or_else(|| panic!("missing native {menu_name} action {title}"))
            })
        };
        let stale_keep = native_action(visual, "Meeting", "Keep This Recording");
        click(visual, "meeting-recording-why", Role::Button);
        click(visual, "popover-keep-recording", Role::Button);
        assert_eq!(
            view.read_with(visual, |view, cx| view
                .menu_state(cx)
                .unwrap()
                .undo
                .map(|step| step.kind)),
            Some(MeetingEditKind::KeepRecording)
        );
        assert!(
            draw(visual)
                .nodes
                .iter()
                .any(|node| node.name == "Undo Keep Recording")
        );
        // A Keep command from an older menu must never undo the Keep choice.
        visual.update(|window, cx| window.dispatch_action(stale_keep, cx));
        visual.run_until_parked();
        assert_eq!(view.read_with(visual, |view, _| view.undo_edits.len()), 1);
        assert!(view.read_with(visual, |view, _| {
            recording_retention_explanation(
                Locale::EnUs,
                view.data.as_ref().unwrap(),
                &config,
                false,
            )
            .starts_with("This recording is kept.")
        }));
        let opts = RetentionOptions {
            meetings: Some(vec![id.clone()]),
            now: Some(meeting.started_at + chrono::TimeDelta::days(2)),
            ..Default::default()
        };
        let process = broscribe_platform::fakes::FakeProcessProbe::new(42);
        assert!(
            apply(&lib, &config, &process, &opts)
                .unwrap()
                .deleted
                .is_empty()
        );
        assert!(audio.exists());

        // Change only the persisted policy, leaving the view on Keep forever.
        let (cached, ()) = Config::update(&data_dir, |current| {
            current.retention = Retention::KeepForever;
            Ok(())
        })
        .unwrap();
        app.update(visual, |state, cx| state.set_config(cached, cx));
        Config::update(&data_dir, |current| {
            current.retention = config.retention;
            Ok(())
        })
        .unwrap();
        click(visual, "popover-keep-recording", Role::Button);
        let tree = draw(visual);
        assert!(
            tree.nodes
                .iter()
                .any(|node| { node.name.contains("within about 6 hours") && node.role == "Label" })
        );
        assert!(view.read_with(visual, |view, _| is_kept(view.data.as_ref().unwrap())));
        visual.simulate_keystrokes("escape");
        assert!(
            visual.update(|window, cx| view.read(cx).recording_retention_focus.is_focused(window))
        );
        assert!(view.read_with(visual, |view, _| is_kept(view.data.as_ref().unwrap())));
        let assert_cancel_keeps_audio = |visual: &mut VisualTestContext| {
            draw(visual).assert_button_label("stop-keeping-confirm", "Stop keeping");
            assert!(focused(visual, "stop-keeping-cancel"));
            assert_eq!(
                lib.load_meeting(id)
                    .unwrap()
                    .recording
                    .unwrap()
                    .retention_override,
                Some(RetentionOverride::Keep),
            );
            visual.simulate_keystrokes("escape");
            assert_eq!(
                view.read_with(visual, |view, cx| view
                    .menu_state(cx)
                    .unwrap()
                    .undo
                    .map(|step| step.kind)),
                Some(MeetingEditKind::KeepRecording)
            );
        };

        click(visual, "recording-keep-undo", Role::Button);
        assert_cancel_keeps_audio(visual);
        for (menu, title) in [
            ("Edit", "Undo Keep Recording"),
            ("Meeting", "Stop Keeping This Recording"),
        ] {
            let action = native_action(visual, menu, title);
            visual.update(|window, cx| window.dispatch_action(action, cx));
            visual.run_until_parked();
            assert_cancel_keeps_audio(visual);
        }

        view.update_in(visual, |view, window, cx| {
            view.about_expansion.open(about::Section::Details);
            view.focus_about(about::Section::Details, window, cx);
        });
        visual.run_until_parked();
        click(visual, "details-keep-recording", Role::Button);
        assert_cancel_keeps_audio(visual);

        // A Done job can still hold audio by lease. The More action presents
        // the current consequence, and confirmation checks it again.
        let queue = Queue::open(lib.root()).unwrap();
        let recording = lib.load_meeting(id).unwrap().recording.unwrap();
        let work = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    PLAYBACK_KIND,
                    &playback_cache_key(id, &recording.sha256),
                    serde_json::json!({ "meeting_id": id }),
                )
            })
            .unwrap();
        let lease = queue
            .claim(&lib, &work, &*NativePlatform::process_probe())
            .unwrap()
            .unwrap();
        lease.commit(&lib, JobState::Done, |_, _| Ok(())).unwrap();
        click(visual, "meeting-more", Role::Button);
        let menu = draw(visual);
        let stop = menu
            .nodes
            .iter()
            .find(|node| node.role == "MenuItem" && node.name == "Stop keeping this recording")
            .unwrap()
            .element_id
            .as_deref()
            .unwrap();
        click(visual, stop, Role::MenuItem);
        let tree = draw(visual);
        let effect = &tree.nodes[tree.find("stop-keeping-effect")].name;
        assert!(effect.contains("Background work must finish"), "{effect}");
        assert!(effect.contains("Once it’s eligible"), "{effect}");
        assert!(effect.contains("within about 6 hours"), "{effect}");
        lease.release(&lib).unwrap();
        // R20A-6: approving "once background work finishes" covers the work
        // ending while the confirmation was open (or ending between the
        // check and the save): no second confirmation, Keep is cleared.
        click(visual, "stop-keeping-confirm", Role::Button);
        let tree = draw(visual);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|node| node.element_id.as_deref() == Some("stop-keeping-effect")),
            "no second confirmation"
        );
        assert!(
            lib.load_meeting(id)
                .unwrap()
                .recording
                .unwrap()
                .retention_override
                .is_none()
        );
        // Undo puts Keep back for the rest of the round trip.
        click(visual, "recording-keep-undo", Role::Button);
        assert_eq!(
            lib.load_meeting(id)
                .unwrap()
                .recording
                .unwrap()
                .retention_override,
            Some(RetentionOverride::Keep)
        );

        click(visual, "meeting-recording-why", Role::Button);
        click(visual, "popover-keep-recording", Role::Button);
        click(visual, "stop-keeping-confirm", Role::Button);
        assert_eq!(
            view.read_with(visual, |view, cx| view
                .menu_state(cx)
                .unwrap()
                .undo
                .map(|step| step.kind)),
            Some(MeetingEditKind::StopKeeping)
        );
        assert!(audio.exists());
        click(visual, "recording-keep-undo", Role::Button);
        assert_eq!(
            view.read_with(visual, |view, cx| view
                .menu_state(cx)
                .unwrap()
                .redo
                .map(|step| step.kind)),
            Some(MeetingEditKind::StopKeeping)
        );
        assert!(
            lib.load_meeting(id)
                .unwrap()
                .recording
                .unwrap()
                .delete_after
                .is_none()
        );
        let redo = native_action(visual, "Edit", "Redo Stop Keeping");
        visual.update(|window, cx| window.dispatch_action(redo, cx));
        visual.run_until_parked();
        draw(visual).assert_button_label("stop-keeping-confirm", "Stop keeping");
        assert_eq!(
            lib.load_meeting(id)
                .unwrap()
                .recording
                .unwrap()
                .retention_override,
            Some(RetentionOverride::Keep),
        );
        visual.simulate_keystrokes("escape");
        assert_eq!(
            view.read_with(visual, |view, cx| view
                .menu_state(cx)
                .unwrap()
                .redo
                .map(|step| step.kind)),
            Some(MeetingEditKind::StopKeeping)
        );
        visual.update(|window, cx| view.update(cx, |view, cx| view.replay_edit(true, window, cx)));
        visual.run_until_parked();
        click(visual, "stop-keeping-confirm", Role::Button);
        let recording = lib.load_meeting(id).unwrap().recording.unwrap();
        assert!(recording.retention_override.is_none());
        assert_eq!(
            recording.delete_after,
            Some(meeting.started_at + chrono::TimeDelta::days(1))
        );
        assert_eq!(
            apply(&lib, &config, &process, &opts).unwrap().deleted.len(),
            1
        );
        assert!(!audio.exists());
    }

    /// R20B-3 / R20C-1: the answer says "deleted" only when nothing is
    /// left; a playable copy left behind is never reported as deleted.
    #[test]
    fn r27_confirmed_recording_pending_uses_pending_status() {
        let reply = serde_json::json!({
            "deleted": false,
            "pending": { "untouched": true, "advice": "Try again when it finishes." },
            "pending_summary": "1 item may still be in use.",
        });
        assert!(matches!(
            delete_recording_notice(&reply),
            Notice::Recording(receipt @ RecordingResult::Pending {..})
                if receipt.text_in(Locale::EnUs) == "Nothing was deleted. 1 item may still be in use. Try again when it finishes."
        ));
    }

    #[test]
    fn r74_interrupted_deletion_reports_available_recording() {
        let reply = serde_json::json!({
            "deleted": false,
            "recording_state": "available",
            "recording_present": true,
            "interruption": { "reason": "pending_write_failed", "untouched_targets": [] }
        });
        assert!(matches!(
            delete_recording_notice(&reply),
            Notice::Recording(receipt @ RecordingResult::Interrupted {..}) if receipt.text_in(Locale::EnUs) == "The recording is still present. Deletion stopped because BroScribe couldn’t save a removal request. Try Delete recording again."
        ));
    }

    #[test]
    fn r23_delete_recording_never_says_deleted_while_a_copy_remains() {
        let pending = serde_json::json!({
            "deleted": false,
            "files_removed": 1,
            "retention_override": "delete_now",
            "pending_summary": "1 item couldn't be removed; 1 wasn't removed yet.",
            "pending": {
                "advice": broscribe_core::cleanup::ADVICE,
                "items": [{ "path": "/cache/playback/x.wav", "reason": "not_removed" }],
            },
        });
        let Notice::Recording(receipt @ RecordingResult::Pending { .. }) =
            delete_recording_notice(&pending)
        else {
            panic!("pending is no success");
        };
        let words = receipt.text_in(Locale::EnUs);
        assert!(
            words.starts_with("The recording isn’t fully deleted."),
            "{words}"
        );
        assert!(words.contains("couldn't be removed"), "{words}");
        assert!(!words.contains("/cache"), "{words}");
        let mut no_files = pending;
        no_files["files_removed"] = 0.into();
        assert!(matches!(
            delete_recording_notice(&no_files),
            Notice::Recording(receipt @ RecordingResult::Pending {..}) if receipt.text_in(Locale::EnUs).starts_with("The recording isn’t fully deleted.")
        ));
        no_files["pending"]["untouched"] = true.into();
        assert!(matches!(
            delete_recording_notice(&no_files),
            Notice::Recording(receipt @ RecordingResult::Pending {..}) if receipt.text_in(Locale::EnUs).starts_with("Nothing was deleted.")
        ));
        let Notice::Done(done) = delete_recording_notice(&serde_json::json!({"deleted": true}))
        else {
            panic!("deleted");
        };
        let done = i18n::t_in(Locale::EnUs, done);
        assert_eq!(
            done,
            "Recording deleted. The transcript and speakers remain."
        );
        assert!(matches!(
            delete_recording_notice(&serde_json::json!({
                "deleted": true,
                "left_in_place": [{ "path": "/synthetic/.queue/job/audio.wav", "reason": "legacy_staged_audio" }],
            })),
            Notice::Recording(receipt @ RecordingResult::Left { .. })
                if receipt.text_in(Locale::EnUs).starts_with(done) && receipt.text_in(Locale::EnUs).contains("Staged audio file")
        ));
        assert!(matches!(
            delete_recording_notice(&serde_json::json!({
                "deleted": false,
                "retention_override": "keep",
                "left_in_place": [{ "path": "audio.wav", "reason": "changed" }],
            })),
            Notice::Recording(receipt @ RecordingResult::Left { .. })
                if receipt.text_in(Locale::EnUs).contains("Choose Stop keeping to use the Storage rule again.")
        ));
        assert!(matches!(
            delete_recording_notice(&serde_json::json!({
                "deleted": false,
                "left_in_place": [{ "path": "/synthetic/old-meeting/audio.m4a", "reason": "legacy_audio" }],
            })),
            Notice::Recording(ref receipt @ RecordingResult::Left { ref folder, ref details, .. })
                if receipt.text_in(Locale::EnUs) == broscribe_core::cleanup::LEGACY_AUDIO_LEFT_MESSAGE
                    && folder.as_deref() == Some(std::path::Path::new("/synthetic/old-meeting"))
                    && details.contains("/synthetic/old-meeting/audio.m4a")
        ));
        assert!(matches!(
            delete_recording_notice(&serde_json::json!({
                "deleted": false,
                "retention_override": "delete_now",
                "retention_error": { "code": "library_busy", "message": "x" },
            })),
            Notice::Failure(Key::MeetingRecordingCheckActivity)
        ));
    }

    /// R20B-1 / R20C-2: when the recording's retention plan would be
    /// pending, the header and Why? say so with its reasons and the one
    /// instruction, never "kept while background work uses it".
    #[test]
    fn r39_why_names_delete_recording_and_explains_committed_failure() {
        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path().join("lib")).unwrap();
        let mut meeting = broscribe_core::schema::Meeting::new(
            broscribe_core::MeetingId::parse("m-000001").unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.processing.status = broscribe_core::schema::ProcessingStatus::Done;
        meeting.recording = Some(broscribe_core::schema::Recording {
            state: broscribe_core::schema::RecordingState::Available,
            handling: Handling::Copy,
            path: "audio.wav".into(),
            original_path: None,
            sha256: "a".repeat(64),
            bytes: 4,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        });
        lib.write(|tx| {
            let folder = tx.create_meeting_dir(&meeting)?;
            std::fs::write(folder.join("audio.wav"), b"RIFF").unwrap();
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let mut data =
            super::super::load_meeting_data(&lib, &meeting.id, &dir.path().join("cache")).unwrap();
        assert!(matches!(data.audio, AudioSource::Available { .. }));
        let pending = broscribe_core::cleanup::PendingEntry {
            target: broscribe_core::cleanup::Target::Recording(data.meeting.id.clone()),
            title: None,
            items: vec![broscribe_core::cleanup::PendingItem {
                path: "/x/.queue/j-1".into(),
                reason: broscribe_core::cleanup::Doubt::NotRemoved,
            }],
            advice: broscribe_core::cleanup::ADVICE.into(),
            at: broscribe_core::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: false,
            preview_only: false,
        };
        lib.write(|tx| broscribe_core::cleanup::put_pending(tx, &pending))
            .unwrap();
        let mut config = Config::default();
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        retention_plan(
            &lib,
            &config,
            &dir.path().join("cache"),
            dir.path(),
            &mut data,
        );
        for locale in [i18n::Locale::EnUs, i18n::Locale::PtBr, i18n::Locale::FrFr] {
            assert_eq!(
                retention_description(&data, &config, locale),
                i18n::t_in(locale, Key::MeetingHeaderInterrupted)
            );
        }
        let why = recording_retention_explanation(Locale::EnUs, &data, &config, false);
        assert!(why.contains("couldn't be removed"), "{why}");
        assert!(why.contains(broscribe_core::cleanup::ADVICE), "{why}");
        assert!(!why.contains("background work"), "{why}");
        assert!(!why.contains(".queue"), "{why}");

        data.retention_pending_saved = false;
        let why = recording_retention_explanation(Locale::EnUs, &data, &config, false);
        assert!(
            why.contains("Choose Delete recording to review a new request."),
            "{why}"
        );
    }

    #[test]
    fn delete_recording_cannot_offer_a_preview_that_already_refuses() {
        // A blocked preview offers recovery instead of deletion confirmation.
        let plan = serde_json::json!({
            "recording_fence": "synthetic",
            "verdict": "cannot_inspect",
            "reason": "cleanup_pending",
            "message": format!(
                "1 item may be the only copy of an original file. {}",
                broscribe_core::cleanup::ADVICE
            ),
            "pending": { "items": [{ "path": "/x/.queue/j-1", "reason": "only_copy" }] },
        });
        assert!(!plan_has_dialog(&plan));
        let actionable = serde_json::json!({
            "recording_fence": "synthetic",
            "verdict": "delete",
            "reason": "override",
        });
        assert!(plan_has_dialog(&actionable));
    }

    #[test]
    fn due_recording_confirmation_uses_the_destructive_action() {
        let effect = ops::StopKeepingEffect {
            policy: Retention::DeleteImmediately {
                wait_until_named: false,
            },
            status: RetentionStatus {
                verdict: Verdict::Delete(retention::DeleteReason::Immediately),
                due_at: None,
                blocking_speakers: Vec::new(),
            },
        };
        let spec = stop_keeping_confirmation(Locale::EnUs, &effect);
        assert!(spec.goes.is_empty());
        assert_eq!(spec.changes.len(), 1);
        assert!(!spec.primary_action);
        assert!(
            !spec.irreversible,
            "the choice can still be undone before deletion"
        );
    }

    #[test]
    fn spoken_language_offers_only_what_the_model_knows() {
        let language = SpokenLanguage {
            supported: ["pt", "he", "no"].map(str::to_owned).to_vec(),
            preferred: ["tlh", "he", "pt-BR"].map(str::to_owned).to_vec(),
            chosen: String::new(),
        };
        let options = language.options(Locale::EnUs);
        let values: Vec<_> = options.iter().map(|option| option.value.as_str()).collect();
        assert_eq!(
            values,
            ["", "auto", "he", "pt-BR", "pt", "pt-PT", "nb", "no"]
        );
    }

    #[gpui::test]
    fn transcribe_again_confirms_the_mode_the_queue_accepts(cx: &mut TestAppContext) {
        for paired in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (app, lib, synthetic) = crate::views::person_picker::fixtures::state_with_fake_cli(
                cx,
                dir.path(),
                fixture::fake_cli(dir.path()),
            );
            let mut saved = lib.load_meeting(&synthetic.meeting).unwrap();
            fixture::with_recording(&mut saved, &synthetic);
            saved.tracks = if paired {
                saved.source = Source::Recording;
                vec![
                    Track {
                        id: "t0".into(),
                        role: TrackRole::Mic,
                    },
                    Track {
                        id: "t1".into(),
                        role: TrackRole::System,
                    },
                ]
            } else {
                vec![Track {
                    id: "t0".into(),
                    role: TrackRole::Mixed,
                }]
            };
            let recording = saved.recording.as_ref().unwrap();
            let audio = lib.meeting_dir(&saved.id).unwrap().join(&recording.path);
            std::fs::write(&audio, b"synthetic").unwrap();
            use broscribe_core::ledger::{Kind, Owner, Store};
            Store::library(lib.root())
                .record(&Owner::Meeting(saved.id.clone()), &audio, Kind::Recording)
                .unwrap();
            lib.write(|tx| tx.save_meeting(&saved)).unwrap();
            let data_dir = app.read_with(cx, |state, _| state.paths().data_dir.clone());
            let (active, expected_search) = app.update(cx, |state, cx| {
                let mut config = state.config().clone();
                if paired {
                    config.retention = Retention::DeleteImmediately {
                        wait_until_named: false,
                    };
                    config.profile.text_embedding = "openai-embeddings".into();
                    config.providers.insert(
                        "openai-embeddings".into(),
                        ProviderConfig {
                            enabled: true,
                            consented_at: Some(broscribe_core::schema::now()),
                            model: Some("synthetic-model".into()),
                            base_url: Some("https://search.example.test/private-path".into()),
                            ..Default::default()
                        },
                    );
                }
                let digest = broscribe_pipeline::vectors::search_confirmation(
                    &config,
                    &state.paths().data_dir,
                )
                .unwrap();
                let active = config.profile.clone();
                config.save(&data_dir).unwrap();
                state.set_config(config, cx);
                (active, digest)
            });
            if paired {
                let error = lib
                    .write(|tx| {
                        enqueue_reprocess_request(
                            tx,
                            &saved.id,
                            None,
                            &SpeechProfile::from(&active),
                            ReprocessOptions {
                                asr_only: true,
                                ..Default::default()
                            },
                            None,
                        )
                    })
                    .unwrap_err();
                assert!(error.to_string().contains("echo cancellation"), "{error}");
            }
            let model = |id: &str, name: &str| {
                json!({
                    "id": id, "display_name": name, "state": "installed",
                    "license_verified": true, "platform_supported": true
                })
            };
            let mut models = json!({
                "models": [model(&active.asr, "")],
                "search": {
                    "search_confirmation": expected_search,
                    "remote_search_provider": paired.then_some("Synthetic Search (https://search.example.test)"),
                },
                "active_speech_profile": {
                    "asr": active.asr,
                    "speech_profile_fingerprint": SpeechProfile::from(&active).fingerprint(),
                },
            });
            if paired {
                let mut whisper = model("whisper-small", "Whisper Small");
                whisper["language_choices"] = json!(["en", "pt"]);
                models["models"].as_array_mut().unwrap().push(whisper);
                let named = profile_named(&active, Some("whisper-small")).unwrap();
                models["profiles"] = json!([{
                    "id": "whisper-small",
                    "asr": named.asr,
                    "speech_profile_fingerprint": SpeechProfile::from(&named).fingerprint(),
                }]);
            }
            fixture::reply(dir.path(), models);
            app.update(cx, |state, cx| state.open_meeting(saved.id.clone(), cx));
            let (main, window) =
                fixture::meeting_test_shell(cx, app, gpui::size(px(1100.), px(650.)));
            let meeting = main.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
            let mut visual = VisualTestContext::from_window(window, cx);
            let calls = || std::fs::read_to_string(dir.path().join("args.log")).unwrap();
            let open = |visual: &mut VisualTestContext, locale| {
                visual.update(|_, cx| i18n::apply_locale(locale, cx));
                visual.update(|window, cx| {
                    meeting.update(cx, |view, cx| view.offer_transcribe_again(window, cx))
                });
                visual.run_until_parked();
                if paired {
                    let (title, _) = visual.pending_prompt().unwrap();
                    assert_eq!(title, i18n::t_in(locale, Key::MeetingReprocessChooseModel));
                    visual.simulate_prompt_answer("Whisper Small");
                    visual.run_until_parked();
                }
                draw(visual);
                assert!(focused(visual, "transcribe-again-cancel"));
                assert!(!calls().contains(" reprocess "));
            };
            open(&mut visual, Locale::EnUs);
            let tree = visual.update(draw_and_read);
            let effect = tree.read(tree.find("transcribe-again-effect")).1;
            if paired {
                assert!(
                    effect.contains("echo cancellation")
                        && effect.contains("Speaker groups may change")
                );
                assert!(effect.contains("Confirmed names carry over when they can be matched"));
            } else {
                assert!(effect.contains("keep the speaker groups"));
            }
            let search = tree.read(tree.find("transcribe-again-search")).1;
            if paired {
                assert!(search.contains("https://search.example.test"), "{search}");
                assert!(!search.contains("private-path"), "{search}");
                let retention = tree.read(tree.find("transcribe-again-retention")).1;
                assert!(
                    retention.contains("delete this recording when transcription finishes"),
                    "{retention}"
                );
            } else {
                assert!(search.contains("on this computer"), "{search}");
                let retention = tree.read(tree.find("transcribe-again-retention")).1;
                assert!(retention.contains("keep this recording"), "{retention}");
            }
            let completion = tree
                .read(tree.find("transcribe-again-retention-completion"))
                .1;
            assert!(completion.contains("in effect when transcription finishes"));
            let corrections = tree.read(tree.find("transcribe-again-corrections")).1;
            assert!(
                corrections.contains("carries over speaker corrections when it can match the line")
            );
            assert!(corrections.contains("removes unmatched corrections and leaves a review note"));
            let samples = tree.read(tree.find("transcribe-again-samples")).1;
            assert!(samples.contains("Voice samples learned from corrected lines are removed"));
            assert!(
                samples
                    .contains("if the new transcript or speaker analysis no longer supports them")
            );
            fixture::press_key(&mut visual, "enter");
            visual.run_until_parked();
            assert!(!calls().contains(" reprocess "));
            let opener = meeting.read_with(&visual, |view, _| view.delete_focus.clone());
            if visual.update(|window, cx| window.has_active_dialog(cx)) {
                visual.simulate_keystrokes("escape");
                visual.run_until_parked();
            }
            assert!(!visual.update(|window, cx| window.has_active_dialog(cx)));
            assert!(visual.update(|window, _| opener.is_focused(window)));

            open(
                &mut visual,
                if paired { Locale::PtBr } else { Locale::EnUs },
            );
            fixture::reply(dir.path(), json!({"state": "queued"}));
            if !paired {
                // Change only the files, as a CLI or another process would.
                let mut config = Config::load(&data_dir).unwrap();
                config.retention = Retention::DeleteImmediately {
                    wait_until_named: false,
                };
                config.save(&data_dir).unwrap();
                let check_updated_confirmation = |visual: &mut VisualTestContext, words| {
                    click(visual, "transcribe-again-confirm", Role::Button);
                    assert!(!calls().contains(" reprocess "));
                    assert!(focused(visual, "transcribe-again-cancel"));
                    let tree = visual.update(draw_and_read);
                    assert!(
                        tree.read(tree.find("transcribe-again-retention-changed"))
                            .1
                            .contains("confirming again")
                    );
                    let retention = tree.read(tree.find("transcribe-again-retention")).1;
                    assert!(retention.contains(words), "{retention}");
                };
                check_updated_confirmation(
                    &mut visual,
                    "delete this recording when transcription finishes",
                );
                lib.write(|tx| {
                    let mut meeting = tx.load_meeting(&saved.id)?;
                    meeting.recording.as_mut().unwrap().retention_override =
                        Some(RetentionOverride::Keep);
                    tx.save_meeting(&meeting)
                })
                .unwrap();
                check_updated_confirmation(&mut visual, "keep this recording");
            }
            // Relabel the same approval, including the revised retention choice.
            for locale in [Locale::FrFr, Locale::PtBr] {
                visual.update(|_, cx| i18n::apply_locale(locale, cx));
                visual.run_until_parked();
                let tree = visual.update(draw_and_read);
                let text = |key| i18n::t_in(locale, key);
                tree.assert_button_label(
                    "transcribe-again-confirm",
                    text(Key::MeetingReprocessConfirm),
                );
                tree.assert_button_label("transcribe-again-cancel", text(Key::CommonCancel));
                let (model, effect, retention) = if paired {
                    (
                        "Whisper Small",
                        Key::MeetingReprocessFull,
                        Key::MeetingReprocessDeleteOnCompletion,
                    )
                } else {
                    assert_eq!(
                        tree.read(tree.find("transcribe-again-retention-changed")).1,
                        text(Key::MeetingReprocessRetentionChanged)
                    );
                    (
                        text(Key::SetupUnnamedModel),
                        Key::MeetingReprocessWordsOnly,
                        Key::MeetingReprocessKeep,
                    )
                };
                assert_eq!(
                    tree.read(tree.find("transcribe-again-model")).1,
                    i18n::fmt_in(locale, Key::MeetingReprocessModel, &[("model", model)])
                );
                assert_eq!(
                    tree.read(tree.find("transcribe-again-effect")).1,
                    text(effect)
                );
                assert_eq!(
                    tree.read(tree.find("transcribe-again-retention")).1,
                    text(retention)
                );
                let search = tree.read(tree.find("transcribe-again-search")).1;
                if paired {
                    assert_eq!(
                        search,
                        i18n::fmt_in(
                            locale,
                            Key::MeetingReprocessSearchRemote,
                            &[(
                                "destination",
                                "Synthetic Search (https://search.example.test)"
                            )],
                        )
                    );
                } else {
                    assert_eq!(search, text(Key::MeetingReprocessSearchLocal));
                }
                assert!(focused(&mut visual, "transcribe-again-cancel"));
                assert!(!calls().contains(" reprocess "));
            }
            let ignored = i18n::t_in(Locale::PtBr, Key::MeetingReprocessLanguageIgnored);
            let tree = visual.update(draw_and_read);
            assert_eq!(tree.nodes.iter().any(|node| node.name == ignored), !paired);
            if paired {
                let label = i18n::t_in(Locale::PtBr, Key::LiveSpokenLanguage);
                let brazilian = language_display_name_in(Locale::PtBr, "pt-BR");
                for (typed, shown) in [
                    ("pt-BR", brazilian.as_str()),
                    (
                        "auto",
                        i18n::t_in(Locale::PtBr, Key::SelectLanguageAutomatic),
                    ),
                ] {
                    click(&mut visual, "transcribe-again-language", Role::ComboBox);
                    visual.simulate_input(typed);
                    visual.simulate_keystrokes("enter");
                    visual.run_until_parked();
                    assert!(visual.update(|window, cx| window.has_active_dialog(cx)));
                    let picked = visual.update(|window, cx| {
                        draw_and_read(window, cx);
                        gpui::base::test_support::snapshots(window)
                            .iter()
                            .find(|node| {
                                node.role() == Some(Role::ComboBox) && node.label() == Some(label)
                            })
                            .and_then(|node| node.value().map(str::to_owned))
                    });
                    assert_eq!(picked.as_deref(), Some(shown), "{typed}");
                }
            }
            click(&mut visual, "transcribe-again-confirm", Role::Button);
            for locale in [Locale::PtBr, Locale::FrFr] {
                visual.update(|_, cx| i18n::apply_locale(locale, cx));
                visual.run_until_parked();
                let tree = visual.update(draw_and_read);
                assert_eq!(
                    tree.read(tree.find("meeting-transcription-write")).1,
                    i18n::t_in(locale, Key::MeetingReprocessQueued)
                );
            }
            let calls = calls();
            let commands: Vec<_> = calls
                .lines()
                .filter(|line| line.contains(" reprocess "))
                .collect();
            let [command] = commands.as_slice() else {
                panic!("expected one queue request: {calls}")
            };
            let args: Vec<_> = command.split_whitespace().collect();
            assert!(
                args.windows(3)
                    .any(|args| args == ["reprocess", saved.id.as_str(), "--queue"])
            );
            let asr_only = args.contains(&"--asr-only");
            let profile = args
                .windows(2)
                .find(|args| args[0] == "--profile")
                .map(|args| args[1]);
            assert_eq!(asr_only, !paired);
            assert_eq!(profile, paired.then_some("whisper-small"));
            let language = args.windows(2).find(|args| args[0] == "--lang");
            assert_eq!(language.map(|args| args[1]), paired.then_some("auto"));
            let resolved = SpeechProfile::from(&profile_named(&active, profile).unwrap());
            assert!(args.windows(2).any(|args| {
                args == ["--expect-speech-profile", resolved.fingerprint().as_str()]
            }));
            assert!(
                args.windows(2)
                    .any(|args| args == ["--expect-search", &expected_search])
            );
            let current = lib.load_meeting(&saved.id).unwrap();
            let config = Config::load(&data_dir).unwrap();
            let shown =
                reprocess_preview(&lib, &current, &config, broscribe_core::schema::now()).unwrap();
            assert!(
                args.windows(2)
                    .any(|args| args == ["--expect-retention", &shown.token])
            );
            let job = lib
                .write(|tx| {
                    enqueue_reprocess_request(
                        tx,
                        &saved.id,
                        profile,
                        &resolved,
                        ReprocessOptions {
                            asr_only,
                            ..Default::default()
                        },
                        Some(&expected_search),
                    )
                })
                .unwrap();
            let stored = Queue::open(lib.root()).unwrap().get(&job).unwrap();
            assert_eq!(stored.state, JobState::Queued);
            let input: ReprocessJobInput = serde_json::from_value(stored.input).unwrap();
            assert_eq!(input.meeting_id, saved.id);
            assert_eq!(input.asr_only, !paired);
            assert_eq!(input.profile.as_deref(), profile);
            assert_eq!(input.speech_profile.as_ref(), Some(&resolved));
            assert_eq!(
                input.search_confirmation.as_deref(),
                Some(expected_search.as_str())
            );
            visual.update(|_, cx| i18n::apply_locale(Locale::EnUs, cx));
        }
    }

    #[gpui::test]
    fn r88_why_try_again_kept_reply_shows_retained_file_details(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, entry, mut visual) = pending_recording_view(cx, dir.path(), false);
        let id = entry.target.meeting().unwrap().clone();
        let lib = app.read_with(&visual, |state, _| state.library().clone());
        let audio = lib.meeting_dir(&id).unwrap().join("audio.m4a");
        lib.write(|tx| broscribe_core::cleanup::put_pending(tx, &entry))
            .unwrap();
        app.update(&mut visual, |state, cx| {
            state.library_changed(
                &crate::watch::Changes {
                    pending: true,
                    ..Default::default()
                },
                cx,
            );
        });
        visual.run_until_parked();

        let reason = "changed since BroScribe created it";
        fixture::reply(
            dir.path(),
            serde_json::json!({
                "target": format!("recording:{id}"),
                "state": "kept",
                "left_in_place": [{ "path": audio, "reason": "changed" }],
                "left_in_place_details": format!("{} — {reason}", audio.display()),
            }),
        );
        click(&mut visual, "meeting-recording-why", Role::Button);
        click(&mut visual, "recording-pending-retry", Role::Button);
        visual.run_until_parked();

        let tree = visual.update(draw_and_read);
        let status = tree.read(tree.find("popover-retention-write")).1;
        assert!(status.contains(reason), "{status}");
    }

    pub(crate) fn real_cli_run(
        paths: &broscribe_platform::ResolvedPaths,
        lib_root: &Path,
        args: &[&str],
    ) -> (i32, serde_json::Value) {
        use broscribe_cli::{AgentEnv, Deps, UpdateDeps, run, system_clock};
        use broscribe_models::ExecutionContext;
        use broscribe_models::fakes::FakeModelProvider;
        use broscribe_platform::fakes::{
            FakeAgentInstanceProbe, FakeAutostart, FakeBrowserLauncher, FakeMicCapture,
            FakeProcessProbe, FakeProcessTreeControl, FakeSecretStore, FakeTrustStore,
        };
        use broscribe_platform::update::FakeUpdatePlatform;
        use broscribe_platform::{AppPaths, DecoderChain, ResolvedPaths};
        use broscribe_updates::FakeTransport;
        use std::ffi::OsString;
        use std::sync::Arc;

        struct FixedPaths(ResolvedPaths);
        impl AppPaths for FixedPaths {
            fn data_dir(&self) -> PathBuf {
                self.0.data_dir.clone()
            }
            fn cache_dir(&self) -> PathBuf {
                self.0.cache_dir.clone()
            }
            fn documents_dir(&self) -> PathBuf {
                self.0.data_dir.join("Documents")
            }
            fn default_library_dir(&self) -> PathBuf {
                self.0.default_library_dir.clone()
            }
        }

        let deps = Deps {
            clock: system_clock(),
            paths: Box::new(FixedPaths(paths.clone())),
            updates: UpdateDeps::with_transport(
                Arc::new(FakeUpdatePlatform::new(
                    paths.data_dir.join("install"),
                    "synthetic-test-target",
                )),
                Arc::new(FakeTransport::default()),
            ),
            models: Box::new(FakeModelProvider::default()),
            decoder: DecoderChain::new(vec![Box::new(
                broscribe_platform::symphonia_decoder::SymphoniaDecoder::new(),
            )]),
            process: Box::new(FakeProcessProbe::new(1)),
            mic: Box::new(FakeMicCapture::new(16_000)),
            secrets: Arc::new(FakeSecretStore::default()),
            browser: Arc::new(FakeBrowserLauncher::default()),
            agent_instance: Box::new(FakeAgentInstanceProbe::default()),
            autostart: Box::new(FakeAutostart::default()),
            agents: AgentEnv::isolated(&paths.data_dir),
            execution: ExecutionContext::new(
                Arc::new(FakeProcessTreeControl::default()),
                Arc::new(FakeTrustStore::default()),
            ),
            daemon_stop_wait: None,
        };
        let lib_arg = lib_root.to_str().unwrap();
        let argv = ["broscribe", "--library", lib_arg, "--json"]
            .into_iter()
            .chain(args.iter().copied())
            .map(OsString::from)
            .collect();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(argv, &deps, &mut out, &mut err);
        let text = String::from_utf8(out).unwrap();
        let err_text = String::from_utf8(err).unwrap();
        let value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("non-json CLI output (rc={code}): {text}\n{err_text}: {e}"));
        (code, value)
    }

    #[cfg(unix)]
    fn r92_import_moved(
        paths: &broscribe_platform::ResolvedPaths,
        lib_root: &Path,
        dir: &Path,
        name: &str,
    ) -> broscribe_core::MeetingId {
        let src = dir.join(name);
        std::fs::write(
            &src,
            broscribe_pipeline::worker::wav_16k_bytes(&[0.0; 1600]).unwrap(),
        )
        .unwrap();
        let (rc, imported) = real_cli_run(
            paths,
            lib_root,
            &["import", src.to_str().unwrap(), "--handling", "move"],
        );
        assert_eq!(rc, 0, "{imported}");
        broscribe_core::MeetingId::parse(imported["meeting_id"].as_str().unwrap()).unwrap()
    }

    #[gpui::test]
    #[cfg(unix)]
    fn r92_mixed_held_job_and_unreadable_playback_opens_close_only_refusal(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::FakeProcessProbe;
        use std::os::unix::fs::PermissionsExt;

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, _) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let paths = app.read_with(cx, |state, _| state.paths().clone());
        let id = r92_import_moved(&paths, lib.root(), dir.path(), "r92-desktop-mixed.wav");
        assert_eq!(
            real_cli_run(
                &paths,
                lib.root(),
                &["meeting", "prepare-audio", id.as_str()]
            )
            .0,
            0
        );
        assert_eq!(real_cli_run(&paths, lib.root(), &["queue", "work"]).0, 0);
        let (rc, prepared) = real_cli_run(
            &paths,
            lib.root(),
            &["meeting", "prepare-audio", id.as_str()],
        );
        assert_eq!(rc, 0, "{prepared}");
        let playback_dir = PathBuf::from(prepared["cache"].as_str().unwrap())
            .parent()
            .unwrap()
            .to_path_buf();

        assert_eq!(
            real_cli_run(&paths, lib.root(), &["reprocess", id.as_str(), "--queue"]).0,
            0
        );
        let q = Queue::open(lib.root()).unwrap();
        let job = q
            .list("reprocess")
            .unwrap()
            .into_iter()
            .find(|job| job.state == JobState::Queued)
            .unwrap()
            .id;
        let claim_lib = lib.clone().with_cleanup_profile(&paths.data_dir);
        let lease = q
            .claim(&claim_lib, &job, &FakeProcessProbe::new(21557))
            .unwrap()
            .unwrap();
        lease
            .commit(&claim_lib, JobState::Done, |_, _| Ok(()))
            .unwrap();
        drop(lease);

        std::fs::set_permissions(&playback_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (rc, real_preview) = real_cli_run(
            &paths,
            lib.root(),
            &[
                "retention",
                "delete-now",
                id.as_str(),
                "--dry-run",
                "--record-refusal",
            ],
        );
        std::fs::set_permissions(&playback_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(rc, 0, "{real_preview}");
        assert!(
            !lib.root()
                .join(broscribe_core::cleanup::PENDING_FILE)
                .exists(),
            "desktop preview must save no pending entry: {real_preview}"
        );

        app.update(cx, |state, cx| state.open_meeting(id.clone(), cx));
        let (shell, window) =
            fixture::meeting_test_shell(cx, app, gpui::size(1440_u32.into(), 900_u32.into()));
        let view = shell.read_with(cx, |shell, _| shell.meeting_view().unwrap().clone());
        let visual = &mut VisualTestContext::from_window(window, cx);
        visual.run_until_parked();

        fixture::reply(dir.path(), real_preview);
        view.update_in(visual, |view, window, cx| {
            view.offer_delete_recording(window, cx)
        });
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(tree.all("delete-recording-confirm").is_empty());
        assert_eq!(tree.read(tree.find("delete-recording-cancel")).1, "Close");
        assert_eq!(
            tree.read(tree.find("delete-recording-blocked")).1,
            "BroScribe is briefly using this recording’s job folder. Try Delete recording again shortly."
        );
    }

    #[gpui::test]
    #[cfg(unix)]
    fn r92_why_try_again_real_reply_keeps_edited_recording_and_reports_kept(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::{RecordingState, RetentionOverride};
        use std::os::unix::fs::PermissionsExt;

        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, _) = crate::views::person_picker::fixtures::state_with_fake_cli(
            cx,
            dir.path(),
            fixture::fake_cli(dir.path()),
        );
        let paths = app.read_with(cx, |state, _| state.paths().clone());
        let id = r92_import_moved(&paths, lib.root(), dir.path(), "r92-desktop-edit.wav");
        let wav = lib
            .meeting_audio_path(&lib.load_meeting(&id).unwrap())
            .unwrap()
            .unwrap();
        let meeting_dir = wav.parent().unwrap().to_path_buf();

        std::fs::set_permissions(&meeting_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        let _ = real_cli_run(
            &paths,
            lib.root(),
            &["retention", "delete-now", id.as_str(), "--yes"],
        );
        std::fs::set_permissions(&meeting_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        app.update(cx, |state, cx| state.open_meeting(id.clone(), cx));
        let (_, window) = fixture::meeting_test_shell(
            cx,
            app.clone(),
            gpui::size(1440_u32.into(), 900_u32.into()),
        );
        let mut visual = VisualTestContext::from_window(window, cx);
        visual.run_until_parked();

        let edited = b"edited synthetic wav bytes";
        std::fs::write(&wav, edited).unwrap();
        let (rc, real_retry_reply) = real_cli_run(
            &paths,
            lib.root(),
            &["cleanup", "retry", &format!("recording:{id}")],
        );
        assert_eq!(rc, 0, "{real_retry_reply}");
        assert_eq!(std::fs::read(&wav).unwrap(), edited);
        let rec = lib.load_meeting(&id).unwrap().recording.unwrap();
        assert_eq!(rec.state, RecordingState::Available);
        assert_eq!(rec.retention_override, Some(RetentionOverride::Keep));

        fixture::reply(dir.path(), real_retry_reply);
        click(&mut visual, "meeting-recording-why", Role::Button);
        click(&mut visual, "recording-pending-retry", Role::Button);
        visual.run_until_parked();

        let tree = visual.update(draw_and_read);
        let status = tree.read(tree.find("popover-retention-write")).1;
        assert!(
            !status.contains("Recording deleted"),
            "Why? must not report a kept recording as deleted: {status}"
        );
        assert!(
            status.contains("changed since BroScribe created it"),
            "{status}"
        );
        assert!(
            status.contains(broscribe_core::retention::RETAINED_RECORDING_SAVED),
            "{status}"
        );
    }
}
