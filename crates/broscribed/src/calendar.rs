//! Serve the agenda from authority-checked local copies and apply
//! per-occurrence recording policies to new detections.

use std::{cell::OnceCell, collections::BTreeMap, path::Path};

use broscribe_core::calendar::EventRecordingPolicy as EventPolicy;
use broscribe_detect::{
    DetectState, Detector, OpenDetection, Policy, PolicyChoice, PolicySample, Rearm,
    same_occurrence,
};
use broscribe_integrations::{
    CalendarCache, CalendarEvent,
    upcoming::{
        AttendeeMatcher, EventPolicyChoice, PolicySource, SavedChoice, UPCOMING_MAX,
        UpcomingAttendee, UpcomingCalendar, UpcomingEvent, clear_event_policy, event_policy,
        set_event_policy,
    },
};
use broscribe_ipc::IpcError;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::{
    daemon::{Shared, lock},
    detection::{Reclassified, rejudge},
    integrations::{CalendarRead, cached_calendars},
};

pub(crate) fn upcoming(
    shared: &Shared,
    limit: usize,
    library: Option<&Path>,
    include_today: bool,
    include_active: bool,
) -> Result<Value, IpcError> {
    if !(1..=UPCOMING_MAX).contains(&limit) {
        return Err(IpcError::from(broscribe_core::Error::InvalidInput(
            format!("calendar limit must be between 1 and {UPCOMING_MAX}"),
        )));
    }
    if let Some(library) = library
        && !broscribe_platform::same_path(library, shared.lib.root())
    {
        return Err(IpcError::new(
            "library_changed",
            "BroScribe Agent uses another library. Reconnect to the matching library.",
        ));
    }
    let (read, sources) = cached_calendars(shared, true)?;
    let (cache, incomplete) = (&read.cache, read.incomplete);
    let now = Utc::now();
    let rows = if include_active {
        cache.active_and_upcoming(now, limit)
    } else {
        cache.agenda(now, limit, include_today)
    };
    // Inspect even copies outside the returned page, but only for identities
    // that actually appear in it: hashing every cached event is slow.
    let needed: std::collections::HashSet<&str> = rows
        .iter()
        .filter_map(|event| event.identity_key())
        .collect();
    let mut starts = BTreeMap::new();
    if !needed.is_empty() {
        for event in &cache.events {
            if event.identity_key().is_some_and(|key| needed.contains(key))
                && let Some(id) = event.recording_policy_id()
            {
                let start = starts.entry(id).or_insert(Some(event.start));
                if *start != Some(event.start) {
                    *start = None;
                }
            }
        }
    }
    let people = if rows.iter().all(|event| event.attendees.is_empty()) {
        Vec::new()
    } else {
        shared.lib.list_people()?
    };
    let matcher = AttendeeMatcher::new(&people);
    let (apps, open) = {
        let session = lock(&shared.session);
        let recording = session.as_ref().and_then(|active| active.app.as_deref());
        let mut detector = lock(&shared.detector);
        // What is not recorded yet is shown as its start will decide it.
        let calls = |detector: &mut Detector| {
            let judged = |app: &str| Some(app) != recording;
            detector.outlook(judged, |app, call| {
                call_policy(shared, Some(&read), app, Some(call), now)
            })
        };
        let open = detector.as_mut().map(calls).unwrap_or_default();
        (app_policies(detector.as_ref()), open)
    };

    let events = rows
        .into_iter()
        .map(|event| {
            let event_id = event.recording_policy_id();
            let saved = Saved::read(shared, &read, event);
            let choice = saved.rule();
            let chosen = choice.ok().flatten();
            let (own, ids) = (saved.own, saved.ids);
            let facts = event.app.as_deref().and_then(|app| apps.get(app));
            let app_policy = facts.map(|facts| from_detection(facts.configured));
            let (mut policy, mut effective_policy, mut detected) =
                describe_policy(&apps, cache, event, &ids, chosen);
            if incomplete {
                effective_policy = None;
                detected = false;
            }
            if choice.is_err() {
                policy = None;
                effective_policy = None;
            }
            if let Some(id) = event_id.as_deref()
                && let Some(detection) = pending_for(&open, event, &ids)
            {
                detected = detection.sample.as_ref().is_some_and(|sample| {
                    same_occurrence(&sample.occurrence_ids, &ids)
                        || (!incomplete
                            && cache
                                .detection_event_id(&detection.app_id, sample.detected_at.into())
                                .as_deref()
                                == Some(id))
                });
                effective_policy = detected.then(|| from_detection(detection.policy));
            }
            let now = effective_policy.map(SavedChoice::Policy);
            let explains = |saved: Option<_>| saved.is_some() && saved == now;
            let decided_by = match (own, saved.series) {
                (own, _) if explains(own) => Some(PolicySource::Event),
                // Stop, Ignore or an unreadable title decided, not a rule.
                _ if saved.explicit => None,
                (None, series) if explains(series) => Some(PolicySource::Series),
                // Without a readable config.toml the app's policy is only a stand-in.
                _ if facts.is_some_and(|facts| facts.config_unreadable) => None,
                _ => explains(app_policy.map(SavedChoice::Policy)).then_some(PolicySource::App),
            };
            UpcomingEvent {
                conflicting_start: event_id
                    .as_ref()
                    .is_some_and(|id| starts.get(id) == Some(&None)),
                details_omitted: false,
                event_id,
                other_event_ids: ids.into_iter().skip(1).collect(),
                title: event.title.clone(),
                start: event.start,
                end: event.end,
                join_links: event.join_links.clone(),
                app: event.app.clone(),
                meeting_app_detected: detected,
                attendees: event
                    .attendees
                    .iter()
                    .map(|attendee| UpcomingAttendee {
                        attendee: attendee.clone(),
                        person_id: matcher.person_id(attendee),
                    })
                    .collect(),
                policy,
                app_policy,
                policy_overridden: own.is_some(),
                explicit_override: saved.explicit,
                own,
                series: saved.series,
                decided_by,
                policy_applies: effective_policy.is_some(),
                effective_policy,
                policy_label: policy_label(effective_policy).into(),
            }
        })
        .collect();

    agenda_value(UpcomingCalendar {
        read_at: now,
        sources,
        events,
    })
}

/// Leave room for the IPC envelope. Keep every time, policy and occurrence.
/// If necessary, drop optional details for earlier and distant starts first.
fn agenda_value(mut agenda: UpcomingCalendar) -> Result<Value, IpcError> {
    const BUDGET: usize = broscribe_ipc::MAX_LINE_BYTES - 8192;
    let encode_error = |_| IpcError::new("internal", "could not encode upcoming calendar events");
    let mut events = std::mem::take(&mut agenda.events);
    let mut bytes = serde_json::to_vec(&agenda).map_err(encode_error)?.len() + events.len();
    let mut sizes = Vec::with_capacity(events.len());
    for event in &events {
        let size = serde_json::to_vec(event).map_err(encode_error)?.len();
        sizes.push(size);
        bytes += size;
    }
    let next = events.partition_point(|e| e.start < agenda.read_at);
    for ix in (0..next).chain((next..events.len()).rev()) {
        if bytes <= BUDGET {
            break;
        }
        let event = &mut events[ix];
        if event.attendees.is_empty() && event.join_links.is_empty() {
            continue;
        }
        event.attendees.clear();
        event.join_links.clear();
        event.details_omitted = true;
        bytes = bytes - sizes[ix] + serde_json::to_vec(event).map_err(encode_error)?.len();
    }
    if bytes > BUDGET {
        return Err(IpcError::new(
            "calendar_too_large",
            "Calendar entries are too large. Request fewer events.",
        ));
    }
    agenda.events = events;
    serde_json::to_value(agenda).map_err(encode_error)
}

fn pending_for<'a>(
    open: &'a [OpenDetection],
    event: &CalendarEvent,
    ids: &[String],
) -> Option<&'a OpenDetection> {
    open.iter()
        .find(|detection| {
            let sample = detection.sample.as_ref();
            suits(event, &detection.app_id)
                && sample.is_some_and(|sample| same_occurrence(&sample.occurrence_ids, ids))
        })
        .or_else(|| {
            open.iter().find(|detection| {
                detection.sample.as_ref().is_some_and(|sample| {
                    sample.occurrence_ids.is_empty()
                        && event
                            .is_detection_candidate(&detection.app_id, sample.detected_at.into())
                })
            })
        })
}

struct AppPolicy {
    configured: Policy,
    /// The rule's cap while window titles are unreadable, when titles matter.
    without_title: Option<Policy>,
    config_unreadable: bool,
    silenced_at: Option<DateTime<Utc>>,
    rearm: Option<Rearm>,
    detected_at: Option<DateTime<Utc>>,
}

fn app_policies(detector: Option<&Detector>) -> BTreeMap<String, AppPolicy> {
    let Some(detector) = detector else {
        return BTreeMap::new();
    };
    let config_unreadable = detector.config_unreadable();
    let now = detector.reading().wall;
    let observed = detector.last_observation().filter(|last| {
        now.duration_since(last.at.wall)
            .is_ok_and(|age| age <= Detector::POLL_INTERVAL * 3)
    });
    detector
        .rules()
        .apps()
        .iter()
        .filter_map(|rule| {
            let configured = detector.configured_policy(&rule.id)?;
            let without_title = rule.unreadable_title_cap();
            let silenced_at = (detector.is_off_held(&rule.id)
                || detector.state(&rule.id) == broscribe_detect::DetectState::Ignored)
                .then(|| now.into());
            let detected_at = observed
                .filter(|last| {
                    last.sightings
                        .get(&rule.id)
                        .is_some_and(|sighting| sighting.should_start())
                })
                .map(|last| last.at.wall.into());
            Some((
                rule.id.clone(),
                AppPolicy {
                    configured,
                    without_title,
                    config_unreadable,
                    silenced_at,
                    rearm: detector.pending_rearm(&rule.id).cloned(),
                    detected_at,
                },
            ))
        })
        .collect()
}

fn describe_policy(
    apps: &BTreeMap<String, AppPolicy>,
    cache: &CalendarCache,
    event: &CalendarEvent,
    ids: &[String],
    chosen: Option<EventPolicyChoice>,
) -> (Option<EventPolicy>, Option<EventPolicy>, bool) {
    let event_id = ids.first().map(String::as_str);
    let Some((app, facts)) = event
        .app
        .as_deref()
        .and_then(|app| apps.get(app).map(|facts| (app, facts)))
    else {
        return (chosen.map(|choice| choice.policy), None, false);
    };
    let desired = chosen.map_or_else(|| from_detection(facts.configured), |choice| choice.policy);
    let matching =
        |at| event_id.is_some() && cache.detection_event_id(app, at).as_deref() == event_id;
    let detected = facts.detected_at.is_some_and(matching);
    if facts.silenced_at.is_some_and(matching) {
        match &facts.rearm {
            // A rule change can start this call when its tab becomes visible.
            // Only the next qualifying poll can establish which caps apply.
            Some(Rearm::AppRule) => return (Some(desired), None, detected),
            Some(Rearm::Occurrence(held)) if same_occurrence(held, ids) => {
                return (Some(desired), None, detected);
            }
            _ => return (Some(desired), Some(EventPolicy::Never), detected),
        }
    }

    // An explicit choice replaces the app rule; a legacy one only lowers it.
    // An unreadable config.toml still keeps overrides from auto-starting.
    let maximum = match chosen {
        Some(choice) if choice.explicit_override => {
            let decided = to_detection(choice.policy);
            if facts.config_unreadable {
                decided.min(Policy::Ask)
            } else {
                decided
            }
        }
        _ => facts.configured.min(to_detection(desired)),
    };
    let minimum = maximum.min(facts.without_title.unwrap_or(maximum));
    let effective = (minimum == maximum && matching(event.start)).then(|| from_detection(maximum));
    (Some(desired), effective, detected)
}

/// The local copy of every calendar, or `None` when they can't be read.
pub(crate) fn read_calendars(shared: &Shared) -> Option<CalendarRead> {
    let read = cached_calendars(shared, false).inspect_err(|error| {
        tracing::warn!(code = %error.code, "could not check the cached calendar recording policy");
    });
    read.ok().map(|(read, _)| read)
}

/// Whether a call of `app` can be this event's.
fn suits(event: &CalendarEvent, app: &str) -> bool {
    event.app.as_deref().is_none_or(|of| of == app)
}

/// What the calendar says now about a call of `app`. A call that already has its meeting
/// (`known`) follows the most careful choice of every row with one of its IDs, whatever its
/// time is now: copies join and separate while it runs, and it learns the IDs of those that
/// have joined. `None`: there is nothing new, as the meeting is gone or can't be read. Any other
/// call is matched by the time it was detected, or by `now` if no meeting could be seen then.
pub(crate) fn call_policy(
    shared: &Shared,
    read: Option<&CalendarRead>,
    app: &str,
    known: Option<&PolicySample>,
    now: DateTime<Utc>,
) -> Option<(PolicyChoice, Vec<String>)> {
    let at = |at| policy_at(shared, read, app, at);
    let Some(known) = known else {
        return Some(at(now));
    };
    if known.occurrence_ids.is_empty() {
        let detected = known.detected_at.into();
        let mut seen = read.iter().flat_map(|read| &read.cache.events);
        let fitted = seen.any(|event| event.is_detection_candidate(app, detected));
        return Some(at(if fitted { detected } else { now }));
    }
    let (read, mut ids) = (read?, known.occurrence_ids.clone());
    let listed: Vec<_> = ids.iter().map(|id| read.ids(id).swap_remove(0)).collect();
    let mut rules = Vec::new();
    for event in &read.cache.events {
        let id = event.recording_policy_id();
        if !id.is_some_and(|id| listed.contains(&id)) {
            continue;
        }
        // A copy can have joined another app's meeting. Its Auto is not for this call, nor
        // are its other IDs.
        let ours = suits(event, app);
        let saved = Saved::read(shared, read, event);
        let rule = saved.rule();
        rules.push(rule.map(|rule| rule.filter(|rule| ours || rule.policy != EventPolicy::Auto)));
        for id in saved.ids {
            if ours && !ids.contains(&id) {
                ids.push(id);
            }
        }
    }
    if rules.is_empty() {
        return None;
    }
    let chosen = rules.into_iter().filter(|rule| *rule != Ok(None));
    let choice = sampled_choice(chosen.collect::<Result<_, _>>().map(most_careful));
    // While another calendar can't be read, this one can only restrict. The rest is a doubt.
    let doubt = read.incomplete && choice != choice.at_most_ask();
    let choice = if doubt {
        PolicyChoice::IncompleteCalendar
    } else {
        choice
    };
    Some((choice, ids))
}

/// [`policy_at`] for one poll, which reads the calendars only when an app holds the mic.
pub(crate) fn detection_policy(
    shared: &Shared,
    cached: &OnceCell<Option<CalendarRead>>,
    app: &str,
    at: DateTime<Utc>,
) -> (PolicyChoice, Vec<String>) {
    let read = cached.get_or_init(|| read_calendars(shared));
    policy_at(shared, read.as_ref(), app, at)
}

/// What the calendar says about a call of `app` at this time. An explicit occurrence choice
/// replaces the app rule; everything else, including a legacy saved choice and any failed or
/// incomplete read, can only lower it.
fn policy_at(
    shared: &Shared,
    read: Option<&CalendarRead>,
    app: &str,
    at: DateTime<Utc>,
) -> (PolicyChoice, Vec<String>) {
    let doubt = (PolicyChoice::IncompleteCalendar, Vec::new());
    let Some(read) = read else {
        return doubt;
    };
    let fitting = read.cache.events.iter();
    let mut fitting = fitting.filter(|event| event.is_detection_candidate(app, at));
    let clear = read.cache.detection_event_id(app, at).is_some();
    let found = if clear && let Some(event) = fitting.next() {
        let saved = Saved::read(shared, read, event);
        (sampled_choice(saved.rule()), saved.ids)
    } else {
        // Nothing fits, or it is unclear which event this is. Then the call may be
        // the restricted one: only silence it when every event says so, else ask.
        let limits: Vec<_> = fitting
            .map(|event| match Saved::read(shared, read, event).rule() {
                Ok(choice) => choice.map_or(Policy::Auto, |choice| to_detection(choice.policy)),
                Err(()) => Policy::Off,
            })
            .collect();
        let cap = match (limits.iter().min(), limits.iter().max()) {
            (None | Some(Policy::Auto), _) => Policy::Auto,
            (_, Some(Policy::Off)) => Policy::Off,
            _ => Policy::Ask,
        };
        (PolicyChoice::Cap(cap), Vec::new())
    };
    // A Don't record that can be seen holds, whatever the calendar that can't be read says.
    let off = matches!(
        found.0,
        PolicyChoice::Cap(Policy::Off) | PolicyChoice::Override(Policy::Off)
    );
    if read.incomplete && !off {
        doubt
    } else {
        found
    }
}

/// A saved explicit choice replaces the app rule. No file leaves it alone, a
/// legacy file only lowers it, and an unreadable one stops the detection.
fn sampled_choice(stored: Result<Option<EventPolicyChoice>, ()>) -> PolicyChoice {
    match stored {
        Ok(None) => PolicyChoice::Cap(Policy::Auto),
        Ok(Some(chosen)) => detection_choice(chosen),
        Err(()) => PolicyChoice::Cap(Policy::Off),
    }
}

fn detection_choice(chosen: EventPolicyChoice) -> PolicyChoice {
    let policy = to_detection(chosen.policy);
    if chosen.explicit_override {
        PolicyChoice::Override(policy)
    } else {
        PolicyChoice::Cap(policy)
    }
}

/// What is saved about one meeting: the one answer that is shown, changed and enforced.
pub(crate) struct Saved {
    /// Every event ID, the one it is listed under first.
    ids: Vec<String>,
    whole: Vec<String>,
    /// The occurrence's own choice, and whether it replaces the app rule.
    own: Option<SavedChoice>,
    explicit: bool,
    series: Option<SavedChoice>,
}

impl Saved {
    pub(crate) fn read(shared: &Shared, read: &CalendarRead, event: &CalendarEvent) -> Self {
        let id = event.recording_policy_id();
        let ids = id.map_or_else(Vec::new, |id| read.ids(&id));
        let (whole, repeats) = read.series.ids(event);
        let saved = |ids: &[String]| {
            let files = ids.iter().map(|id| event_policy(&shared.cfg.data_dir, id));
            match files.collect::<Result<_, _>>().map(most_careful) {
                Ok(None) => (None, false),
                Ok(Some(choice)) => {
                    let saved = SavedChoice::Policy(choice.policy);
                    (Some(saved), choice.explicit_override)
                }
                Err(error) => {
                    tracing::warn!(
                        code = error.code(),
                        "could not read a saved recording policy"
                    );
                    (Some(SavedChoice::Unreadable), false)
                }
            }
        };
        let (own, explicit) = saved(&ids);
        let series = match saved(&whole).0 {
            None => repeats.then_some(SavedChoice::Default),
            Some(SavedChoice::Policy(EventPolicy::Auto)) => Some(SavedChoice::Unreadable),
            saved => saved,
        };
        Self {
            ids,
            whole,
            own,
            explicit,
            series,
        }
    }

    /// The choice in force: the occurrence's own, else the series', which can only lower the
    /// app rule. An error when a file can't be read.
    pub(crate) fn rule(&self) -> Result<Option<EventPolicyChoice>, ()> {
        let policy = match self.own.or(self.series) {
            None | Some(SavedChoice::Default) => return Ok(None),
            Some(SavedChoice::Unreadable) => return Err(()),
            Some(SavedChoice::Policy(policy)) => policy,
        };
        Ok(Some(EventPolicyChoice {
            policy,
            explicit_override: self.explicit,
        }))
    }
}

/// The most careful choice saved under any of a meeting's event IDs. "Record
/// automatically" replaces the app rule only when it was saved under every ID:
/// events joined by mistake must not lift it.
fn most_careful(choices: Vec<Option<EventPolicyChoice>>) -> Option<EventPolicyChoice> {
    let everywhere = choices
        .iter()
        .all(|choice| choice.is_some_and(|c| c.explicit_override));
    let chosen = choices.into_iter().flatten();
    let mut chosen = chosen.min_by_key(|c| (to_detection(c.policy), !c.explicit_override));
    if let Some(choice) = &mut chosen
        && choice.policy == EventPolicy::Auto
    {
        choice.explicit_override = everywhere;
    }
    chosen
}

pub(crate) fn set_policy(
    shared: &Shared,
    event_id: &str,
    policy: Option<EventPolicy>,
    explicit_override: bool,
    series: bool,
) -> Reclassified {
    if series && policy == Some(EventPolicy::Auto) {
        return Err(IpcError::from(broscribe_core::Error::InvalidInput(
            "a series can be set to ask or never, but not to record automatically".into(),
        )));
    }
    let (read, _) = cached_calendars(shared, false)?;
    let (cache, incomplete) = (&read.cache, read.incomplete);
    // The caller may know the meeting by the ID it has in another source.
    let ids = read.ids(event_id);
    let event_id = ids[0].as_str();
    let now = Utc::now();
    let Some(event) = cache.events.iter().find(|event| {
        event.is_upcoming(now) && event.recording_policy_id().as_deref() == Some(event_id)
    }) else {
        return Err(IpcError::new(
            "not_found",
            "no upcoming calendar occurrence has that ID",
        ));
    };
    let saved = Saved::read(shared, &read, event);
    if series && saved.series.is_none() {
        return Err(IpcError::new(
            "not_repeating",
            "This event is not known to repeat, so its series cannot take a choice.",
        ));
    }
    // Under the locks of a start and of a poll. Either they follow this choice, or the call
    // is already recorded, or its Record answered, and this choice is not about it.
    let session = lock(&shared.session);
    let recording = session.as_ref().and_then(|active| active.app.as_deref());
    let mut detector = lock(&shared.detector);
    let settled = |open: &OpenDetection| {
        let answered = open.state == DetectState::Active && open.policy == Policy::Ask;
        answered || recording == Some(&open.app_id)
    };
    if let Some(detector) = detector.as_ref().filter(|_| !series) {
        let open = detector.open_detections();
        if !open.is_empty()
            && cache.events.iter().any(|event| {
                event.recording_policy_id().as_deref() == Some(event_id)
                    && pending_for(&open, event, &ids).is_some_and(settled)
            })
        {
            return Err(IpcError::new(
                "already_detected",
                "BroScribe already detected this call. Its recording policy could not be changed.",
            ));
        }
    }
    // Every ID, so the choice holds when only one of the sources can be read.
    let targets = if series { &saved.whole } else { &ids };
    targets
        .iter()
        .try_for_each(|id| match policy {
            Some(policy) => set_event_policy(&shared.cfg.data_dir, id, policy, explicit_override),
            None => clear_event_policy(&shared.cfg.data_dir, id),
        })
        .map_err(|error| {
            let public = error.public();
            IpcError::new(public.code, public.message)
        })?;
    let saved = Saved::read(shared, &read, event);
    let auto = explicit_override && policy == Some(EventPolicy::Auto);
    let events = detector.as_mut().map(|detector| {
        let judged = |app: &str| Some(app) != recording;
        let answers =
            |app: &str, call: &[String]| auto && suits(event, app) && same_occurrence(call, &ids);
        rejudge(shared, detector, Some(&read), judged, answers)
    });
    // Missing sources can hide another restriction. They must never prevent
    // silencing a matching hold, or authorize a more permissive change. A series
    // never starts a held call: an older choice for this occurrence could.
    if !series
        && (!incomplete || policy == Some(EventPolicy::Never))
        && let Some(app) = event.app.as_deref()
        && let Some(detector) = detector.as_mut()
        && detector.is_off_held(app)
        && cache
            .detection_event_id(app, detector.reading().wall.into())
            .as_deref()
            == Some(event_id)
    {
        detector.update_off_held(app, &ids, Some(sampled_choice(saved.rule())));
    }
    drop(detector);
    drop(session);
    // The answer is what the agenda says from now on. The choice is saved even without it.
    let agenda = upcoming(shared, UPCOMING_MAX, None, false, false).unwrap_or_default();
    let mut rows = agenda["events"].as_array().into_iter().flatten();
    let row = rows.find(|row| row["event_id"] == event_id);
    let mut reply = row.cloned().unwrap_or_default();
    reply["event_id"] = json!(event_id);
    reply["policy"] = json!(policy);
    Ok((reply, events.unwrap_or_default()))
}

fn policy_label(effective: Option<EventPolicy>) -> &'static str {
    match effective {
        Some(EventPolicy::Auto) => "Will record automatically",
        Some(EventPolicy::Ask) => "Will ask before recording",
        Some(EventPolicy::Never) => "Won’t record automatically",
        None => "Recording policy unconfirmed",
    }
}

fn to_detection(policy: EventPolicy) -> Policy {
    match policy {
        EventPolicy::Auto => Policy::Auto,
        EventPolicy::Ask => Policy::Ask,
        EventPolicy::Never => Policy::Off,
    }
}

fn from_detection(policy: Policy) -> EventPolicy {
    match policy {
        Policy::Auto => EventPolicy::Auto,
        Policy::Ask => EventPolicy::Ask,
        Policy::Off => EventPolicy::Never,
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use broscribe_detect::{Clock as _, DetectEvent, DetectRules, FakeClock, PolicyOverrides};
    use broscribe_integrations::IntegrationId;
    use broscribe_platform::{
        MicUser, WindowInfo,
        fakes::{FakeMicUsageMonitor, FakeWindowInspector},
    };
    use chrono::TimeDelta;
    use proptest::prelude::*;

    #[test]
    fn large_agenda_fits_wire_budget_and_keeps_next_guest_list_and_all_occurrences() {
        let now = Utc::now();
        let attendees = (0..150)
            .map(|i| {
                json!({
                    "name":format!("Synthetic participant {i:03}"),
                    "email":format!("participant-{i:03}@example.invalid"),
                    "is_self":false,"person_id":null
                })
            })
            .collect::<Vec<_>>();
        let events = (0..100)
            .map(|i| {
                let start = now + TimeDelta::minutes(i - 20);
                serde_json::from_value::<UpcomingEvent>(json!({
                    "event_id":i.to_string(),"start":start,"end":start+TimeDelta::minutes(10),
                    "join_links":[],"meeting_app_detected":false,"attendees":attendees,
                    "policy_overridden":false,"policy_applies":false,"policy_label":"Ask"
                }))
                .unwrap()
            })
            .collect();
        let agenda = UpcomingCalendar {
            read_at: now,
            sources: vec![],
            events,
        };
        assert!(serde_json::to_vec(&agenda).unwrap().len() > broscribe_ipc::MAX_LINE_BYTES);
        let wire = agenda_value(agenda).unwrap();
        assert!(serde_json::to_vec(&wire).unwrap().len() < broscribe_ipc::MAX_LINE_BYTES - 4096);
        let saved: UpcomingCalendar = serde_json::from_value(wire).unwrap();
        assert_eq!(saved.events.len(), 100);
        assert!(saved.events[0].details_omitted);
        assert_eq!(saved.events[20].attendees.len(), 150);
        assert!(
            saved
                .events
                .iter()
                .enumerate()
                .all(|(i, e)| e.event_id.as_ref() == Some(&i.to_string()))
        );
    }

    fn prop_config(long_cases: u32) -> ProptestConfig {
        let cases = std::env::var("PROPTEST_CASES")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or_else(|| {
                let long = std::env::var("BROSCRIBE_PROPTEST_LONG")
                    .ok()
                    .is_some_and(|v| !v.is_empty() && v != "0");
                if long { long_cases } else { 64 }
            });
        ProptestConfig {
            cases,
            source_file: Some(file!()),
            ..ProptestConfig::default()
        }
    }

    fn policy_strategy() -> impl Strategy<Value = Policy> {
        prop_oneof![Just(Policy::Off), Just(Policy::Ask), Just(Policy::Auto)]
    }

    fn event_policy_strategy() -> impl Strategy<Value = EventPolicy> {
        prop_oneof![
            Just(EventPolicy::Never),
            Just(EventPolicy::Ask),
            Just(EventPolicy::Auto),
        ]
    }

    #[derive(Clone, Copy, Debug)]
    enum CacheReadOutcome {
        OkComplete,
        Incomplete,
        ReadError,
    }

    fn cache_outcome_strategy() -> impl Strategy<Value = CacheReadOutcome> {
        prop_oneof![
            Just(CacheReadOutcome::OkComplete),
            Just(CacheReadOutcome::Incomplete),
            Just(CacheReadOutcome::ReadError),
        ]
    }

    fn event_choice_strategy() -> impl Strategy<Value = EventPolicyChoice> {
        (event_policy_strategy(), any::<bool>()).prop_map(|(policy, explicit_override)| {
            EventPolicyChoice {
                policy,
                explicit_override,
            }
        })
    }

    #[derive(Clone, Copy, Debug)]
    enum StoredEventChoice {
        None,
        Choice(EventPolicyChoice),
        Corrupt,
    }

    fn stored_choice_strategy() -> impl Strategy<Value = StoredEventChoice> {
        prop_oneof![
            Just(StoredEventChoice::None),
            event_choice_strategy().prop_map(StoredEventChoice::Choice),
            Just(StoredEventChoice::Corrupt),
        ]
    }

    fn make_event(
        id: &str,
        app: Option<&str>,
        start: DateTime<Utc>,
        duration_mins: i64,
        uid: Option<&str>,
        occ: Option<DateTime<Utc>>,
    ) -> CalendarEvent {
        CalendarEvent {
            id: id.into(),
            integration: IntegrationId::Google,
            title: Some("Synthetic Call".into()),
            start,
            end: start + TimeDelta::minutes(duration_mins),
            join_links: Vec::new(),
            app: app.map(str::to_owned),
            attendees: Vec::new(),
            account_generation: None,
            remote: None,
            google: None,
            ical_uid: uid.map(str::to_owned),
            series_id: None,
            occurrence_id: occ.map(|t| t.to_rfc3339()),
        }
    }

    proptest! {
        #![proptest_config(prop_config(2000))]

        #[test]
        fn prop_policy_round_trips_and_labels_match_design_table(
            policy in policy_strategy(),
            effective in proptest::option::of(event_policy_strategy()),
        ) {
            prop_assert_eq!(to_detection(from_detection(policy)), policy);
            let label = policy_label(effective);
            match effective {
                Some(EventPolicy::Auto) => prop_assert_eq!(label, "Will record automatically"),
                Some(EventPolicy::Ask) => prop_assert_eq!(label, "Will ask before recording"),
                Some(EventPolicy::Never) => prop_assert_eq!(label, "Won’t record automatically"),
                None => prop_assert_eq!(label, "Recording policy unconfirmed"),
            }
        }

        #[test]
        fn prop_describe_policy_respects_app_cap_and_title_dependence(
            configured in policy_strategy(),
            without_title in proptest::option::of(policy_strategy()),
            config_unreadable in any::<bool>(),
            off_held in any::<bool>(),
            detected_now in any::<bool>(),
            chosen in proptest::option::of(event_choice_strategy()),
            has_conflict_copy in any::<bool>(),
            has_stable_id in any::<bool>(),
            app_known in any::<bool>(),
        ) {
            let start = "2026-11-25T15:00:00Z".parse::<DateTime<Utc>>().unwrap();
            let event = make_event(
                "ev-1",
                app_known.then_some("teams"),
                start,
                30,
                has_stable_id.then_some("uid-1"),
                has_stable_id.then_some(start),
            );
            let mut events = vec![event.clone()];
            if has_conflict_copy {
                events.push(make_event(
                    "ev-2",
                    Some("teams"),
                    start,
                    30,
                    Some("uid-2"),
                    Some(start),
                ));
            }
            let cache = CalendarCache { events };
            let mut apps = BTreeMap::new();
            apps.insert(
                "teams".to_owned(),
                AppPolicy {
                    configured,
                    without_title,
                    config_unreadable,
                    silenced_at: off_held.then_some(start),
                    rearm: None,
                    detected_at: detected_now.then_some(start),
                },
            );
            let event_id = event.recording_policy_id();
            let (policy, effective, detected) =
                describe_policy(&apps, &cache, &event, &Vec::from_iter(event_id), chosen);

            if !app_known {
                prop_assert_eq!(policy, chosen.map(|c| c.policy));
                prop_assert_eq!(effective, None);
                prop_assert!(!detected);
            } else {
                let desired = chosen.map_or_else(|| from_detection(configured), |c| c.policy);
                prop_assert_eq!(policy, Some(desired));
                let uniquely_matched = has_stable_id && !has_conflict_copy;
                if off_held && uniquely_matched {
                    prop_assert_eq!(effective, Some(EventPolicy::Never));
                    prop_assert_eq!(detected, detected_now);
                    return Ok(());
                }
                let explicit = chosen.is_some_and(|c| c.explicit_override);
                let decided = if explicit {
                    let chosen_policy = to_detection(desired);
                    if config_unreadable {
                        chosen_policy.min(Policy::Ask)
                    } else {
                        chosen_policy
                    }
                } else {
                    configured.min(to_detection(desired))
                };
                let min_without = decided.min(without_title.unwrap_or(decided));
                if uniquely_matched && min_without == decided {
                    prop_assert_eq!(effective, Some(from_detection(decided)));
                    // Only an explicit choice can exceed the configured app policy,
                    // and unreadable config still caps it at Ask.
                    prop_assert!(explicit || to_detection(effective.unwrap()) <= configured);
                    prop_assert!(!(config_unreadable && explicit && effective == Some(EventPolicy::Auto)));
                } else {
                    prop_assert_eq!(effective, None);
                }
            }
        }

        #[test]
        fn prop_auto_start_decision_matches_calendar_and_failure_rules(
            app_policy in policy_strategy(),
            cache_outcome in cache_outcome_strategy(),
            event_matches in any::<bool>(),
            stored_choice in stored_choice_strategy(),
            reload_to in policy_strategy(),
        ) {
            let tmp = tempfile::tempdir().unwrap();
            let clock = FakeClock::new();
            let now: DateTime<Utc> = clock.wall().into();
            let event = make_event(
                "ev-main",
                Some("zoom"),
                now + TimeDelta::minutes(2),
                30,
                Some("uid-main"),
                Some(now + TimeDelta::minutes(2)),
            );
            let id = event.recording_policy_id().unwrap();
            let cache = if event_matches {
                CalendarCache { events: vec![event] }
            } else {
                CalendarCache { events: Vec::new() }
            };

            match stored_choice {
                StoredEventChoice::None => {}
                StoredEventChoice::Choice(choice) => {
                    set_event_policy(tmp.path(), &id, choice.policy, choice.explicit_override)
                        .unwrap();
                }
                StoredEventChoice::Corrupt => {
                    let dir = tmp.path().join("calendar-policies");
                    std::fs::create_dir_all(&dir).unwrap();
                    std::fs::write(dir.join(format!("{id}.json")), b"{not-json").unwrap();
                }
            }

            let mic = FakeMicUsageMonitor::default();
            mic.set(vec![MicUser {
                pid: 42,
                bundle_id: Some("us.zoom.xos".into()),
                ..Default::default()
            }]);
            let windows = FakeWindowInspector {
                windows: vec![WindowInfo {
                    pid: 42,
                    app: "Zoom".into(),
                    bundle_id: Some("us.zoom.xos".into()),
                    title: Some("Zoom Meeting".into()),
                }],
            };

            let rules = DetectRules::builtin().unwrap();
            let mut detector = Detector::new(rules, Box::new(mic), Box::new(windows), Box::new(clock));
            let mut overrides = PolicyOverrides::new();
            overrides.insert("zoom".into(), app_policy);
            let _ = detector.set_policies(overrides, None, false);

            let compute_choice = |app: &str, at: DateTime<Utc>| -> (PolicyChoice, Vec<String>) {
                match cache_outcome {
                    CacheReadOutcome::ReadError | CacheReadOutcome::Incomplete => {
                        (PolicyChoice::IncompleteCalendar, Vec::new())
                    }
                    CacheReadOutcome::OkComplete => {
                        let Some(matched_id) = cache.detection_event_id(app, at) else {
                            return (PolicyChoice::Cap(Policy::Auto), Vec::new());
                        };
                        (
                            sampled_choice(event_policy(tmp.path(), &matched_id).map_err(drop)),
                            vec![matched_id],
                        )
                    }
                }
            };

            let events = detector
                .poll_with_event_policy(|app, at, _| Some(compute_choice(app, at.wall.into())))
                .unwrap();

            // The decision table, written out independently of `sampled_choice`.
            let decide = |app_policy: Policy| match cache_outcome {
                CacheReadOutcome::ReadError | CacheReadOutcome::Incomplete => {
                    app_policy.min(Policy::Ask)
                }
                CacheReadOutcome::OkComplete if !event_matches => app_policy,
                CacheReadOutcome::OkComplete => match stored_choice {
                    StoredEventChoice::None => app_policy,
                    StoredEventChoice::Choice(c) if c.explicit_override => to_detection(c.policy),
                    StoredEventChoice::Choice(c) => app_policy.min(to_detection(c.policy)),
                    StoredEventChoice::Corrupt => Policy::Off,
                },
            };
            let expected_effective = decide(app_policy);

            match expected_effective {
                Policy::Off => {
                    // Off is ALWAYS silent: never auto-start, never prompt.
                    prop_assert!(
                        events.is_empty(),
                        "Policy::Off must stay silent, got: {:?}",
                        events
                    );
                }
                Policy::Ask => {
                    // Authority/cache failure or Ask policy MUST show normal Record/Ignore prompt,
                    // NEVER automatic start.
                    prop_assert_eq!(events.len(), 1);
                    prop_assert!(
                        matches!(&events[0], DetectEvent::AskUser { app_id, .. } if app_id == "zoom"),
                        "expected AskUser, got: {:?}",
                        events
                    );
                }
                Policy::Auto => {
                    // Only reachable when the cache read succeeded cleanly and nothing restricted it.
                    prop_assert!(matches!(cache_outcome, CacheReadOutcome::OkComplete));
                    prop_assert_eq!(events.len(), 1);
                    prop_assert!(
                        matches!(
                            &events[0],
                            DetectEvent::MeetingDetected {
                                app_id,
                                policy: Policy::Auto,
                                ..
                            } if app_id == "zoom"
                        ),
                        "expected MeetingDetected(Auto), got: {:?}",
                        events
                    );
                }
            }

            // Reloading the app policy afterwards never lifts an open detection past
            // what the same calendar choice allows under the new rule.
            let mut next_overrides = PolicyOverrides::new();
            next_overrides.insert("zoom".into(), reload_to);
            let reclassified = detector.set_policies(next_overrides, None, false);
            for ev in &reclassified {
                if let DetectEvent::MeetingDetected { .. } = ev {
                    prop_assert!(
                        decide(reload_to) == Policy::Auto,
                        "reclassify raised an open detection above the calendar choice: {:?}",
                        ev
                    );
                }
            }
        }
    }
}
