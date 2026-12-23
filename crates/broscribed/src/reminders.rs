//! The agent's notification scheduler (design §4, Notifications): calendar
//! lead reminders with a Record button, the long-recording reminder, the
//! low-disk warning while recording (always on), and the daily digests of
//! voices waiting and of Me's actions due today.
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
use chrono::{DateTime, Local, NaiveDate, TimeDelta, Timelike, Utc};
use serde::{Deserialize, Serialize};

use crate::daemon::{Shared, config_or_default_shared, lock};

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
    /// The copy the reminder speaks for: the one Today offers a choice on.
    event: &'a CalendarEvent,
    /// Its event ID, then those of its copies in another source.
    ids: Vec<String>,
}

impl Due<'_> {
    /// The watermarks of a reminder `lead` minutes ahead, one per copy.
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
        if agreed.app.is_none() {
            agreed = copy;
        }
    }
    Some(agreed)
}

/// The meetings due at `now`: from `lead` minutes before the start to
/// [`CALENDAR_GRACE`] after it (never past the end), one per occurrence and
/// start and one for its copies in two sources, never one already fired or
/// whose copies disagree.
fn due<'a>(
    events: &'a [CalendarEvent],
    lead: u8,
    now: DateTime<Utc>,
    fired: &BTreeMap<String, DateTime<Utc>>,
) -> Vec<Due<'a>> {
    let lead_delta = TimeDelta::minutes(i64::from(lead));
    let mut occurrences: Vec<_> = events
        .iter()
        .filter(|event| {
            event.end > event.start
                && now >= event.start - lead_delta
                && now < (event.start + CALENDAR_GRACE).min(event.end)
        })
        .filter_map(|event| agreed_copy(events, &event.recording_policy_id()?))
        .collect();
    occurrences.sort_by_key(|event| event.agenda_order());
    let mut out: Vec<Due<'a>> = Vec::new();
    for event in occurrences {
        if !out
            .iter()
            .any(|due| std::ptr::eq(due.event, event) || due.event.is_copy_of(event))
        {
            let ids = event.meeting_ids(events);
            out.push(Due { event, ids });
        }
    }
    out.retain(|due| !due.keys(lead).any(|key| fired.contains_key(&key)));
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
        let mut changed = reminders.marks.calendar.len() != before_len;
        let due: Vec<_> = due(&read.cache.events, lead, now, &reminders.marks.calendar);
        for due in &due {
            for key in due.keys(lead) {
                changed |=
                    reminders.marks.calendar.insert(key, due.event.start) != Some(due.event.start);
            }
        }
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
/// `ids` are the event's own ID, then its copies in another source: Don't record
/// on any of them wins. Only an explicit choice on the event itself, with a
/// complete calendar read, can lift app Off.
fn check_reminder_policy(
    s: &Shared,
    ids: &[String],
    app: Option<&str>,
    incomplete: bool,
) -> Result<(), IpcError> {
    let choices = ids
        .iter()
        .map(|id| crate::calendar::read_policy(s, id))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| {
            IpcError::new(
                "event_policy_unavailable",
                "BroScribe couldn't check this meeting's recording choice. Start the recording yourself.",
            )
        })?;
    if choices
        .iter()
        .flatten()
        .any(|c| c.policy == EventRecordingPolicy::Never)
    {
        return Err(IpcError::new(
            "event_not_recorded",
            "This meeting is set to Don’t record. Start the recording yourself.",
        ));
    }
    let explicit = matches!(choices.first(), Some(Some(c)) if c.explicit_override);
    if (incomplete || !explicit) && app_off(s, app) {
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
    events: &'a [CalendarEvent],
    reminder: &CalendarReminder,
    now: DateTime<Utc>,
) -> Option<&'a CalendarEvent> {
    agreed_copy(events, &reminder.event_id).filter(|event| {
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
    let Some(event) = current_occurrence(&read.cache.events, reminder, now) else {
        return Err(IpcError::new(
            "event_changed",
            "This meeting was cancelled or changed. Start the recording yourself.",
        ));
    };
    let ids = event.meeting_ids(&read.cache.events);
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
    let settings = &config.notifications;
    let today = now.date_naive();
    let (voices, actions) = {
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
        (voices, actions)
    };
    if voices {
        match broscribe_core::ops::voices_needing_names(&s.lib, config) {
            Ok(0) => {}
            Ok(count) => {
                mark_digest(s, |marks| marks.voices_on = Some(today));
                s.notify(voices_notice(today, count));
            }
            Err(error) => tracing::warn!(code = error.code(), "voices digest: voices to name"),
        }
    }
    if actions {
        match actions_due(&s.lib, today) {
            Ok(0) => {}
            Ok(count) => {
                mark_digest(s, |marks| marks.actions_on = Some(today));
                s.notify(actions_notice(today, count));
            }
            Err(error) => tracing::warn!(code = error.code(), "actions digest: index read"),
        }
    }
}

fn mark_digest(s: &Shared, mark: impl FnOnce(&mut Watermarks)) {
    let mut reminders = lock(&s.reminders);
    mark(&mut reminders.marks);
    reminders.save();
}

/// Open actions owned by Me (the owner speaker named as the person marked
/// `is_self`) due `today`, from the index. No Me, or no index yet: none.
fn actions_due(lib: &broscribe_core::Library, today: NaiveDate) -> broscribe_core::Result<usize> {
    let Some(me) = lib.self_person()? else {
        return Ok(0);
    };
    let index = match broscribe_core::index::Index::open_for_actions(lib) {
        Ok(index) => index,
        Err(broscribe_core::Error::NotFound(_)) => return Ok(0),
        Err(error) => return Err(error),
    };
    // Uses the composite `(status, due)` index to read only open actions due
    // today rather than scanning every open action in the library.
    Ok(index
        .open_actions_due_on(today)?
        .iter()
        .filter(|item| {
            item.due == Some(today)
                && (item.owner_speaker.is_some()
                    || item.source == broscribe_core::index::ActionSource::Manual)
                && item.owner_person_id.as_ref() == Some(&me.id)
        })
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
            "Actions Due Today",
            "Actions due today",
        ),
        body: match count {
            1 => "1 of your action items is due today.".into(),
            n => format!("{n} of your action items are due today."),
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

    fn at(h: u32, m: u32, s: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 2, h, m, s).unwrap()
    }

    #[test]
    fn calendar_reminders_fire_once_per_occurrence_and_lead_inside_their_window() {
        let start = at(10, 0, 0);
        let events = vec![
            event("synthetic-a", start, 30),
            // A copy of the same occurrence counts once.
            event("synthetic-a", start, 30),
            event("synthetic-b", start + TimeDelta::hours(1), 30),
        ];
        let mut fired = BTreeMap::new();
        assert!(due(&events, 5, at(9, 54, 59), &fired).is_empty());
        let first = due(&events, 5, at(9, 55, 0), &fired);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].event.ical_uid.as_deref(), Some("synthetic-a"));
        fired.extend(first[0].keys(5).map(|key| (key, start)));
        assert!(due(&events, 5, at(9, 58, 0), &fired).is_empty());
        // Another lead is another reminder; "at start" waits for the start.
        assert!(due(&events, 0, at(9, 59, 59), &fired).is_empty());
        assert_eq!(due(&events, 0, at(10, 0, 0), &fired).len(), 1);
        // A late pass still fires within the grace, never after it.
        assert_eq!(due(&events, 1, at(10, 1, 59), &BTreeMap::new()).len(), 1);
        assert!(due(&events, 1, at(10, 2, 0), &BTreeMap::new()).is_empty());
        // No stable occurrence ID, no reminder.
        let mut unstable = event("synthetic-c", start, 30);
        unstable.ical_uid = None;
        assert!(due(&[unstable], 5, at(9, 57, 0), &BTreeMap::new()).is_empty());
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
            current_occurrence(std::slice::from_ref(&current), &reminder, at(10, 5, 0)).is_some()
        );
        // Shortened to already ended: ignored as no longer active.
        let mut shortened = current.clone();
        shortened.end = start + TimeDelta::minutes(5);
        assert!(current_occurrence(&[shortened], &reminder, at(10, 5, 0)).is_none());
        // Cancelled: gone from the cache.
        assert!(current_occurrence(&[], &reminder, at(10, 5, 0)).is_none());
        // Moved: same occurrence, another start.
        let mut moved = current.clone();
        moved.start += TimeDelta::minutes(30);
        moved.end += TimeDelta::minutes(30);
        assert!(current_occurrence(&[moved], &reminder, at(10, 5, 0)).is_none());
        // Another occurrence at the same time.
        let other = event("synthetic-b", start, 30);
        assert!(current_occurrence(&[other], &reminder, at(10, 5, 0)).is_none());
    }

    #[test]
    fn a_meeting_in_two_sources_reminds_once() {
        let start = at(10, 0, 0);
        let provider = |uid: &str, link: &str| CalendarEvent {
            join_links: vec![link.into()],
            ..event(uid, start, 30)
        };
        let native = |id: &str, link: &str| CalendarEvent {
            integration: broscribe_integrations::IntegrationId::SystemCalendar,
            ical_uid: None,
            ..provider(id, link)
        };
        let reminded = |events: &[CalendarEvent], fired: &BTreeMap<_, _>| -> Vec<String> {
            due(events, 5, at(9, 57, 0), fired)
                .iter()
                .map(|due| due.event.id.clone())
                .collect()
        };
        let (one, two) = ("https://zoom.us/j/1", "https://zoom.us/j/2");
        let none = BTreeMap::new();

        // It speaks for the copy Today shows first.
        let cache = broscribe_integrations::CalendarCache {
            events: vec![provider("synthetic-a", one), native("local-a", one)],
        };
        assert_eq!(reminded(&cache.events, &none), ["local-a"]);
        assert_eq!(cache.upcoming(at(9, 57, 0), 1)[0].id, "local-a");
        // Neither copy reminds again, also when the other source cannot be read.
        let fired = due(&cache.events, 5, at(9, 57, 0), &none)[0]
            .keys(5)
            .map(|key| (key, start))
            .collect();
        assert!(reminded(&cache.events, &fired).is_empty());
        assert!(reminded(&cache.events[..1], &fired).is_empty());

        // Two meetings with one title, and two events of one source, all remind.
        let events = [provider("synthetic-a", two), native("local-a", one)];
        assert_eq!(reminded(&events, &none), ["local-a", "synthetic-a"]);
        let events = [native("local-b", one), native("local-a", one)];
        assert_eq!(reminded(&events, &none), ["local-a", "local-b"]);

        // A provider's occurrence that will not remind, because its own copies
        // disagree, does not silence the other source.
        let mut stale = provider("synthetic-a", one);
        stale.start -= TimeDelta::hours(1);
        let mut unlinked = native("local-a", "https://example.invalid");
        unlinked.app = None;
        let events = [provider("synthetic-a", one), stale, unlinked];
        assert_eq!(reminded(&events, &none), ["local-a"]);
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
            due(events, 5, at(9, 57, 0), &BTreeMap::new())
                .iter()
                .map(|due| due.event.app.clone())
                .collect()
        };
        let recordable = |events: &[CalendarEvent]| {
            current_occurrence(events, &reminder, at(10, 1, 0)).is_some()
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
}
