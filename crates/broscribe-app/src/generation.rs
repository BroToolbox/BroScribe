//! Generation jobs the user started from the app (design §4 meeting view,
//! §8.4): a summary (`enrich`) or a template run, each one queue job.
//!
//! [`GenerationWatcher`] lives in [`crate::state::AppState`] for the app's
//! lifetime, so leaving the meeting (its view is dropped) or closing the
//! window does not lose track of a job. It remembers the jobs the user
//! started; job events (the app's worker and the agent's) make the state read
//! the queue again, and once a job is done or failed the watcher's sink posts
//! a local notification ("Summary ready") unless that meeting's view
//! is the route's view *and* its window is the active one, checked when the
//! result is delivered. Titles stay on this machine.

use std::collections::{BTreeMap, VecDeque};
use std::rc::Rc;

use broscribe_core::activity::ActivityKind;
use broscribe_core::config::NotificationsSettings;
use broscribe_core::queue::{ENRICH_KIND, JobId, JobState, Queue, TEMPLATE_KIND, template_job_key};
use broscribe_core::schema::Meeting;
use broscribe_core::{Error, Library, MeetingId, Result};
use broscribe_ipc::NotificationRequest;
use chrono::{DateTime, FixedOffset};
use gpui::App;

use crate::i18n::{self, Key, Locale};

/// Keep the display name for a receipt even after the definition disappears.
/// Never retain the instructions for that purpose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TemplateName {
    Builtin { key: Key, source: String },
    Literal(String),
}

impl From<&str> for TemplateName {
    fn from(name: &str) -> Self {
        Self::Literal(name.to_owned())
    }
}

impl TemplateName {
    pub(crate) fn text_in(&self, locale: Locale) -> &str {
        match self {
            Self::Builtin { key, .. } => i18n::t_in(locale, *key),
            Self::Literal(name) => name,
        }
    }

    /// The queue stores the definition's name, which can differ even from en-US.
    pub(crate) fn source(&self) -> &str {
        match self {
            Self::Builtin { source, .. } | Self::Literal(source) => source,
        }
    }
}

/// What a generation produces.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GenerationTarget {
    /// Summary, decisions and actions (`enrich`).
    Summary,
    /// Keep the submitted definition's name even if it is later edited or deleted.
    Template { id: String, name: TemplateName },
}

impl GenerationTarget {
    pub(crate) fn kind(&self) -> ActivityKind {
        match self {
            Self::Summary => ActivityKind::Summary,
            Self::Template { .. } => ActivityKind::Template,
        }
    }

    /// The queue job of this target for `meeting` (one per meeting and
    /// target, derived from its key).
    pub fn job_id(&self, meeting: &MeetingId) -> JobId {
        match self {
            Self::Summary => JobId::for_key(ENRICH_KIND, meeting.as_str()),
            Self::Template { id, .. } => {
                JobId::for_key(TEMPLATE_KIND, &template_job_key(meeting, id))
            }
        }
    }

    /// `created_at` of the meeting's current result for this target.
    pub fn result_created(&self, meeting: &Meeting) -> Option<DateTime<FixedOffset>> {
        match self {
            Self::Summary => meeting.enrichment.as_ref().map(|e| e.created_at),
            Self::Template { id, .. } => meeting.template_result(id).map(|r| r.created_at),
        }
    }
}

/// A queued or running job as read from the queue.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingJob {
    pub generation_run: Option<String>,
    pub running: bool,
    /// The job's `updated_at`: set when it was claimed or restarted, not by
    /// heartbeats, so it is when the current run started.
    pub since: DateTime<FixedOffset>,
    /// Claimable jobs the scheduler runs before it (0 once running).
    pub ahead: usize,
    /// `provider` and `model` of the job's input, when set.
    pub provider: Option<String>,
    pub model: Option<String>,
}

/// What a read of a generation job found.
#[derive(Clone, Debug, PartialEq)]
pub enum JobRead {
    Cancelled,
    Superseded,
    Pending(PendingJob),
    /// Failed for good (attempts used up, or a run the worker never
    /// retries), with the queue's error.
    Failed(Option<String>),
    /// An attempt failed and the scheduler will run it again: not an end.
    Retrying(Option<String>),
    /// Done or removed (the worker removes done jobs): the target's result
    /// `created_at` now.
    Finished(Option<DateTime<FixedOffset>>),
}

fn input_text(input: &serde_json::Value, key: &str) -> Option<String> {
    input[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

/// Outcome of reading a watched generation job for background notifications.
/// Skips queue-wide rank sorting and pending display metadata when a job is
/// still in progress.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum NotificationJobRead {
    Pending,
    Cancelled,
    Superseded,
    Failed(Option<String>),
    Finished(Option<DateTime<FixedOffset>>),
}

enum ReadMode {
    Interactive,
    Notification,
}

enum RawRead {
    Interactive(JobRead),
    Notification(NotificationJobRead),
}

/// Reads `job` and, once it is finished, the meeting's result for `target`.
/// Reads `job.json` and `meeting.json` (without its transcript): background
/// executor only.
pub fn read_job(
    lib: &Library,
    job: &JobId,
    meeting: &MeetingId,
    target: &GenerationTarget,
    expected: Option<&str>,
) -> Result<JobRead> {
    match GenerationBatchReader::new(lib)
        .read_job_inner(job, meeting, target, expected, ReadMode::Interactive)
        .0?
    {
        RawRead::Interactive(read) => Ok(read),
        RawRead::Notification(_) => unreachable!("interactive read returns JobRead"),
    }
}

/// Batch reader for watched generation jobs: opens `.queue` once across a
/// notification check and avoids sorting queue ranks when watched jobs are
/// still queued.
pub(crate) struct GenerationBatchReader<'a> {
    lib: &'a Library,
    queue: Option<Option<Queue>>,
}

impl<'a> GenerationBatchReader<'a> {
    pub(crate) fn new(lib: &'a Library) -> Self {
        Self { lib, queue: None }
    }

    /// Reads one watched job for the notification watcher, returning the
    /// meeting's title from the same segment-free read when terminal and
    /// skipping queue-wide rank scans while queued.
    pub(crate) fn read_for_notification(
        &mut self,
        job: &JobId,
        meeting: &MeetingId,
        target: &GenerationTarget,
        expected: Option<&str>,
    ) -> (Result<NotificationJobRead>, Option<String>) {
        let (read, title) =
            self.read_job_inner(job, meeting, target, expected, ReadMode::Notification);
        let read = read.map(|raw| match raw {
            RawRead::Notification(read) => read,
            RawRead::Interactive(_) => {
                unreachable!("notification read returns NotificationJobRead")
            }
        });
        (read, title)
    }

    fn read_job_inner(
        &mut self,
        job: &JobId,
        meeting: &MeetingId,
        target: &GenerationTarget,
        expected: Option<&str>,
        mode: ReadMode,
    ) -> (Result<RawRead>, Option<String>) {
        let lib = self.lib;
        let notification = matches!(mode, ReadMode::Notification);
        let load_title = || {
            notification
                .then(|| {
                    lib.load_meeting_without_segments(meeting)
                        .ok()
                        .and_then(|m| m.title)
                })
                .flatten()
        };
        if self.queue.is_none() {
            match Queue::open_existing(lib.root()) {
                Ok(queue) => self.queue = Some(queue),
                Err(e) => return (Err(e), None),
            }
        }
        let finished = || match lib.load_meeting_without_segments(meeting) {
            Ok(m) => {
                let created = target.result_created(&m);
                let title = notification.then_some(m.title).flatten();
                let raw = if notification {
                    RawRead::Notification(NotificationJobRead::Finished(created))
                } else {
                    RawRead::Interactive(JobRead::Finished(created))
                };
                (Ok(raw), title)
            }
            Err(e) => (Err(e), None),
        };
        let Some(queue) = self.queue.as_ref().and_then(Option::as_ref) else {
            return finished();
        };
        let read = match queue.get(job) {
            Ok(j) if expected.is_some_and(|run| j.generation_run.as_deref() != Some(run)) => {
                let raw = if notification {
                    RawRead::Notification(NotificationJobRead::Superseded)
                } else {
                    RawRead::Interactive(JobRead::Superseded)
                };
                return (Ok(raw), None);
            }
            Ok(j) if j.error.as_deref() == Some(broscribe_core::queue::GENERATION_CANCELLED) => {
                let raw = if notification {
                    RawRead::Notification(NotificationJobRead::Cancelled)
                } else {
                    RawRead::Interactive(JobRead::Cancelled)
                };
                return (Ok(raw), None);
            }
            Ok(j) => match j.state {
                JobState::Queued | JobState::Running | JobState::Analyzed => {
                    if notification {
                        return (
                            Ok(RawRead::Notification(NotificationJobRead::Pending)),
                            None,
                        );
                    }
                    let running = j.state != JobState::Queued;
                    let ahead = if running {
                        Ok(0)
                    } else {
                        queue.snapshot().map(|snapshot| snapshot.jobs_ahead(job))
                    };
                    match ahead {
                        Ok(ahead) => {
                            return (
                                Ok(RawRead::Interactive(JobRead::Pending(PendingJob {
                                    generation_run: j.generation_run,
                                    running,
                                    since: j.updated_at,
                                    ahead,
                                    provider: input_text(&j.input, "provider"),
                                    model: input_text(&j.input, "model"),
                                }))),
                                None,
                            );
                        }
                        Err(e) => return (Err(e), None),
                    }
                }
                JobState::Failed if j.is_claimable() => {
                    let raw = if notification {
                        RawRead::Notification(NotificationJobRead::Pending)
                    } else {
                        RawRead::Interactive(JobRead::Retrying(j.error))
                    };
                    return (Ok(raw), None);
                }
                JobState::Failed => {
                    if notification {
                        if j.error.as_deref() == Some(broscribe_core::queue::REVOKED) {
                            return (
                                Ok(RawRead::Notification(NotificationJobRead::Failed(j.error))),
                                None,
                            );
                        }
                        Ok(RawRead::Notification(NotificationJobRead::Failed(j.error)))
                    } else {
                        Ok(RawRead::Interactive(JobRead::Failed(j.error)))
                    }
                }
                JobState::Done => return finished(),
            },
            Err(Error::NotFound(_)) => return finished(),
            Err(e) => return (Err(e), None),
        };
        (read, load_title())
    }
}

/// A model or provider that answered badly, as a generation's cause.
#[cfg(test)]
pub(crate) const AI_UNUSABLE: &str = "The AI provider didn't give a usable answer.";
/// A generation's stored error that says nothing BroScribe can put in words.
#[cfg(test)]
const SOMETHING_WRONG: &str = "Something went wrong.";

/// A summary or template run's stored error as the {Cause} of its failure
/// line (WRT-04), mapped where it is shown: the queue's record and a job
/// event's message are `e.to_string()`, which can name files or quote a
/// provider, and stay as they are (the job's record).
/// - A model or provider that answered badly (`inference`, `schema`,
///   `decode`) is described as an unusable answer.
/// - The queue's own words (a run interrupted, a crashed worker, attempts
///   used up, a meeting deleted meanwhile) and every other library error are
///   said in words ([`crate::jobs::core_user_text`]).
/// - Anything else uses the generic failure message, never the text itself.
///
/// Empty when nothing was recorded: the cause is left out.
pub fn generation_cause(stored: &str) -> String {
    let stored = stored.trim();
    // Preserve the original spelling of this wire message for legacy callers.
    if stored.strip_suffix(" (stale_transcript)").unwrap_or(stored)
        == broscribe_core::publication::TRANSCRIPT_CHANGED
    {
        return broscribe_core::publication::TRANSCRIPT_CHANGED.to_owned();
    }
    generation_cause_in(Locale::EnUs, stored)
}

pub fn generation_cause_in(locale: Locale, stored: &str) -> String {
    generation_recovery_in(locale, stored, ActivityKind::Summary)
}

/// Classify the original queue/worker message before translation. The same
/// stale-transcript marker needs different advice for each kind of job.
pub(crate) fn generation_recovery_in(locale: Locale, stored: &str, kind: ActivityKind) -> String {
    GenerationFailure::from_stored(stored, kind).words_in(locale)
}

/// Keep the classified failure, not a localized sentence, until a banner
/// or a retained fallback is drawn.
pub(crate) enum GenerationFailure {
    Empty,
    Label(Key),
    Core(Box<Error>),
}

impl GenerationFailure {
    pub(crate) fn from_stored(stored: &str, kind: ActivityKind) -> Self {
        let stored = stored.trim();
        let key = match stored.strip_suffix(" (stale_transcript)").unwrap_or(stored) {
            "" => return Self::Empty,
            broscribe_core::publication::TRANSCRIPT_CHANGED => match kind {
                ActivityKind::Template => Key::FeedbackGenerationTemplateChanged,
                ActivityKind::Translation => Key::FeedbackCauseTranslationChanged,
                _ => Key::FeedbackCauseTranscriptChanged,
            },
            broscribe_core::publication::TRANSLATION_TRANSCRIPT_CHANGED => {
                Key::FeedbackCauseTranslationChanged
            }
            "interrupted" => Key::FeedbackGenerationInterrupted,
            "worker crashed" | "worker exited without completing the job" => {
                Key::FeedbackGenerationWorkerCrashed
            }
            "worker exhausted its attempts" => Key::FeedbackGenerationExhausted,
            broscribe_core::queue::REVOKED => Key::FeedbackGenerationDeleted,
            _ if stored.ends_with(" was interrupted; nothing was saved") => {
                Key::FeedbackGenerationNothingSaved
            }
            _ => match crate::jobs::stored_error(stored) {
                Some(Error::Inference(_) | Error::Schema(_) | Error::Decode(_)) => {
                    Key::FeedbackGenerationAiUnusable
                }
                Some(error) => return Self::Core(Box::new(error)),
                None => Key::FeedbackGenerationUnknown,
            },
        };
        Self::Label(key)
    }

    fn words_in(&self, locale: Locale) -> String {
        match self {
            Self::Empty => String::new(),
            Self::Label(key) => i18n::t_in(locale, *key).to_owned(),
            Self::Core(error) => crate::jobs::core_user_text_in(locale, error),
        }
    }
}

pub(crate) fn generation_recovery(cause: &str, kind: ActivityKind) -> &str {
    match (cause, kind) {
        (broscribe_core::publication::TRANSCRIPT_CHANGED, ActivityKind::Template) => {
            i18n::t_in(Locale::EnUs, Key::FeedbackGenerationTemplateChanged)
        }
        (broscribe_core::publication::TRANSCRIPT_CHANGED, ActivityKind::Translation) => {
            broscribe_core::publication::TRANSLATION_TRANSCRIPT_CHANGED
        }
        _ => cause,
    }
}

/// How a finished generation ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome<T = String> {
    Ready,
    /// Why it failed, the cause of the view's failure line.
    Failed(T),
}

/// A finished (done or removed) job: ready when the result's `created_at`
/// moved since `baseline`; else failed, with the failure reported since the
/// run started if any.
pub(crate) fn finished_result<T>(
    baseline: Option<DateTime<FixedOffset>>,
    created: Option<DateTime<FixedOffset>>,
    failure: impl FnOnce() -> T,
) -> Outcome<T> {
    match created {
        Some(created) if Some(created) != baseline => Outcome::Ready,
        _ => Outcome::Failed(failure()),
    }
}

pub(crate) fn missing_result_in(locale: Locale, target: &GenerationTarget) -> String {
    // The failure heading already names the template, including in notifications.
    let key = match target {
        GenerationTarget::Summary => Key::FeedbackGenerationNoSummary,
        GenerationTarget::Template { .. } => Key::FeedbackGenerationNoResult,
    };
    i18n::t_in(locale, key).to_owned()
}

/// A job the user started, as the watcher remembers it.
#[derive(Clone, Debug, PartialEq)]
pub struct WatchedJob {
    pub generation_run: Option<String>,
    pub meeting_id: MeetingId,
    pub target: GenerationTarget,
    /// The target's result `created_at` when the run was requested.
    pub baseline: Option<DateTime<FixedOffset>>,
    /// Failures the app's job events had reported for the job then.
    pub failures_before: usize,
}

/// Receipt for one accepted submission, including its durable pre-run baseline.
#[derive(Clone, Debug)]
pub struct GenerationSubmission {
    pub generation_run: Option<String>,
    pub job_id: JobId,
    pub run_id: u64,
    pub baseline: Option<DateTime<FixedOffset>>,
    pub failures_before: usize,
}

/// A finished job's notice puts the meeting title only in the body; opening
/// it opens the meeting. Each meeting and generation target have one
/// replacement ID, so a newer result replaces the older notice. `show_title`
/// false (`[notifications] show_meeting_title`) replaces the title before
/// the notice is built.
pub fn notification(
    watched: &WatchedJob,
    title: Option<&str>,
    outcome: &Outcome,
    show_title: bool,
) -> NotificationRequest {
    let translated;
    let outcome = match outcome {
        Outcome::Failed(cause) => {
            translated =
                Outcome::Failed(generation_recovery(cause, watched.target.kind()).to_owned());
            &translated
        }
        Outcome::Ready => outcome,
    };
    notification_in(Locale::EnUs, watched, title, outcome, show_title)
}

/// The watcher supplies a sanitized cause in the current locale. Never
/// interpolate the raw queue message or the hidden meeting title.
pub(crate) fn notification_in(
    locale: Locale,
    watched: &WatchedJob,
    title: Option<&str>,
    outcome: &Outcome,
    show_title: bool,
) -> NotificationRequest {
    let meeting = title
        .map(str::trim)
        .filter(|t| show_title && !t.is_empty())
        .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting));
    let cause = |message: &str| match crate::jobs::sentence(message) {
        cause if cause.is_empty() => {
            i18n::t_in(locale, Key::FeedbackGenerationNotifyRetry).to_owned()
        }
        cause => cause,
    };
    let (mac_title, title, body) = match (&watched.target, outcome) {
        (GenerationTarget::Summary, Outcome::Ready) => (
            Key::FeedbackGenerationNotifySummaryReadyMac,
            Key::FeedbackGenerationNotifySummaryReady,
            i18n::fmt_in(
                locale,
                Key::FeedbackGenerationNotifySummaryReadyBody,
                &[("meeting", meeting)],
            ),
        ),
        (GenerationTarget::Summary, Outcome::Failed(message)) => (
            Key::FeedbackGenerationNotifySummaryFailedMac,
            Key::FeedbackGenerationNotifySummaryFailed,
            i18n::fmt_in(
                locale,
                Key::FeedbackGenerationNotifySummaryFailedBody,
                &[("meeting", meeting), ("cause", &cause(message))],
            ),
        ),
        (GenerationTarget::Template { name, .. }, Outcome::Ready) => (
            Key::FeedbackGenerationNotifyTemplateReadyMac,
            Key::FeedbackGenerationNotifyTemplateReady,
            i18n::fmt_in(
                locale,
                Key::FeedbackGenerationNotifyTemplateReadyBody,
                &[("name", name.text_in(locale)), ("meeting", meeting)],
            ),
        ),
        (GenerationTarget::Template { name, .. }, Outcome::Failed(message)) => (
            Key::FeedbackGenerationNotifyTemplateFailedMac,
            Key::FeedbackGenerationNotifyTemplateFailed,
            i18n::fmt_in(
                locale,
                Key::FeedbackGenerationNotifyTemplateFailedBody,
                &[
                    ("name", name.text_in(locale)),
                    ("meeting", meeting),
                    ("cause", &cause(message)),
                ],
            ),
        ),
    };
    let id = match &watched.target {
        GenerationTarget::Summary => format!("generation-{}-summary", watched.meeting_id),
        GenerationTarget::Template { id, .. } => {
            format!("generation-{}-template-{id}", watched.meeting_id)
        }
    };
    NotificationRequest {
        notice: None,
        id,
        title: broscribe_platform_native::NativePlatform::notification_title(
            i18n::t_in(locale, mac_title),
            i18n::t_in(locale, title),
        ),
        body,
        actions: Vec::new(),
        meeting_id: Some(watched.meeting_id.to_string()),
    }
}

/// Where finished generations are announced
/// ([`crate::notify::NotificationHost::generation_sink`] in the app; a
/// recorder in tests). It runs inside an `AppState` update, so it gets the
/// saved `[notifications]` switches instead of reading `AppState` again.
pub type NotificationSink = Rc<dyn Fn(GenerationNotice, &NotificationsSettings, &mut App)>;

/// A missing result and a failed run have different recovery advice. A
/// hidden meeting title is discarded before crossing into the notice host.
pub struct GenerationNotice {
    pub(crate) watched: WatchedJob,
    pub(crate) title: Option<String>,
    pub(crate) outcome: Outcome<Option<GenerationFailure>>,
}

impl GenerationNotice {
    pub fn request_in(&self, locale: Locale) -> NotificationRequest {
        let outcome = match &self.outcome {
            Outcome::Ready => Outcome::Ready,
            Outcome::Failed(Some(cause)) => Outcome::Failed(cause.words_in(locale)),
            Outcome::Failed(None) => {
                Outcome::Failed(missing_result_in(locale, &self.watched.target))
            }
        };
        notification_in(locale, &self.watched, self.title.as_deref(), &outcome, true)
    }
}

/// Progress events carry only a job ID. Queue rows and failures can outlive
/// their run, so only a matching run can supply their template name.
#[derive(Clone, Copy)]
pub(crate) enum TemplateRun<'a> {
    Progress,
    Queue(Option<&'a str>),
    Failure(Option<&'a str>),
}

impl TemplateRun<'_> {
    fn matches(self, run: &str) -> bool {
        if run.is_empty() {
            return false;
        }
        match self {
            Self::Queue(Some(token)) => token == run,
            // Job::failure_attempt starts with "queue:<run>:". Match the
            // complete run, including any colons in legacy tokens.
            Self::Failure(Some(attempt)) => attempt
                .strip_prefix("queue:")
                .and_then(|rest| rest.strip_prefix(run))
                .is_some_and(|rest| rest.starts_with(':')),
            _ => false,
        }
    }
}

/// The jobs the user started and not finished yet.
#[derive(Default)]
pub struct GenerationWatcher {
    jobs: BTreeMap<JobId, (u64, WatchedJob)>,
    /// Only the identifiers and display name survive completion. Never use
    /// old receipts for progress events that lack a run token.
    recent_templates: VecDeque<(JobId, String, TemplateName)>,
    pending: BTreeMap<u64, JobId>,
    latest: BTreeMap<JobId, u64>,
    next_run: u64,
    sink: Option<NotificationSink>,
    /// A read of the jobs is in flight; `recheck` asks for another after it.
    pub(crate) checking: bool,
    pub(crate) recheck: bool,
}

impl GenerationWatcher {
    pub fn set_sink(&mut self, sink: NotificationSink) {
        self.sink = Some(sink);
    }

    pub(crate) fn sink(&self) -> Option<NotificationSink> {
        self.sink.clone()
    }

    /// Starts watching an already accepted job.
    pub fn watch(&mut self, job: JobId, watched: WatchedJob) {
        let run = self.reserve(job.clone());
        self.accept(job, run, watched);
    }

    pub(crate) fn reserve(&mut self, job: JobId) -> u64 {
        self.next_run += 1;
        self.pending.insert(self.next_run, job);
        self.next_run
    }

    /// A delayed enqueue reply must not replace a newer accepted run.
    pub(crate) fn accept(&mut self, job: JobId, run: u64, watched: WatchedJob) -> bool {
        let expected = self.pending.remove(&run);
        if expected.as_ref() != Some(&job) {
            if let Some(expected) = expected {
                self.cleanup(&expected);
            }
            return false;
        }
        if self.latest.get(&job).is_some_and(|latest| *latest > run) {
            self.cleanup(&job);
            return false;
        }
        // A rerun can replace a watch before its final queue read returns.
        // Keep the earlier row's name without announcing that run.
        if let Some((_, previous)) = self.jobs.insert(job.clone(), (run, watched)) {
            self.remember_template(&job, &previous);
        }
        self.latest.insert(job, run);
        true
    }

    pub(crate) fn cancel_submission(&mut self, run: u64) {
        if let Some(job) = self.pending.remove(&run) {
            self.cleanup(&job);
        }
    }

    fn cleanup(&mut self, job: &JobId) {
        if !self.jobs.contains_key(job) && !self.pending.values().any(|pending| pending == job) {
            self.latest.remove(job);
        }
    }

    #[cfg(test)]
    pub(crate) fn is_watching(&self, job: &JobId) -> bool {
        self.jobs.contains_key(job)
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    pub(crate) fn get(&self, job: &JobId, run: u64) -> Option<&WatchedJob> {
        self.jobs
            .get(job)
            .filter(|(current, _)| *current == run)
            .map(|(_, watched)| watched)
    }

    pub(crate) fn snapshot(&self) -> Vec<(JobId, u64, WatchedJob)> {
        self.jobs
            .iter()
            .map(|(id, (run, watched))| (id.clone(), *run, watched.clone()))
            .collect()
    }

    pub(crate) fn finish(&mut self, job: &JobId, run: u64) -> Option<WatchedJob> {
        self.get(job, run)?;
        let (_, watched) = self.jobs.remove(job)?;
        self.cleanup(job);
        self.remember_template(job, &watched);
        Some(watched)
    }

    fn remember_template(&mut self, job: &JobId, watched: &WatchedJob) {
        if let GenerationTarget::Template { name, .. } = &watched.target
            && let Some(token) = &watched.generation_run
            && !token.is_empty()
        {
            self.recent_templates
                .push_front((job.clone(), token.clone(), name.clone()));
            // Keep the same number of receipts as the recent worker failures.
            self.recent_templates.truncate(20);
        }
    }

    pub(crate) fn template_name(
        &self,
        job_id: &str,
        source: TemplateRun<'_>,
    ) -> Option<&TemplateName> {
        if let Some(w) = self.watched(job_id)
            && let GenerationTarget::Template { name, .. } = &w.target
            && (matches!(source, TemplateRun::Progress)
                || w.generation_run
                    .as_deref()
                    .is_some_and(|run| source.matches(run)))
        {
            return Some(name);
        }
        self.recent_templates.iter().find_map(|(id, run, name)| {
            (id.as_str() == job_id && source.matches(run)).then_some(name)
        })
    }

    fn watched(&self, job_id: &str) -> Option<&WatchedJob> {
        self.jobs
            .iter()
            .find_map(|(id, (_, job))| (id.as_str() == job_id).then_some(job))
    }

    pub(crate) fn meeting_for(&self, job_id: &str) -> Option<&MeetingId> {
        self.watched(job_id).map(|job| &job.meeting_id)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use broscribe_core::schema::Meeting;
    use broscribe_platform::fakes::FakeProcessProbe;
    use gpui::{Entity, TestAppContext, VisualTestContext, WindowHandle};
    use serde_json::json;

    use super::*;
    use crate::jobs::{ProgressEvent, ProgressEventKind, WorkerBatch, WorkerMsg};
    use crate::state::{AppState, Route};
    use crate::views::meeting::MeetingView;
    use crate::views::person_picker::fixtures::{self, Synthetic};

    type Posted = Rc<RefCell<Vec<NotificationRequest>>>;

    /// Queues the meeting's summary job, has the app watch it as started
    /// by the user, then finishes it the way the worker does (publish,
    /// release, remove, report). Returns what was posted.
    fn run_summary(
        n: u32,
        fail_first: bool,
        app: &Entity<AppState>,
        lib: &Library,
        s: &Synthetic,
        posted: &Posted,
        cx: &mut TestAppContext,
    ) -> Vec<NotificationRequest> {
        let meeting = s.meeting.clone();
        let job = lib
            .write(|tx| {
                Queue::open(tx.root())?.enqueue(
                    tx,
                    ENRICH_KIND,
                    meeting.as_str(),
                    json!({ "meeting_id": meeting }),
                )
            })
            .unwrap();
        let baseline = lib
            .load_meeting(&meeting)
            .unwrap()
            .enrichment
            .map(|e| e.created_at);
        app.update(cx, |st, cx| {
            st.watch_generation(
                job.clone(),
                WatchedJob {
                    generation_run: None,
                    meeting_id: meeting.clone(),
                    target: GenerationTarget::Summary,
                    baseline,
                    failures_before: 0,
                },
                cx,
            )
        });
        cx.run_until_parked();
        assert!(posted.borrow().is_empty(), "nothing before the job ends");
        let queue = Queue::open(lib.root()).unwrap();
        if fail_first {
            // The first attempt fails; attempts are left, so the scheduler
            // runs it again: no notice, still watched.
            let lease = queue
                .claim(lib, &job, &FakeProcessProbe::new(4242))
                .unwrap()
                .unwrap();
            lease.fail(lib, "synthetic timeout").unwrap();
            lease.release(lib).unwrap();
            assert!(queue.get(&job).unwrap().is_claimable());
            report(
                app,
                &job,
                ProgressEventKind::JobFailed,
                Some("synthetic timeout"),
                cx,
            );
            app.read_with(cx, |st, _| assert!(st.generations().is_watching(&job)));
            assert!(
                posted.borrow().is_empty(),
                "a retried attempt is not the end"
            );
        }
        let lease = queue
            .claim(lib, &job, &FakeProcessProbe::new(4242))
            .unwrap()
            .unwrap();
        lease
            .commit(lib, JobState::Done, |tx, _| {
                let mut m: Meeting = tx.library().load_meeting(&meeting)?;
                m.enrichment = Some(
                    serde_json::from_value(json!({
                        "provider": "agent-a",
                        "created_at": format!("2026-11-15T00:0{n}:00Z"),
                        "summary": "Synthetic summary."
                    }))
                    .unwrap(),
                );
                tx.save_meeting(&m)
            })
            .unwrap();
        lease.release(lib).unwrap();
        lib.write(|tx| {
            Queue::open(tx.root())?.remove_finished(tx, ENRICH_KIND, &FakeProcessProbe::new(4242))
        })
        .unwrap();
        let mut batch = WorkerBatch::default();
        batch.push(WorkerMsg::Progress(ProgressEvent {
            event: ProgressEventKind::JobDone,
            job_id: Some(job.to_string()),
            kind: Some(ENRICH_KIND.into()),
            meeting_id: None,
            fraction: None,
            failure_attempt: None,
            message: None,
            retention_stop: None,
        }));
        app.update(cx, |st, cx| st.apply_worker_batch(batch, cx));
        cx.run_until_parked();
        app.read_with(cx, |st, _| assert!(!st.generations().is_watching(&job)));
        std::mem::take(&mut *posted.borrow_mut())
    }

    /// Reports one worker event for `job`.
    fn report(
        app: &Entity<AppState>,
        job: &JobId,
        event: ProgressEventKind,
        message: Option<&str>,
        cx: &mut TestAppContext,
    ) {
        let mut batch = WorkerBatch::default();
        batch.push(WorkerMsg::Progress(ProgressEvent {
            event,
            job_id: Some(job.to_string()),
            kind: Some(ENRICH_KIND.into()),
            meeting_id: None,
            fraction: None,
            failure_attempt: None,
            message: message.map(str::to_owned),
            retention_stop: None,
        }));
        app.update(cx, |st, cx| st.apply_worker_batch(batch, cx));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn an_attempt_the_scheduler_retries_is_not_announced_as_a_failure(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) =
            fixtures::state_with_cli(cx, dir.path(), dir.path().join("no-such-cli"));
        let posted: Posted = Rc::default();
        app.update(cx, |st, _| {
            let posted = posted.clone();
            st.set_generation_sink(Rc::new(move |notice, _, cx| {
                posted
                    .borrow_mut()
                    .push(notice.request_in(crate::i18n::locale(cx)))
            }))
        });
        let got = run_summary(1, true, &app, &lib, &s, &posted, cx);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(
            got[0].title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Summary Ready",
                "Summary ready"
            )
        );
    }

    /// The app's own sink posts a finished generation through the
    /// notification host while `AppState` is mid-update, without reading
    /// `AppState` again (a nested GPUI borrow panics).
    #[gpui::test]
    fn finished_generations_reach_the_notification_host(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) =
            fixtures::state_with_cli(cx, dir.path(), dir.path().join("no-such-cli"));
        let notifier = broscribe_platform::fakes::FakeNotifier::default();
        use broscribe_platform::system::NotificationDelivery;
        let host = cx.update(|cx| {
            let daemon = crate::daemon::DaemonClient::detached(
                crate::test_support::FakeTransport::no_calls(),
                cx,
            );
            crate::notify::NotificationHost::attach(
                daemon,
                Box::new(notifier.clone()),
                dir.path().into(),
                cx,
            )
        });
        host.update(cx, |host, _| host.follow_meeting_focus(&app));
        app.update(cx, |st, _| {
            st.attach_notifications(&host);
            st.set_generation_sink(crate::notify::NotificationHost::generation_sink(&host));
        });
        let unused: Posted = Rc::default();
        let title = lib.load_meeting(&s.meeting).unwrap().title.unwrap();
        for (run, delivery) in [
            (1, NotificationDelivery::Denied),
            (2, NotificationDelivery::Pending),
        ] {
            *notifier.delivery.lock().unwrap() = Some(delivery);
            app.update(cx, |st, cx| {
                let mut config = st.config().clone();
                config.notifications.sound = false;
                config.notifications.show_meeting_title = true;
                st.set_config(config, cx);
            });
            cx.update(|cx| i18n::apply_locale(Locale::EnUs, cx));
            assert!(run_summary(run, false, &app, &lib, &s, &unused, cx).is_empty());
            let posted = notifier.actions.lock().unwrap().last().unwrap().clone();
            assert!(posted.id.starts_with("generation-"));
            assert!(!posted.sound, "the switches came with the request");
            assert!(posted.body.contains(&title));
            let pending = delivery == NotificationDelivery::Pending;
            host.read_with(cx, |host, _| {
                assert_eq!(host.fallbacks().contains_key(&posted.id), !pending);
            });
            cx.update(|cx| i18n::apply_locale(Locale::FrFr, cx));
            let mut expected = posted.clone();
            if pending {
                expected.title =
                    i18n::t_in(Locale::FrFr, Key::FeedbackGenerationNotifySummaryReady).into();
                expected.body = i18n::fmt_in(
                    Locale::FrFr,
                    Key::FeedbackGenerationNotifySummaryReadyBody,
                    &[("meeting", &title)],
                );
            }
            assert!(notifier.actions.lock().unwrap().last() == Some(&expected));
            app.update(cx, |st, cx| {
                if pending {
                    // A callback already queued when the preference changes
                    // must not remove the redacted fallback.
                    assert!(notifier.act(&posted.id, "__delivered"));
                }
                let mut config = st.config().clone();
                config.notifications.show_meeting_title = false;
                st.set_config(config, cx);
            });
            cx.run_until_parked();
            if pending {
                assert!(
                    !notifier.act(&posted.id, "__delivered"),
                    "the pending post was not withdrawn"
                );
            }
            for locale in Locale::ALL {
                cx.update(|cx| i18n::apply_locale(locale, cx));
                host.read_with(cx, |host, cx| {
                    let stored = &host.fallbacks()[&posted.id];
                    assert!(!stored.body.contains(&title));
                    let notice = host.display_notice(stored, i18n::locale(cx));
                    assert_eq!(notice.id, posted.id);
                    assert_eq!(notice.meeting_id.as_deref(), Some(s.meeting.as_str()));
                    assert!(
                        notice
                            .body
                            .contains(i18n::t_in(locale, Key::CommonUntitledMeeting)),
                        "{}",
                        notice.body
                    );
                });
            }
            host.update(cx, |host, cx| host.dismiss_local(&posted.id, cx));
        }
        assert_eq!(notifier.actions.lock().unwrap().len(), 2);
    }

    fn activate(window: WindowHandle<MeetingView>, cx: &mut TestAppContext) {
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| cx.active_window()), Some(window.into()));
    }

    #[gpui::test]
    fn finished_generations_notify_unless_the_meeting_is_in_view(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (app, lib, s) =
            fixtures::state_with_cli(cx, dir.path(), dir.path().join("no-such-cli"));
        let posted: Posted = Rc::default();
        app.update(cx, |st, _| {
            let posted = posted.clone();
            st.set_generation_sink(Rc::new(move |notice, _, cx| {
                posted
                    .borrow_mut()
                    .push(notice.request_in(crate::i18n::locale(cx)))
            }))
        });
        let id = s.meeting.clone();
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        let window = cx.add_window({
            let app = app.clone();
            let id = id.clone();
            move |window, cx| MeetingView::new(app, id, window, cx)
        });
        cx.run_until_parked();

        // Shown and focused: the panel updates, nothing is posted.
        activate(window, cx);
        assert!(run_summary(1, false, &app, &lib, &s, &posted, cx).is_empty());

        // Shown but another app is in front: notified.
        VisualTestContext::from_window(window.into(), cx).deactivate_window();
        let got = run_summary(2, false, &app, &lib, &s, &posted, cx);
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Summary Ready",
                "Summary ready"
            )
        );
        assert_eq!(got[0].meeting_id.as_deref(), Some(id.as_str()));
        assert!(got[0].actions.is_empty());

        // Focused again but the user navigated away: notified.
        activate(window, cx);
        app.update(cx, |st, cx| st.navigate(Route::Meetings, cx));
        assert_eq!(run_summary(3, false, &app, &lib, &s, &posted, cx).len(), 1);

        // Back on the meeting, then its window is closed (the view is
        // dropped): notified.
        app.update(cx, |st, cx| st.open_meeting(id.clone(), cx));
        assert!(run_summary(4, false, &app, &lib, &s, &posted, cx).is_empty());
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        assert_eq!(run_summary(5, false, &app, &lib, &s, &posted, cx).len(), 1);
    }

    fn finished_outcome(
        target: &GenerationTarget,
        baseline: Option<DateTime<FixedOffset>>,
        created: Option<DateTime<FixedOffset>>,
        failure: Option<String>,
    ) -> Outcome {
        finished_result(baseline, created, || {
            failure.unwrap_or_else(|| missing_result_in(Locale::EnUs, target))
        })
    }

    #[test]
    fn outcomes_and_notifications() {
        let m = MeetingId::parse("m-0000a1").unwrap();
        let at: DateTime<FixedOffset> = "2026-11-15T10:00:00+00:00".parse().unwrap();
        let later: DateTime<FixedOffset> = "2026-11-15T10:05:00+00:00".parse().unwrap();
        let summary = GenerationTarget::Summary;
        assert_eq!(
            finished_outcome(&summary, Some(at), Some(later), None),
            Outcome::Ready
        );
        assert_eq!(
            finished_outcome(&summary, None, Some(at), Some("x".into())),
            Outcome::Ready
        );
        match finished_outcome(&summary, Some(at), Some(at), None) {
            Outcome::Failed(text) => assert!(text.contains("without a new summary"), "{text}"),
            other => panic!("{other:?}"),
        }
        let bant = GenerationTarget::Template {
            id: "synthetic-bant".into(),
            name: "Synthetic BANT".into(),
        };
        assert_eq!(
            finished_outcome(&bant, None, None, Some("provider said no".into())),
            Outcome::Failed("provider said no".into())
        );
        assert_ne!(summary.job_id(&m), bant.job_id(&m));

        let watched = WatchedJob {
            generation_run: None,
            meeting_id: m.clone(),
            target: bant.clone(),
            baseline: None,
            failures_before: 0,
        };
        let ready = notification(&watched, Some("Synthetic sync"), &Outcome::Ready, true);
        let hidden = notification(&watched, Some("Synthetic sync"), &Outcome::Ready, false);
        assert!(!hidden.body.contains("Synthetic sync"));
        assert!(hidden.body.contains("Untitled meeting"));
        assert_eq!(
            ready.title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Template Result Ready",
                "Template result ready"
            )
        );
        assert_eq!(
            ready.body,
            "The “Synthetic BANT” result for “Synthetic sync” is ready."
        );
        assert_eq!(ready.meeting_id.as_deref(), Some(m.as_str()));
        assert!(ready.actions.is_empty());
        let failed = notification(&watched, None, &Outcome::Failed("boom".into()), true);
        assert_eq!(
            failed.title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Template Result Not Generated",
                "Template result not generated"
            )
        );
        assert_eq!(
            failed.body,
            "BroScribe couldn't run “Synthetic BANT” for “Untitled meeting”. Boom."
        );
        let transcript_changed = notification(
            &watched,
            None,
            &Outcome::Failed(broscribe_core::publication::TRANSCRIPT_CHANGED.into()),
            true,
        );
        assert_eq!(
            transcript_changed.body,
            "BroScribe couldn't run “Synthetic BANT” for “Untitled meeting”. The transcript changed. Run the template again."
        );
        assert_eq!(ready.id, failed.id);
        assert_eq!(ready.id, format!("generation-{m}-template-synthetic-bant"));
        // An unknown cause says what to do, never "unknown error".
        let unknown = notification(&watched, None, &Outcome::Failed(String::new()), true);
        assert_eq!(
            unknown.body,
            "BroScribe couldn't run “Synthetic BANT” for “Untitled meeting”. Open the meeting to try again."
        );
        let watched_summary = WatchedJob {
            target: summary,
            ..watched.clone()
        };
        let ready_summary = notification(
            &watched_summary,
            Some("Synthetic sync"),
            &Outcome::Ready,
            true,
        );
        assert_eq!(
            ready_summary.title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Summary Ready",
                "Summary ready"
            )
        );
        assert_eq!(
            ready_summary.body,
            "The summary, decisions and action items for “Synthetic sync” are ready."
        );
        assert_eq!(ready_summary.id, format!("generation-{m}-summary"));
        let failed_summary = notification(
            &watched_summary,
            Some("Synthetic sync"),
            &Outcome::Failed("Try another provider.".into()),
            true,
        );
        assert_eq!(
            failed_summary.title,
            broscribe_platform_native::NativePlatform::notification_title(
                "Summary Not Generated",
                "Summary not generated"
            )
        );
        assert_eq!(
            failed_summary.body,
            "BroScribe couldn't generate the summary for “Synthetic sync”. Try another provider."
        );
        assert_eq!(failed_summary.id, ready_summary.id);

        let job = bant.job_id(&m);
        let mut watcher = GenerationWatcher::default();
        watcher.watch(job.clone(), watched);
        assert!(!TemplateRun::Failure(Some("queue::time:1")).matches(""));
        assert_eq!(
            watcher
                .template_name(job.as_str(), TemplateRun::Progress)
                .map(|name| name.text_in(Locale::EnUs)),
            Some("Synthetic BANT")
        );
        let run = watcher.snapshot()[0].1;
        assert!(watcher.finish(&job, run).is_some());
        assert!(watcher.is_empty());
    }
}

/// WRT-04: a generation's stored error (the queue's record or a job
/// event's message) is said in words: never its path, its provider's
/// words, the system's error or its own prefix.
#[cfg(test)]
mod stored_error_tests {
    use super::*;

    #[test]
    fn localized_generation_notices_hide_private_causes_and_titles() {
        let watched = WatchedJob {
            generation_run: None,
            meeting_id: MeetingId::parse("m-000001").unwrap(),
            target: GenerationTarget::Template {
                id: "synthetic".into(),
                name: "Synthetic {meeting}".into(),
            },
            baseline: None,
            failures_before: 0,
        };
        let raw = "inference error: /private/synthetic-reply (inference)";
        let id = notification(&watched, None, &Outcome::Ready, false).id;
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            for (cause, key) in [
                (
                    generation_recovery_in(locale, raw, watched.target.kind()),
                    Key::FeedbackGenerationAiUnusable,
                ),
                (
                    generation_cause_in(locale, "unrecognized /private/synthetic-reply"),
                    Key::FeedbackGenerationUnknown,
                ),
                (String::new(), Key::FeedbackGenerationNotifyRetry),
            ] {
                let notice = notification_in(
                    locale,
                    &watched,
                    Some("Private meeting"),
                    &Outcome::Failed(cause),
                    false,
                );
                assert_eq!(notice.id, id);
                assert!(
                    notice
                        .body
                        .contains(i18n::t_in(locale, Key::CommonUntitledMeeting))
                );
                assert!(notice.body.contains("Synthetic {meeting}"));
                assert!(notice.body.ends_with(i18n::t_in(locale, key)));
                for hidden in [
                    "Private meeting",
                    "synthetic-reply",
                    "/private",
                    "inference",
                ] {
                    assert!(!notice.body.contains(hidden));
                }
            }
        }
    }

    #[test]
    fn stored_errors_are_said_in_words() {
        const PRIVATE: &str = "/Users/synthetic-private/Library/BroScribe/meetings/zq5";
        // Win32 and POSIX assign different numbers to the same error kinds.
        let denied = std::io::Error::from_raw_os_error(if cfg!(windows) { 5 } else { 13 });
        let disk_full = std::io::Error::from_raw_os_error(if cfg!(windows) { 112 } else { 28 });
        for (stored, words) in [
            (String::new(), ""),
            (
                format!("inference error: synthetic-zq5 returned {PRIVATE}/reply (x)"),
                AI_UNUSABLE,
            ),
            (
                "schema error: synthetic-zq5: the reply is not JSON".to_owned(),
                AI_UNUSABLE,
            ),
            (format!("decode error: {PRIVATE}/reply"), AI_UNUSABLE),
            (
                format!("{PRIVATE}/meeting.json: {disk_full}"),
                "BroScribe couldn't read or write a file.",
            ),
            (
                format!("{PRIVATE}/meeting.json: {denied}"),
                "BroScribe isn't allowed to open it.",
            ),
            (
                broscribe_core::publication::stale_transcript().to_string(),
                "The transcript changed. Summarise again.",
            ),
            (
                broscribe_core::publication::stale_translation().to_string(),
                "The transcript changed. Translate again.",
            ),
            (
                {
                    let error = broscribe_core::publication::stale_translation();
                    format!("{error} ({})", error.code())
                },
                "The transcript changed. Translate again.",
            ),
            (
                Error::ConsentRequired(
                    broscribe_core::publication::PROVIDER_APPROVAL_CHANGED.into(),
                )
                .to_string(),
                "Provider approval changed. Review the provider before running again.",
            ),
            (format!("not found: {PRIVATE}"), "It no longer exists."),
            (
                "consent required: synthetic-zq5 is not enabled".to_owned(),
                "The provider isn't turned on.",
            ),
            (
                format!("model missing: {PRIVATE}/model.onnx"),
                "A model it needs isn't installed.",
            ),
            (
                format!("invalid input: {PRIVATE}/template.md: the body is empty"),
                "template.md: the body is empty.",
            ),
            (
                format!("invalid input: {PRIVATE}/config.toml: TOML parse error at line 2"),
                crate::jobs::SETTINGS_FILE_UNREADABLE,
            ),
            (
                "interrupted".to_owned(),
                "It was stopped before it finished.",
            ),
            (
                "enrichment of m-0000a1 was interrupted; nothing was saved".to_owned(),
                "It was stopped before it finished. Nothing was saved.",
            ),
            (
                "worker crashed".to_owned(),
                "BroScribe's background worker stopped unexpectedly.",
            ),
            (
                "worker exhausted its attempts".to_owned(),
                "Every attempt stopped unexpectedly.",
            ),
            (
                broscribe_core::queue::REVOKED.to_owned(),
                "Its meeting was deleted.",
            ),
            (
                format!("synthetic provider said zq5 at {PRIVATE}"),
                SOMETHING_WRONG,
            ),
        ] {
            let text = generation_cause(&stored);
            assert_eq!(text, words, "{stored}");
            for raw in ["synthetic-private", "zq5", "os error", "error:", "/Users"] {
                assert!(!text.contains(raw), "{raw} shown for {stored}: {text}");
            }
        }
        assert_eq!(
            generation_recovery(
                broscribe_core::publication::TRANSCRIPT_CHANGED,
                ActivityKind::Summary
            ),
            broscribe_core::publication::TRANSCRIPT_CHANGED
        );
        assert_eq!(
            generation_recovery(
                broscribe_core::publication::TRANSCRIPT_CHANGED,
                ActivityKind::Template
            ),
            "The transcript changed. Run the template again."
        );
        assert_eq!(
            generation_recovery(
                broscribe_core::publication::TRANSCRIPT_CHANGED,
                ActivityKind::Translation
            ),
            broscribe_core::publication::TRANSLATION_TRANSCRIPT_CHANGED
        );
    }
}

#[cfg(test)]
mod submission_tests {
    use super::*;

    fn watched() -> WatchedJob {
        WatchedJob {
            generation_run: None,
            meeting_id: MeetingId::parse("m-000001").unwrap(),
            target: GenerationTarget::Summary,
            baseline: None,
            failures_before: 0,
        }
    }

    #[test]
    fn a_previous_completion_cannot_finish_a_new_run_of_the_same_job() {
        let mut watcher = GenerationWatcher::default();
        let template = |token: &str, name| WatchedJob {
            generation_run: Some(token.to_owned()),
            target: GenerationTarget::Template {
                id: "meeting-notes".into(),
                name,
            },
            ..watched()
        };
        let builtin = TemplateName::Builtin {
            key: Key::TemplatesBuiltinNotes,
            source: "Meeting notes".into(),
        };
        let original = template("earlier", builtin.clone());
        let job = original.target.job_id(&original.meeting_id);
        let first = watcher.reserve(job.clone());
        assert!(watcher.accept(job.clone(), first, original));
        let second = watcher.reserve(job.clone());
        let custom = TemplateName::from("Meeting notes");
        assert!(watcher.accept(job.clone(), second, template("later", custom.clone())));
        assert!(watcher.finish(&job, first).is_none());
        assert!(watcher.is_watching(&job));
        // A cached row or failure may remain visible while the next run
        // uses an override with the same spelling.
        for source in [
            TemplateRun::Queue(Some("earlier")),
            TemplateRun::Failure(Some("queue:earlier:time:1")),
        ] {
            assert_eq!(watcher.template_name(job.as_str(), source), Some(&builtin));
        }
        assert_eq!(
            watcher.template_name(job.as_str(), TemplateRun::Progress),
            Some(&custom)
        );
        assert!(watcher.finish(&job, second).is_some());
    }

    #[test]
    fn a_delayed_enqueue_reply_cannot_resurrect_a_finished_newer_run() {
        let mut watcher = GenerationWatcher::default();
        let watched = watched();
        let job = watched.target.job_id(&watched.meeting_id);
        let first = watcher.reserve(job.clone());
        let second = watcher.reserve(job.clone());
        assert!(watcher.accept(job.clone(), second, watched.clone()));
        assert!(watcher.finish(&job, second).is_some());
        assert!(!watcher.accept(job, first, watched));
        assert!(watcher.is_empty());
    }

    #[test]
    fn a_refused_new_request_does_not_hide_an_earlier_accepted_job() {
        let mut watcher = GenerationWatcher::default();
        let watched = watched();
        let job = watched.target.job_id(&watched.meeting_id);
        let first = watcher.reserve(job.clone());
        let second = watcher.reserve(job.clone());
        watcher.cancel_submission(second);
        assert!(watcher.accept(job.clone(), first, watched));
        assert!(watcher.finish(&job, first).is_some());
    }

    #[test]
    fn notification_reader_skips_queue_rank_scan_while_interactive_read_keeps_position() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let queue = Queue::open(lib.root()).unwrap();
        let meeting = lib.new_meeting_id().unwrap();
        let job = lib
            .write(|tx| {
                for i in 0..3 {
                    queue.enqueue(tx, "import", &format!("ahead-{i}"), serde_json::json!({}))?;
                }
                let job = queue.enqueue(
                    tx,
                    ENRICH_KIND,
                    meeting.as_str(),
                    serde_json::json!({ "provider": "local", "model": "synthetic" }),
                )?;
                let mut stored = queue.get(&job)?;
                stored.generation_run = Some("run-1".into());
                broscribe_core::fsutil::write_json_atomic(
                    &queue.job_dir(&job).join(broscribe_core::queue::JOB_JSON),
                    &stored,
                )?;
                Ok(job)
            })
            .unwrap();

        // Interactive read keeps the exact jobs-ahead count and pending details.
        let interactive = read_job(
            &lib,
            &job,
            &meeting,
            &GenerationTarget::Summary,
            Some("run-1"),
        )
        .unwrap();
        match interactive {
            JobRead::Pending(pending) => {
                assert!(!pending.running);
                assert_eq!(pending.ahead, 3);
                assert_eq!(pending.provider.as_deref(), Some("local"));
                assert_eq!(pending.model.as_deref(), Some("synthetic"));
            }
            other => panic!("expected Pending, got {other:?}"),
        }

        // Notification read returns Pending without needing queue ranks, while
        // still validating generation_run and cancellation.
        let mut batch = GenerationBatchReader::new(&lib);
        let (read, title) =
            batch.read_for_notification(&job, &meeting, &GenerationTarget::Summary, Some("run-1"));
        assert_eq!(read.unwrap(), NotificationJobRead::Pending);
        assert_eq!(title, None);
        let (read, title) =
            batch.read_for_notification(&job, &meeting, &GenerationTarget::Summary, Some("run-0"));
        assert_eq!(read.unwrap(), NotificationJobRead::Superseded);
        assert_eq!(title, None);
    }
}
