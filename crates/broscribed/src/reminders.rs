//! The agent's notification scheduler (design §4, Notifications): calendar
//! lead reminders with a Record button, the long-recording reminder, the
//! low-disk warning while recording (always on), and the daily digests of
//! voices waiting and of Me's actions due or overdue.
//!
//! Every reminder fires at most once per key. The keys (watermarks) live in
//! `<data_dir>/notification-state.json`, written atomically, so an agent
//! restart never repeats one. Each pass is bounded: the calendar read is the
//! local cache only, and the digests query the index at most hourly and only
//! until they fire for the day.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use broscribe_core::calendar::EventRecordingPolicy;
use broscribe_core::config::{Config, LONG_RECORDING_S, NotificationsSettings};
use broscribe_integrations::CalendarEvent;
use broscribe_ipc::{
    Event, IpcError, NoticeKind, NotificationButton, NotificationRequest, RecordStartParams,
    RecordingStatus, SessionStatus,
};
use chrono::{DateTime, Days, Local, NaiveDate, TimeDelta, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::daemon::{Shared, config_or_default_shared, lock};
use crate::integrations::CalendarRead;

/// Watermarks of fired reminders inside the data folder.
pub const STATE_FILE: &str = "notification-state.json";
/// A calendar reminder still fires this long after its due time (a pass that
/// ran late, an agent that just started).
const CALENDAR_GRACE: TimeDelta = TimeDelta::minutes(2);
/// Record on a calendar reminder works until this long after the start (or
/// the event's end, if sooner); the agent withdraws it then.
const REMINDER_VALID: TimeDelta = TimeDelta::minutes(15);
/// Calendar watermarks are kept this long after the event's start.
const CALENDAR_KEEP: TimeDelta = TimeDelta::days(1);
/// Recording sessions remembered for the long-recording reminder.
const LONG_RECORDINGS_KEPT: usize = 32;
/// Local hour from which the daily digests may fire.
const DIGEST_HOUR: u32 = 9;
/// A digest with nothing to report is checked again after this long.
const DIGEST_RECHECK: Duration = Duration::from_secs(60 * 60);
/// How far back the actions digest looks for days it missed.
const ACTIONS_LOOKBACK: Days = Days::new(14);
/// The low-disk warning re-arms once free space is this far above the
/// capture warning threshold (hysteresis against flapping)...
const DISK_REARM_BYTES: u64 = 256 * 1024 * 1024;
/// ...and the journal headroom this far above its warning threshold.
const DISK_REARM_HEADROOM_S: f64 = 10.0 * 60.0;
/// Prefix of calendar reminder notification IDs.
pub const CALENDAR_REMINDER_PREFIX: &str = "calendar-reminder-";

/// Persisted watermarks; unknown or missing fields read as empty.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Watermarks {
    /// `<event id>|<start unix>|<lead minutes>` → the occurrence's start.
    calendar: BTreeMap<String, DateTime<Utc>>,
    /// Recording sessions that got the long-recording reminder, oldest first.
    long_recording: VecDeque<String>,
    /// The low-disk warnings of the latest recording session that had one.
    disk_low: Option<DiskLow>,
    /// Local dates the digests fired on.
    voices_on: Option<NaiveDate>,
    actions_on: Option<NaiveDate>,
}

/// A recording session's low-disk crossings: each one is its own
/// notification ID, so a warning after recovery is never taken for a
/// replay of the first.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct DiskLow {
    session: String,
    crossings: u32,
    /// The last crossing's warning fired and free space has not recovered.
    fired: bool,
}

/// The scheduler's state: persisted watermarks plus in-memory throttles.
pub(crate) struct Reminders {
    path: PathBuf,
    marks: Watermarks,
    voices_checked: Option<Instant>,
    actions_checked: Option<Instant>,
}

impl Reminders {
    /// Reads the watermarks; an unreadable file starts empty (a reminder may
    /// then repeat once, never go missing).
    pub(crate) fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(STATE_FILE);
        let marks = match broscribe_core::fsutil::read_json(&path) {
            Ok(marks) => marks,
            Err(broscribe_core::Error::NotFound(_)) => Watermarks::default(),
            Err(error) => {
                tracing::warn!(code = error.code(), "notification watermarks unreadable");
                Watermarks::default()
            }
        };
        Self {
            path,
            marks,
            voices_checked: None,
            actions_checked: None,
        }
    }

    fn save(&self) {
        if let Err(error) = broscribe_core::fsutil::write_json_atomic(&self.path, &self.marks) {
            tracing::warn!(code = error.code(), "saving notification watermarks");
        }
    }
}

/// A calendar reminder waiting for Record, bound to the profile, library
/// and occurrence it was posted for.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CalendarReminder {
    pub data_dir: PathBuf,
    pub library: PathBuf,
    pub event_id: String,
    pub title: Option<String>,
    pub app: Option<String>,
    pub start: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// One pass, on a blocking thread.
pub(crate) fn tick(s: &Arc<Shared>) {
    let config = config_or_default_shared(&s.cfg.data_dir);
    let settings = &config.notifications;
    let now = Utc::now();
    withdraw_stale(s, now);
    calendar(s, settings, now);
    long_recording(s, settings);
    rearm_disk(s);
    digests(s, &config, Local::now());
}

/// Runs [`tick`] every `every` until shutdown, once startup recovery ended.
pub(crate) async fn run(s: Arc<Shared>, every: Duration) {
    loop {
        tokio::select! {
            () = s.shutdown.wait() => return,
            () = tokio::time::sleep(every) => {}
        }
        if s.startup_pending() {
            continue;
        }
        let shared = Arc::clone(&s);
        let _ = tokio::task::spawn_blocking(move || tick(&shared)).await;
    }
}

/// Withdraws calendar reminders that expired or that a recording made moot.
fn withdraw_stale(s: &Shared, now: DateTime<Utc>) {
    let capturing = s.capturing();
    withdraw(s, |reminder| capturing || now >= reminder.expires_at);
}

/// Withdraws every waiting calendar reminder: a recording just started.
pub(crate) fn withdraw_all(s: &Shared) {
    withdraw(s, |_| true);
}

fn withdraw(s: &Shared, mut stale: impl FnMut(&CalendarReminder) -> bool) {
    for id in s.retain_calendar_reminders(|reminder| !stale(reminder)) {
        s.bus.publish(Event::NotificationDismissed { id });
    }
}

/// A meeting a reminder is due for.
#[derive(Debug, PartialEq)]
struct Due<'a> {
    event: &'a CalendarEvent,
    /// Its event IDs ([`CalendarRead::ids`]).
    ids: Vec<String>,
}

impl Due<'_> {
    /// The watermarks of a reminder `lead` minutes ahead, one per ID.
    fn keys(&self, lead: u8) -> impl Iterator<Item = String> {
        let start = self.event.start.timestamp();
        self.ids
            .iter()
            .map(move |id| format!("{id}|{start}|{lead}"))
    }
}

/// The copy that speaks for every copy of an occurrence: one naming the app, if
/// any does. `None` when copies disagree on the app or the times, or none is left.
fn agreed_copy<'a>(events: &'a [CalendarEvent], event_id: &str) -> Option<&'a CalendarEvent> {
    let mut copies = events
        .iter()
        .filter(|event| event.recording_policy_id().as_deref() == Some(event_id));
    let mut agreed = copies.next()?;
    for copy in copies {
        if (copy.start, copy.end) != (agreed.start, agreed.end)
            || (copy.app.is_some() && agreed.app.is_some() && copy.app != agreed.app)
        {
            return None;
        }
        if agreed.app.is_none() && copy.app.is_some() {
            agreed = copy;
        }
    }
    Some(agreed)
}

/// The meetings due at `now`: from `lead` minutes before the start to
/// [`CALENDAR_GRACE`] after it (never past the end), one per occurrence and
/// start, never one already fired or whose copies disagree. Marks them as
/// fired under every ID, also when one of its IDs already was.
fn due<'a>(
    read: &'a CalendarRead,
    lead: u8,
    now: DateTime<Utc>,
    fired: &mut BTreeMap<String, DateTime<Utc>>,
) -> Vec<Due<'a>> {
    let lead_delta = TimeDelta::minutes(i64::from(lead));
    let mut out: Vec<Due<'a>> = Vec::new();
    for event in &read.cache.events {
        if event.end <= event.start
            || now < event.start - lead_delta
            || now >= (event.start + CALENDAR_GRACE).min(event.end)
        {
            continue;
        }
        let Some(event_id) = event.recording_policy_id() else {
            continue;
        };
        let ids = read.ids(&event_id);
        if out.iter().any(|due| due.ids == ids) {
            continue;
        }
        let Some(event) = agreed_copy(&read.cache.events, &event_id) else {
            continue;
        };
        let due = Due { event, ids };
        let repeated = due.keys(lead).any(|key| fired.contains_key(&key));
        fired.extend(due.keys(lead).map(|key| (key, event.start)));
        if !repeated {
            out.push(due);
        }
    }
    out
}

fn calendar(s: &Shared, settings: &NotificationsSettings, now: DateTime<Utc>) {
    let Some(lead) = settings.calendar_lead_minutes else {
        return;
    };
    let read = match crate::integrations::cached_calendars(s, false) {
        Ok((read, _)) => read,
        Err(error) => {
            tracing::warn!(code = %error.code, "calendar reminders: cache unavailable");
            return;
        }
    };
    // Claim the due keys first; the watermark mutex is a leaf, never held
    // while another lock is taken.
    let due = {
        let mut reminders = lock(&s.reminders);
        let before_len = reminders.marks.calendar.len();
        reminders
            .marks
            .calendar
            .retain(|_, start| now < *start + CALENDAR_KEEP);
        let kept = reminders.marks.calendar.len();
        let due = due(&read, lead, now, &mut reminders.marks.calendar);
        let changed = kept != before_len || reminders.marks.calendar.len() != kept;
        if changed {
            reminders.save();
        }
        due
    };
    for due in due {
        // Decide once per due key. Recheck the policy if the user presses Record.
        if s.capturing()
            || s.has_detection_ask()
            || check_reminder_policy(s, &due.ids, due.event.app.as_deref(), read.incomplete)
                .is_err()
        {
            continue;
        }
        let reminder = CalendarReminder {
            data_dir: s.cfg.data_dir.clone(),
            library: s.lib.root().to_owned(),
            event_id: due.ids[0].clone(),
            title: due.event.title.clone(),
            app: due.event.app.clone(),
            start: due.event.start,
            expires_at: (due.event.start + REMINDER_VALID).min(due.event.end),
        };
        let app_name = due.event.app.as_deref().and_then(|app| {
            crate::daemon::meeting_app_name(
                s,
                &RecordStartParams {
                    app: Some(app.to_owned()),
                    ..Default::default()
                },
            )
        });
        let notice = calendar_notice(&reminder, lead, app_name.as_deref(), settings, now);
        let hidden = NotificationsSettings {
            show_meeting_title: false,
            ..settings.clone()
        };
        let untitled = Some(calendar_notice(
            &reminder,
            lead,
            app_name.as_deref(),
            &hidden,
            now,
        ))
        .filter(|untitled| *untitled != notice);
        s.remind_calendar(notice, untitled, reminder);
    }
}

/// Use the same rule when posting a reminder and when Record is pressed.
/// Only an explicit choice with a complete calendar read can lift app Off.
fn check_reminder_policy(
    s: &Shared,
    ids: &[String],
    app: Option<&str>,
    incomplete: bool,
) -> Result<(), IpcError> {
    let choice = crate::calendar::read_policy(s, ids).map_err(|_| {
        IpcError::new(
            "event_policy_unavailable",
            "BroScribe couldn't check this meeting's recording choice. Start the recording yourself.",
        )
    })?;
    if choice.is_some_and(|c| c.policy == EventRecordingPolicy::Never) {
        return Err(IpcError::new(
            "event_not_recorded",
            "This meeting is set to Don’t record. Start the recording yourself.",
        ));
    }
    if (incomplete || !choice.is_some_and(|c| c.explicit_override)) && app_off(s, app) {
        return Err(IpcError::new(
            "app_not_recorded",
            "This meeting's app is set to Don’t record. Start the recording yourself.",
        ));
    }
    Ok(())
}

/// The meeting app is set to "Don't record".
fn app_off(s: &Shared, app: Option<&str>) -> bool {
    app.is_some_and(|app| {
        lock(&s.detector)
            .as_ref()
            .and_then(|detector| detector.configured_policy(app))
            == Some(broscribe_detect::Policy::Off)
    })
}

/// The reminder's occurrence as the calendar cache has it now: same
/// occurrence and start, still naming the app the reminder showed, not yet
/// ended, its copies agreeing.
/// A cancelled occurrence has left the cache; a moved one starts elsewhere.
fn current_occurrence<'a>(
    read: &'a CalendarRead,
    reminder: &CalendarReminder,
    now: DateTime<Utc>,
) -> Option<&'a CalendarEvent> {
    agreed_copy(&read.cache.events, &read.ids(&reminder.event_id)[0]).filter(|event| {
        event.start == reminder.start
            && (reminder.app.is_none() || event.app == reminder.app)
            && now < event.end
            && event.end > event.start
    })
}

fn calendar_notice(
    reminder: &CalendarReminder,
    lead: u8,
    app_name: Option<&str>,
    settings: &NotificationsSettings,
    now: DateTime<Utc>,
) -> NotificationRequest {
    let title = broscribe_ipc::recording_words::visible_meeting_title(
        reminder.title.as_deref(),
        settings.show_meeting_title,
    );
    let what = match title {
        Some(title) => format!("“{title}”"),
        None => "A calendar meeting".to_owned(),
    };
    let minutes = (reminder.start - now)
        .num_minutes()
        .clamp(0, i64::from(lead)) as u8;
    let when = match minutes {
        0 => "is starting".to_owned(),
        _ => format!("starts in {minutes} min"),
    };
    let place = app_name.map_or_else(String::new, |app| format!(" in {app}"));
    NotificationRequest {
        notice: Some(NoticeKind::CalendarReminder {
            title: title.map(str::to_owned),
            app: app_name.map(str::to_owned),
            minutes,
        }),
        id: format!(
            "{CALENDAR_REMINDER_PREFIX}{}|{}",
            reminder.event_id,
            reminder.start.timestamp()
        ),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Meeting Starting",
            "Meeting starting",
        ),
        body: format!("{what} {when}{place}."),
        // Never Record + Ignore: that pair is a detection ask.
        actions: vec![
            NotificationButton {
                id: "record".into(),
                label: "Record".into(),
            },
            NotificationButton {
                id: "dismiss".into(),
                label: "Dismiss".into(),
            },
        ],
        meeting_id: None,
    }
}

/// Checks a Record answer to `reminder` again and gives the start it makes.
/// A reminder of another profile or library, an expired one, one answered
/// while something records or starts, one whose occurrence was cancelled,
/// moved or no longer names the same app in the calendar cache, or one whose
/// effective policy is now "Don't record" starts nothing. Install and maintenance holds are checked by the
/// start itself. Reads the calendar cache: call it off the async runtime.
pub(crate) fn admit_reminder_start(
    s: &Shared,
    reminder: &CalendarReminder,
    now: DateTime<Utc>,
) -> Result<RecordStartParams, IpcError> {
    if !broscribe_platform::same_path(&reminder.data_dir, &s.cfg.data_dir)
        || !broscribe_platform::same_path(&reminder.library, s.lib.root())
    {
        return Err(IpcError::new(
            "library_changed",
            "This reminder belongs to another library. Start the recording yourself.",
        ));
    }
    if now >= reminder.expires_at {
        return Err(IpcError::new(
            "reminder_expired",
            "This meeting reminder expired. Start the recording yourself.",
        ));
    }
    if s.capturing() {
        return Err(IpcError::new(
            IpcError::RECORDING_ACTIVE,
            "BroScribe is already recording.",
        ));
    }
    let read = crate::integrations::cached_calendars(s, false)
        .map_err(|_| {
            IpcError::new(
                "calendar_unavailable",
                "BroScribe couldn't check this meeting in your calendar. Start the recording yourself.",
            )
        })?
        .0;
    let Some(event) = current_occurrence(&read, reminder, now) else {
        return Err(IpcError::new(
            "event_changed",
            "This meeting was cancelled or changed. Start the recording yourself.",
        ));
    };
    let ids = read.ids(&reminder.event_id);
    check_reminder_policy(s, &ids, event.app.as_deref(), read.incomplete)?;
    Ok(RecordStartParams {
        title: event.title.clone(),
        app: event.app.clone(),
        // A calendar title, not one the user typed.
        title_detected: event.title.is_some(),
        ..Default::default()
    })
}

/// The reminder once a running recording's time (pauses excluded) passes
/// [`LONG_RECORDING_S`], once per recording session.
fn long_recording(s: &Shared, settings: &NotificationsSettings) {
    if !settings.long_recording_reminder {
        return;
    }
    let Some((session, status)) = s.recording_status() else {
        return;
    };
    if !long_recording_due(&status) {
        return;
    }
    let mut reminders = lock(&s.reminders);
    if reminders.marks.long_recording.contains(&session) {
        return;
    }
    reminders.marks.long_recording.push_back(session.clone());
    while reminders.marks.long_recording.len() > LONG_RECORDINGS_KEPT {
        reminders.marks.long_recording.pop_front();
    }
    reminders.save();
    drop(reminders);
    s.notify(long_recording_notice(&session));
}

/// A paused recording is not "still recording".
fn long_recording_due(status: &SessionStatus) -> bool {
    status.status == RecordingStatus::Recording && status.elapsed_s >= LONG_RECORDING_S
}

fn long_recording_notice(session: &str) -> NotificationRequest {
    NotificationRequest {
        id: format!("recording-long-{session}"),
        notice: Some(NoticeKind::LongRecording),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Still Recording",
            "Still recording",
        ),
        body: "This recording has passed 2 hours. Stop it if the meeting has ended.".into(),
        actions: Vec::new(),
        meeting_id: None,
    }
}

/// The capture engine warned of low disk for `session`: always notifies,
/// once per crossing; the next one waits until free space recovered
/// ([`rearm_disk`]) or another recording starts.
pub(crate) fn disk_low(s: &Shared, session: &str, free_bytes: u64, headroom_s: f64) {
    let mut reminders = lock(&s.reminders);
    let Some(crossing) = cross_disk(&mut reminders.marks, session) else {
        return;
    };
    reminders.save();
    drop(reminders);
    s.notify(disk_low_notice(session, crossing, free_bytes, headroom_s));
}

/// Records a low-disk crossing of `session`; its number, or `None` while
/// the last one has not re-armed.
fn cross_disk(marks: &mut Watermarks, session: &str) -> Option<u32> {
    let crossings = match &marks.disk_low {
        Some(low) if low.session == session && low.fired => return None,
        Some(low) if low.session == session => low.crossings.saturating_add(1),
        _ => 1,
    };
    marks.disk_low = Some(DiskLow {
        session: session.to_owned(),
        crossings,
        fired: true,
    });
    Some(crossings)
}

/// Re-arms the low-disk warning once the recording's disk is back above
/// the capture guard's warning thresholds plus the hysteresis margins.
fn rearm_disk(s: &Shared) {
    let Some((session, disk)) = s.recording_disk() else {
        return;
    };
    if !disk_recovered(&broscribe_capture::disk::DiskGuard::default(), &disk) {
        return;
    }
    let mut reminders = lock(&s.reminders);
    if let Some(low) = &mut reminders.marks.disk_low
        && low.session == session
        && low.fired
    {
        low.fired = false;
        reminders.save();
    }
}

/// Free space and journal headroom are both clear of `guard`'s warning
/// (the guard every capture session checks with) by the re-arm margins, so
/// a warning raised by either limit re-arms only once that limit recovered.
fn disk_recovered(
    guard: &broscribe_capture::disk::DiskGuard,
    disk: &broscribe_ipc::DiskHealth,
) -> bool {
    disk.level == broscribe_ipc::DiskLevel::Ok
        && disk.free_bytes >= guard.warn_free_bytes.saturating_add(DISK_REARM_BYTES)
        && disk.headroom_s >= guard.warn_headroom_s + DISK_REARM_HEADROOM_S
}

/// The low-disk warning; each crossing of a session has its own ID.
pub(crate) fn disk_low_notice(
    session: &str,
    crossing: u32,
    free_bytes: u64,
    headroom_s: f64,
) -> NotificationRequest {
    NotificationRequest {
        id: format!("disk-low-{session}-{crossing}"),
        notice: Some(NoticeKind::DiskLow {
            free_bytes,
            headroom_s: broscribe_core::display_units::estimated_seconds(headroom_s),
        }),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Disk Space Is Low",
            "Disk space is low",
        ),
        body: format!(
            "{} free, {} of recording. Recording stops and is saved before the disk fills.",
            broscribe_core::display_units::bytes(free_bytes),
            broscribe_core::display_units::estimate(headroom_s),
        ),
        actions: Vec::new(),
        meeting_id: None,
    }
}

/// Whether a digest may run now: from [`DIGEST_HOUR`] local time, not fired
/// today, and not checked within [`DIGEST_RECHECK`].
fn digest_due(fired_on: Option<NaiveDate>, checked: Option<Instant>, now: DateTime<Local>) -> bool {
    now.hour() >= DIGEST_HOUR
        && fired_on != Some(now.date_naive())
        && checked.is_none_or(|at| at.elapsed() >= DIGEST_RECHECK)
}

fn digests(s: &Shared, config: &Config, now: DateTime<Local>) {
    // Nobody would get them: the next pass looks again.
    if !s.bus.app_open() {
        return;
    }
    let settings = &config.notifications;
    let today = now.date_naive();
    let (voices, actions, actions_since) = {
        let mut reminders = lock(&s.reminders);
        let voices = settings.voices_waiting
            && digest_due(reminders.marks.voices_on, reminders.voices_checked, now);
        let actions = settings.actions_due_today
            && digest_due(reminders.marks.actions_on, reminders.actions_checked, now);
        if voices {
            reminders.voices_checked = Some(Instant::now());
        }
        if actions {
            reminders.actions_checked = Some(Instant::now());
        }
        (
            voices,
            actions,
            actions_since_day(reminders.marks.actions_on, today),
        )
    };
    if voices {
        match broscribe_core::ops::voices_needing_names(&s.lib, config) {
            Ok(0) => {}
            Ok(count) => {
                announce(s, voices_notice(today, count), |marks| {
                    marks.voices_on = Some(today)
                });
            }
            Err(error) => tracing::warn!(code = error.code(), "voices digest: voices to name"),
        }
    }
    if actions {
        match actions_due(&s.lib, actions_since, today) {
            Ok(0) => {}
            Ok(count) => {
                announce(s, actions_notice(today, count), |marks| {
                    marks.actions_on = Some(today)
                });
            }
            Err(error) => tracing::warn!(code = error.code(), "actions digest: index read"),
        }
    }
}

/// Posts a digest and saves its day, unless no app was open to show it.
fn announce(s: &Shared, notice: NotificationRequest, mark: impl FnOnce(&mut Watermarks)) {
    if s.bus.publish(Event::Notification(notice)) == 0 {
        return;
    }
    let mut reminders = lock(&s.reminders);
    mark(&mut reminders.marks);
    reminders.save();
}

/// The first due date the actions digest counts: the day after it last fired,
/// so days the computer was off are caught up, within [`ACTIONS_LOOKBACK`]. A
/// mark in the future (the clock was set back) still counts today.
fn actions_since_day(fired_on: Option<NaiveDate>, today: NaiveDate) -> NaiveDate {
    let oldest = today - ACTIONS_LOOKBACK;
    fired_on
        .and_then(|day| day.succ_opt())
        .map_or(oldest, |day| day.clamp(oldest, today))
}

/// Open actions assigned to Me (the person marked `is_self`) due from `since`
/// to `today`, from the index. No Me, or no index yet: none.
fn actions_due(
    lib: &broscribe_core::Library,
    since: NaiveDate,
    today: NaiveDate,
) -> broscribe_core::Result<usize> {
    let Some(me) = lib.self_person()? else {
        return Ok(0);
    };
    let index = match broscribe_core::index::Index::open_for_actions(lib) {
        Ok(index) => index,
        Err(broscribe_core::Error::NotFound(_)) => return Ok(0),
        Err(error) => return Err(error),
    };
    // Uses the composite `(status, due)` index to read only these days
    // rather than scanning every open action in the library.
    Ok(index
        .open_actions_due_between(since, today)?
        .iter()
        .filter(|item| item.owner_person_id.as_ref() == Some(&me.id))
        .count())
}

fn voices_notice(today: NaiveDate, count: usize) -> NotificationRequest {
    NotificationRequest {
        id: format!("voices-waiting-{today}"),
        notice: Some(NoticeKind::VoicesWaiting { count }),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Voices Waiting",
            "Voices waiting",
        ),
        body: match count {
            1 => "1 voice is waiting for a name in Review.".into(),
            n => format!("{n} voices are waiting for a name in Review."),
        },
        actions: Vec::new(),
        meeting_id: None,
    }
}

fn actions_notice(today: NaiveDate, count: usize) -> NotificationRequest {
    NotificationRequest {
        id: format!("actions-due-{today}"),
        notice: Some(NoticeKind::ActionsDue { count }),
        title: broscribe_platform_native::NativePlatform::notification_title(
            "Actions Due or Overdue",
            "Actions due or overdue",
        ),
        body: match count {
            1 => "1 of your action items is due or overdue.".into(),
            n => format!("{n} of your action items are due or overdue."),
        },
        actions: Vec::new(),
        meeting_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn event(uid: &str, start: DateTime<Utc>, minutes: i64) -> CalendarEvent {
        serde_json::from_value(serde_json::json!({
            "id": uid,
            "integration": "google",
            "title": "Synthetic sync",
            "start": start,
            "end": start + TimeDelta::minutes(minutes),
            "app": "zoom",
            "ical_uid": uid,
            "occurrence_id": start.to_rfc3339(),
        }))
        .unwrap()
    }

    fn read(events: &[CalendarEvent]) -> CalendarRead {
        let mut read = CalendarRead::default();
        read.cache.events = events.to_vec();
        read.copies = read.cache.join_sources();
        read
    }

    fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 2, h, m, s).unwrap()
    }

    #[test]
    fn calendar_reminders_fire_once_per_occurrence_and_lead_inside_their_window() {
        let start = at(10, 0, 0);
        let events = read(&[
            event("synthetic-a", start, 30),
            // A copy of the same occurrence counts once.
            event("synthetic-a", start, 30),
            event("synthetic-b", start + TimeDelta::hours(1), 30),
        ]);
        let mut fired = BTreeMap::new();
        assert!(due(&events, 5, at(9, 54, 59), &mut fired).is_empty());
        let first = due(&events, 5, at(9, 55, 0), &mut fired);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].event.ical_uid.as_deref(), Some("synthetic-a"));
        assert!(due(&events, 5, at(9, 58, 0), &mut fired).is_empty());
        // Another lead is another reminder; "at start" waits for the start.
        assert!(due(&events, 0, at(9, 59, 59), &mut fired).is_empty());
        assert_eq!(due(&events, 0, at(10, 0, 0), &mut fired).len(), 1);
        // A late pass still fires within the grace, never after it.
        assert_eq!(
            due(&events, 1, at(10, 1, 59), &mut BTreeMap::new()).len(),
            1
        );
        assert!(due(&events, 1, at(10, 2, 0), &mut BTreeMap::new()).is_empty());
        // No stable occurrence ID, no reminder.
        let mut unstable = event("synthetic-c", start, 30);
        unstable.ical_uid = None;
        assert!(due(&read(&[unstable]), 5, at(9, 57, 0), &mut BTreeMap::new()).is_empty());
    }

    #[test]
    fn calendar_notices_hide_titles_and_never_look_like_a_detection_ask() {
        let start = at(10, 0, 0);
        let reminder = CalendarReminder {
            data_dir: "data".into(),
            library: "library".into(),
            event_id: "synthetic".into(),
            title: Some("Synthetic secret sync".into()),
            app: Some("zoom".into()),
            start,
            expires_at: start + REMINDER_VALID,
        };
        let mut settings = NotificationsSettings::default();
        let shown = calendar_notice(&reminder, 5, Some("Zoom"), &settings, at(9, 55, 0));
        assert_eq!(
            shown.body,
            "“Synthetic secret sync” starts in 5 min in Zoom."
        );
        assert!(!shown.is_recording_prompt());
        assert_eq!(
            shown.notice,
            Some(NoticeKind::CalendarReminder {
                title: reminder.title.clone(),
                app: Some("Zoom".into()),
                minutes: 5,
            })
        );
        assert!(shown.actions.iter().any(|button| button.id == "record"));
        settings.show_meeting_title = false;
        let hidden = calendar_notice(&reminder, 0, None, &settings, at(10, 0, 0));
        assert_eq!(hidden.body, "A calendar meeting is starting.");
        assert_eq!(
            hidden.notice,
            Some(NoticeKind::CalendarReminder {
                title: None,
                app: None,
                minutes: 0
            })
        );
        assert!(!format!("{hidden:?}").contains("secret"));
        let mut rescheduled = reminder;
        rescheduled.start += TimeDelta::minutes(5);
        assert_ne!(
            shown.id,
            calendar_notice(&rescheduled, 5, Some("Zoom"), &settings, at(10, 0, 0)).id
        );
    }

    #[test]
    fn digests_wait_for_nine_and_fire_once_a_day() {
        let morning = Local.with_ymd_and_hms(2026, 3, 2, 8, 59, 0).unwrap();
        let nine = Local.with_ymd_and_hms(2026, 3, 2, 9, 0, 0).unwrap();
        assert!(!digest_due(None, None, morning));
        assert!(digest_due(None, None, nine));
        assert!(!digest_due(Some(nine.date_naive()), None, nine));
        assert!(digest_due(
            Some(morning.date_naive() - TimeDelta::days(1)),
            None,
            nine
        ));
        assert!(!digest_due(None, Some(Instant::now()), nine));
    }

    #[test]
    fn a_second_low_disk_crossing_after_recovery_is_a_new_notification() {
        let mut marks = Watermarks::default();
        let first = cross_disk(&mut marks, "s-1").unwrap();
        assert_eq!(cross_disk(&mut marks, "s-1"), None, "once per crossing");
        // Free space recovered: the session's mark re-arms.
        marks.disk_low.as_mut().unwrap().fired = false;
        let second = cross_disk(&mut marks, "s-1").unwrap();
        assert_ne!(
            disk_low_notice("s-1", first, 1, 1.).id,
            disk_low_notice("s-1", second, 1, 1.).id,
            "a replayed ID would be dropped as already seen"
        );
        // Another recording starts over.
        assert_eq!(cross_disk(&mut marks, "s-2"), Some(1));
    }

    #[test]
    fn low_disk_rearms_only_once_the_limit_that_warned_recovered() {
        let guard = broscribe_capture::disk::DiskGuard::default();
        let disk = |free_bytes: u64, headroom_s: f64| broscribe_ipc::DiskHealth {
            free_bytes,
            headroom_s,
            level: broscribe_ipc::DiskLevel::Ok,
        };
        let plenty = guard.warn_free_bytes * 4;
        let ample = guard.warn_headroom_s * 4.;
        assert!(disk_recovered(&guard, &disk(plenty, ample)));
        // Just past the bytes threshold, inside the margin.
        assert!(!disk_recovered(
            &guard,
            &disk(guard.warn_free_bytes + 1, ample)
        ));
        // Warned by headroom: plenty of bytes but barely past 30 minutes.
        assert!(!disk_recovered(
            &guard,
            &disk(plenty, guard.warn_headroom_s + 1.)
        ));
        let mut warning = disk(plenty, ample);
        warning.level = broscribe_ipc::DiskLevel::Warning;
        assert!(!disk_recovered(&guard, &warning));
    }

    #[test]
    fn a_paused_recording_is_not_still_recording() {
        let mut status = SessionStatus {
            status: RecordingStatus::Recording,
            elapsed_s: LONG_RECORDING_S,
            language: None,
            setup: None,
            participants: Vec::new(),
            tags: Vec::new(),
        };
        assert!(long_recording_due(&status));
        status.status = RecordingStatus::Paused;
        assert!(!long_recording_due(&status));
        status.status = RecordingStatus::Recording;
        status.elapsed_s = LONG_RECORDING_S - 1.;
        assert!(!long_recording_due(&status));
    }

    #[test]
    fn record_on_a_reminder_needs_the_same_occurrence_still_in_the_calendar() {
        let start = at(10, 0, 0);
        let current = event("synthetic-a", start, 30);
        let reminder = CalendarReminder {
            data_dir: "data".into(),
            library: "library".into(),
            event_id: current.recording_policy_id().unwrap(),
            title: None,
            app: Some("zoom".into()),
            start,
            expires_at: start + REMINDER_VALID,
        };
        assert!(
            current_occurrence(
                &read(std::slice::from_ref(&current)),
                &reminder,
                at(10, 5, 0)
            )
            .is_some()
        );
        // Shortened to already ended: ignored as no longer active.
        let mut shortened = current.clone();
        shortened.end = start + TimeDelta::minutes(5);
        assert!(current_occurrence(&read(&[shortened]), &reminder, at(10, 5, 0)).is_none());
        // Cancelled: gone from the cache.
        assert!(current_occurrence(&read(&[]), &reminder, at(10, 5, 0)).is_none());
        // Moved: same occurrence, another start.
        let mut moved = current.clone();
        moved.start += TimeDelta::minutes(30);
        moved.end += TimeDelta::minutes(30);
        assert!(current_occurrence(&read(&[moved]), &reminder, at(10, 5, 0)).is_none());
        // Another occurrence at the same time.
        let other = event("synthetic-b", start, 30);
        assert!(current_occurrence(&read(&[other]), &reminder, at(10, 5, 0)).is_none());
    }

    #[test]
    fn a_meeting_in_two_sources_reminds_once_whichever_can_be_read() {
        let start = at(10, 0, 0);
        let google = event("synthetic-a", start, 30);
        let mac = CalendarEvent {
            integration: broscribe_integrations::IntegrationId::SystemCalendar,
            ical_uid: None,
            ..event("local-a", start, 30)
        };
        let both = [mac.clone(), google.clone()];
        // Whichever sources come and go, one reminder.
        for reads in [
            [&both[..1], &both[..], &both[1..]],
            [&both[1..], &both[..], &both[..1]],
            [&both[..], &both[..1], &both[1..]],
        ] {
            let mut fired = BTreeMap::new();
            let posted = reads.map(|events| due(&read(events), 5, at(9, 57, 0), &mut fired).len());
            assert_eq!(posted, [1, 0, 0]);
        }
        // Its Record still finds the meeting once the other source lists it.
        let reminder = CalendarReminder {
            data_dir: "data".into(),
            library: "library".into(),
            event_id: mac.recording_policy_id().unwrap(),
            title: None,
            app: Some("zoom".into()),
            start,
            expires_at: start + REMINDER_VALID,
        };
        assert!(current_occurrence(&read(&both), &reminder, at(10, 1, 0)).is_some());
        // The provider's own copies disagree: the Mac's event still reminds.
        let mut stale = google.clone();
        stale.start -= TimeDelta::hours(1);
        let events = read(&[google, stale, mac]);
        let posted = due(&events, 5, at(9, 57, 0), &mut BTreeMap::new());
        assert_eq!(posted.len(), 1);
        assert_eq!(posted[0].event.id, "local-a");
    }

    #[test]
    fn copies_disagreeing_on_the_app_or_times_neither_remind_nor_record() {
        let start = at(10, 0, 0);
        let zoom = event("synthetic-a", start, 30);
        let reminder = CalendarReminder {
            data_dir: "data".into(),
            library: "library".into(),
            event_id: zoom.recording_policy_id().unwrap(),
            title: None,
            app: Some("zoom".into()),
            start,
            expires_at: start + REMINDER_VALID,
        };
        let reminded = |events: &[CalendarEvent]| -> Vec<Option<String>> {
            due(&read(events), 5, at(9, 57, 0), &mut BTreeMap::new())
                .iter()
                .map(|due| due.event.app.clone())
                .collect()
        };
        let recordable = |events: &[CalendarEvent]| {
            current_occurrence(&read(events), &reminder, at(10, 1, 0)).is_some()
        };
        let copy = |change: fn(&mut CalendarEvent)| {
            let mut copy = zoom.clone();
            change(&mut copy);
            [[zoom.clone(), copy.clone()], [copy, zoom.clone()]]
        };
        for conflict in [
            copy(|copy| copy.app = Some("teams".into())),
            copy(|copy| copy.end += TimeDelta::minutes(30)),
            copy(|copy| copy.start -= TimeDelta::minutes(1)),
        ] {
            for events in conflict {
                assert!(reminded(&events).is_empty(), "{events:?}");
                assert!(!recordable(&events), "{events:?}");
            }
        }
        // A copy without a meeting link contradicts nothing.
        for events in copy(|copy| copy.app = None) {
            assert_eq!(reminded(&events), [Some("zoom".to_owned())]);
            assert!(recordable(&events));
        }
        // The app changed, or its copy is gone, after the reminder was posted.
        for app in [Some("teams".to_owned()), None] {
            let mut changed = zoom.clone();
            changed.app = app;
            assert!(!recordable(&[changed]));
        }
    }

    #[test]
    fn watermarks_survive_a_restart_and_an_unreadable_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let mut reminders = Reminders::load(dir.path());
        assert_eq!(reminders.marks, Watermarks::default());
        reminders
            .marks
            .calendar
            .insert("synthetic|1|5".into(), at(10, 0, 0));
        reminders.marks.long_recording.push_back("s-1".into());
        cross_disk(&mut reminders.marks, "s-1");
        reminders.marks.actions_on = NaiveDate::from_ymd_opt(2026, 3, 2);
        reminders.save();
        assert_eq!(Reminders::load(dir.path()).marks, reminders.marks);
        std::fs::write(dir.path().join(STATE_FILE), b"{not json").unwrap();
        assert_eq!(Reminders::load(dir.path()).marks, Watermarks::default());
    }

    #[test]
    fn the_actions_digest_counts_only_actions_assigned_to_me() {
        let dir = tempfile::tempdir().unwrap();
        let lib = broscribe_core::Library::open(dir.path()).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 3, 2).unwrap();
        let id = |id| broscribe_core::PersonId::parse(id).unwrap();
        let mut me = broscribe_core::schema::Person::new(id("p-0a0a0a"), "Robin Sample");
        me.is_self = true;
        let other = broscribe_core::schema::Person::new(id("p-0b0b0b"), "Kim Sample");
        let mut meeting = broscribe_core::schema::Meeting::new(
            broscribe_core::MeetingId::parse("m-0c0c0c").unwrap(),
            broscribe_core::schema::Source::Import,
            at(10, 0, 0).fixed_offset(),
        );
        let action = |id: &str, owner: &str| serde_json::json!({"id": id, "text": "Send the plan", "owner_name": owner, "due": today});
        meeting.enrichment = Some(
            serde_json::from_value(serde_json::json!({
                "provider": "fake", "created_at": "2026-03-01T12:00:00Z",
                // The owner picker stores a person label, never a speaker.
                "line_people": {"P1": me.id, "P2": other.id},
                "actions": [
                    action("a-mine", "P1"),
                    action("a-other", "P2"),
                    // A written name is not an assignment.
                    action("a-written", &me.name),
                ],
            }))
            .unwrap(),
        );
        lib.write(|tx| {
            tx.save_person(&me)?;
            tx.save_person(&other)?;
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            broscribe_core::index::Index::rebuild(tx)
        })
        .unwrap();
        assert_eq!(actions_due(&lib, today, today).unwrap(), 1);

        // Off since Friday: Saturday's action is announced on Monday, once.
        let monday = today + Days::new(2);
        let friday = today.pred_opt().unwrap();
        let count = |fired| actions_due(&lib, actions_since_day(fired, monday), monday).unwrap();
        assert_eq!(count(Some(friday)), 1);
        assert_eq!(count(Some(today)), 0);
        assert_eq!(count(None), 1);
        // Fourteen days back at most, and never past today.
        let late = today + Days::new(15);
        assert_eq!(
            actions_since_day(Some(friday), late),
            today.succ_opt().unwrap()
        );
        assert_eq!(actions_since_day(Some(late), today), today);
    }

    #[test]
    fn a_digest_waits_for_an_app_and_is_then_posted_once() {
        let dir = tempfile::tempdir().unwrap();
        let daemon = crate::scheduler::tests::daemon(dir.path());
        let s = &daemon.shared;
        let nine = Local.with_ymd_and_hms(2026, 3, 2, 9, 0, 0).unwrap();
        broscribe_core::ops::with_index(&s.lib, |tx, index| {
            let mut me = broscribe_core::schema::Person::new(
                broscribe_core::PersonId::parse("p-0a0a0a").unwrap(),
                "Robin Sample",
            );
            me.is_self = true;
            tx.save_person(&me)?;
            index.upsert_person(tx, &me)?;
            let fields = broscribe_core::manual_actions::Create {
                text: "Send the plan".into(),
                owner: Some(me.id),
                due: Some(nine.date_naive()),
                ..Default::default()
            };
            broscribe_core::manual_actions::create(tx, index, fields)
        })
        .unwrap();
        let config = Config::default();
        // A client that only looks shows nobody the digest.
        let _watcher = s.bus.watch();
        digests(s, &config, nine);
        assert_eq!(lock(&s.reminders).marks.actions_on, None);
        let app = s.bus.subscribe();
        digests(s, &config, nine);
        digests(s, &config, nine);
        let posted = std::iter::from_fn(|| app.try_next())
            .filter(|event| matches!(event, Event::Notification(_)))
            .count();
        assert_eq!(posted, 1);
        assert_eq!(lock(&s.reminders).marks.actions_on, Some(nine.date_naive()));
    }
}
