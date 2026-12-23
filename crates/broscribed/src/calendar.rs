//! Serve the agenda from authority-checked local copies and apply
//! per-occurrence recording policies to new detections.

use std::{
    cell::{OnceCell, RefCell},
    collections::{BTreeMap, HashMap},
    path::Path,
};

use broscribe_core::calendar::EventRecordingPolicy as EventPolicy;
use broscribe_detect::{Detector, OpenDetection, Policy, PolicyChoice, Rearm, same_occurrence};
use broscribe_integrations::{
    CalendarCache, CalendarEvent, IntegrationError,
    upcoming::{
        AttendeeMatcher, EventPolicyChoice, UPCOMING_MAX, UpcomingAttendee, UpcomingCalendar,
        UpcomingEvent, clear_event_policy, event_policy, set_event_policy,
    },
};
use broscribe_ipc::IpcError;
use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::{
    daemon::{Shared, lock},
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
    let lookup = CalendarLookup::new(cache);
    let people = if rows.iter().all(|event| event.attendees.is_empty()) {
        Vec::new()
    } else {
        shared.lib.list_people()?
    };
    let matcher = AttendeeMatcher::new(&people);
    let (apps, open) = {
        let detector = lock(&shared.detector);
        (
            app_policies(detector.as_ref()),
            detector
                .as_ref()
                .map(Detector::open_detections)
                .unwrap_or_default(),
        )
    };

    let events = rows
        .into_iter()
        .map(|event| {
            let event_id = event.recording_policy_id();
            let ids = event_id.as_deref().map_or_else(Vec::new, |id| read.ids(id));
            let choice = read_policy(shared, &ids);
            let chosen = choice.as_ref().ok().copied().flatten();
            let app_policy = event
                .app
                .as_deref()
                .and_then(|app| apps.get(app))
                .map(|facts| from_detection(facts.configured));
            let (mut policy, mut effective_policy, mut detected) =
                describe_policy(&apps, &lookup, event, &ids, chosen);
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
                            && lookup
                                .detection_event_id(&detection.app_id, sample.detected_at.into())
                                .as_deref()
                                == Some(id))
                });
                effective_policy = detected.then(|| from_detection(detection.policy));
            }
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
                policy_overridden: chosen.is_some(),
                explicit_override: chosen.is_some_and(|choice| choice.explicit_override),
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
            detection
                .sample
                .as_ref()
                .is_some_and(|sample| same_occurrence(&sample.occurrence_ids, ids))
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

type DetectionMemo = HashMap<(String, DateTime<Utc>), Option<String>>;

/// Request-scoped per-app and per-identity index over [`CalendarCache::events`]
/// with `(app, at)` memoization, matching [`CalendarCache::detection_event_id`]
/// identically while avoiding O(R × E) full-calendar scans on `calendar.upcoming`.
struct CalendarLookup<'a> {
    by_app: HashMap<&'a str, Vec<&'a CalendarEvent>>,
    by_identity: HashMap<&'a str, Vec<&'a CalendarEvent>>,
    memo: RefCell<DetectionMemo>,
}

impl<'a> CalendarLookup<'a> {
    fn new(cache: &'a CalendarCache) -> Self {
        let mut by_app: HashMap<&'a str, Vec<&'a CalendarEvent>> = HashMap::new();
        let mut by_identity: HashMap<&'a str, Vec<&'a CalendarEvent>> = HashMap::new();
        for event in &cache.events {
            if let Some(app) = event.app.as_deref() {
                by_app.entry(app).or_default().push(event);
            }
            if let Some(key) = event.identity_key() {
                by_identity.entry(key).or_default().push(event);
            }
        }
        Self {
            by_app,
            by_identity,
            memo: RefCell::new(HashMap::new()),
        }
    }

    fn detection_event_id(&self, app: &str, at: DateTime<Utc>) -> Option<String> {
        let key = (app.to_owned(), at);
        if let Some(cached) = self.memo.borrow().get(&key) {
            return cached.clone();
        }
        let result = (|| {
            let candidates = self.by_app.get(app)?;
            let mut matches = candidates
                .iter()
                .copied()
                .filter(|event| event.is_detection_candidate(app, at));
            let first = matches.next()?;
            let id = first.recording_policy_id()?;
            if !matches.all(|event| {
                event.start == first.start
                    && event.end == first.end
                    && event.recording_policy_id().as_ref() == Some(&id)
            }) {
                return None;
            }
            if let Some(siblings) = self.by_identity.get(first.identity_key()?)
                && siblings.iter().any(|event| {
                    (event.app != first.app || event.start != first.start || event.end != first.end)
                        && event.recording_policy_id().as_ref() == Some(&id)
                })
            {
                return None;
            }
            Some(id)
        })();
        self.memo.borrow_mut().insert(key, result.clone());
        result
    }
}

fn describe_policy(
    apps: &BTreeMap<String, AppPolicy>,
    lookup: &CalendarLookup<'_>,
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
        |at| event_id.is_some() && lookup.detection_event_id(app, at).as_deref() == event_id;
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

/// Sample only once per poll, lazily, when an app with a matching rule holds
/// the mic. The machine keeps the result until this detection ends. An
/// explicit occurrence choice replaces the app rule; everything else, including
/// a legacy saved choice and any failed or incomplete read, can only lower it.
pub(crate) fn detection_policy(
    shared: &Shared,
    cached: &OnceCell<Option<CalendarRead>>,
    app: &str,
    at: DateTime<Utc>,
) -> (PolicyChoice, Vec<String>) {
    let read = cached.get_or_init(|| match cached_calendars(shared, false) {
        Ok((read, _)) => Some(read),
        Err(error) => {
            tracing::warn!(code = %error.code, "could not check the cached calendar recording policy");
            None
        }
    });
    let Some(read) = read.as_ref().filter(|read| !read.incomplete) else {
        return (PolicyChoice::IncompleteCalendar, Vec::new());
    };
    let Some(id) = read.cache.detection_event_id(app, at) else {
        // Nothing fits, or it is unclear which event this is. Then the call may be
        // the restricted one: only silence it when every event says so, else ask.
        let fitting = read.cache.events.iter();
        let limits: Vec<_> = fitting
            .filter(|event| event.is_detection_candidate(app, at))
            .map(|event| event.recording_policy_id().map(|id| read.ids(&id)))
            .map(|ids| match read_policy(shared, &ids.unwrap_or_default()) {
                Ok(choice) => choice.map_or(Policy::Auto, |choice| to_detection(choice.policy)),
                Err(_) => Policy::Ask,
            })
            .collect();
        let cap = match (limits.iter().min(), limits.iter().max()) {
            (None | Some(Policy::Auto), _) => Policy::Auto,
            (_, Some(Policy::Off)) => Policy::Off,
            _ => Policy::Ask,
        };
        return (PolicyChoice::Cap(cap), Vec::new());
    };
    let ids = read.ids(&id);
    (sampled_choice(read_policy(shared, &ids)), ids)
}

/// A saved explicit choice replaces the app rule. No file leaves it alone, a
/// legacy file only lowers it, and an unreadable one stops the detection.
fn sampled_choice(stored: Result<Option<EventPolicyChoice>, IntegrationError>) -> PolicyChoice {
    match stored {
        Ok(None) => PolicyChoice::Cap(Policy::Auto),
        Ok(Some(chosen)) => detection_choice(chosen),
        Err(_) => PolicyChoice::Cap(Policy::Off),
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

/// The most careful choice saved under any of a meeting's event IDs. One
/// unreadable file fails it. "Record automatically" replaces the app rule only
/// when it was saved under every ID: events joined by mistake must not lift it.
pub(crate) fn read_policy(
    shared: &Shared,
    ids: &[String],
) -> Result<Option<EventPolicyChoice>, IntegrationError> {
    let choices = ids
        .iter()
        .map(|id| event_policy(&shared.cfg.data_dir, id))
        .collect::<Result<Vec<_>, _>>()
        .inspect_err(|error| {
            tracing::warn!(
                code = error.code(),
                "could not read a calendar recording policy"
            );
        })?;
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
    Ok(chosen)
}

pub(crate) fn set_policy(
    shared: &Shared,
    event_id: &str,
    policy: Option<EventPolicy>,
    explicit_override: bool,
) -> Result<Value, IpcError> {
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
    // Polls sample the saved cap under the same lock. Either the write
    // wins and the next detection reads it, or the detection wins and the
    // caller is told that this change cannot govern that call.
    let mut detector = lock(&shared.detector);
    if let Some(detector) = detector.as_ref() {
        let open = detector.open_detections();
        if !open.is_empty()
            && cache.events.iter().any(|event| {
                event.recording_policy_id().as_deref() == Some(event_id)
                    && pending_for(&open, event, &ids).is_some()
            })
        {
            return Err(IpcError::new(
                "already_detected",
                "BroScribe already detected this call. Its recording policy could not be changed.",
            ));
        }
    }
    // `None` returns the occurrence to the app rule.
    let chosen = policy.map(|policy| EventPolicyChoice {
        policy,
        explicit_override,
    });
    // Every ID, so the choice holds when only one of the sources can be read.
    ids.iter()
        .try_for_each(|id| match chosen {
            Some(chosen) => set_event_policy(
                &shared.cfg.data_dir,
                id,
                chosen.policy,
                chosen.explicit_override,
            ),
            None => clear_event_policy(&shared.cfg.data_dir, id),
        })
        .map_err(|error| {
            let public = error.public();
            IpcError::new(public.code, public.message)
        })?;
    // Missing sources can hide another restriction. They must never prevent
    // silencing a matching hold, or authorize a more permissive change.
    if (!incomplete || policy == Some(EventPolicy::Never))
        && let Some(app) = event.app.as_deref()
        && let Some(detector) = detector.as_mut()
        && detector.is_off_held(app)
        && cache
            .detection_event_id(app, detector.reading().wall.into())
            .as_deref()
            == Some(event_id)
    {
        detector.update_off_held(app, &ids, chosen.map(detection_choice));
    }
    let effective_policy = if incomplete {
        None
    } else {
        let apps = app_policies(detector.as_ref());
        let lookup = CalendarLookup::new(cache);
        describe_policy(&apps, &lookup, event, &ids, chosen).1
    };
    drop(detector);
    Ok(json!({
        "event_id": event_id,
        "policy": policy,
        "explicit_override": chosen.is_some_and(|chosen| chosen.explicit_override),
        "effective_policy": effective_policy,
        "policy_label": policy_label(effective_policy),
    }))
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
            let lookup = CalendarLookup::new(&cache);
            let (policy, effective, detected) =
                describe_policy(&apps, &lookup, &event, &Vec::from_iter(event_id), chosen);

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
                            sampled_choice(event_policy(tmp.path(), &matched_id)),
                            vec![matched_id],
                        )
                    }
                }
            };

            let events = detector
                .poll_with_event_policy(|app, at| compute_choice(app, at.wall.into()))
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

    #[test]
    fn calendar_lookup_matches_cache_detection_event_id_with_conflicts() {
        use chrono::TimeZone;
        let base = Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap();
        let make = |uid: &str, app: &str, start_min: i64, dur_min: i64| -> CalendarEvent {
            serde_json::from_value(serde_json::json!({
                "id": format!("{uid}-{app}-{start_min}"),
                "integration": "google",
                "title": "Synthetic",
                "start": base + chrono::TimeDelta::minutes(start_min),
                "end": base + chrono::TimeDelta::minutes(start_min + dur_min),
                "app": app,
                "ical_uid": uid,
                "occurrence_id": (base + chrono::TimeDelta::minutes(start_min)).to_rfc3339(),
            }))
            .unwrap()
        };
        let native = |id: &str, app: &str| CalendarEvent {
            integration: IntegrationId::SystemCalendar,
            ical_uid: None,
            ..make(id, app, 300, 30)
        };
        let cache = CalendarCache {
            events: vec![
                // System calendar events have no UID: one clean, one ambiguous.
                native("n1", "meet"),
                native("n2", "zoom"),
                native("n3", "zoom"),
                make("u1", "zoom", 0, 30),
                // Ambiguous duplicate UID with another app at the same occurrence.
                make("u2", "zoom", 60, 30),
                make("u2", "meet", 60, 30),
                // Two distinct overlapping zoom events at 120..150.
                make("u3", "zoom", 120, 30),
                make("u4", "zoom", 125, 30),
                // Clean non-conflicting teams event.
                make("u5", "teams", 200, 30),
            ],
        };
        let lookup = CalendarLookup::new(&cache);
        for app in ["zoom", "meet", "teams", "unknown"] {
            for offset_min in [-5, 0, 10, 60, 120, 130, 200, 240, 300] {
                let at = base + chrono::TimeDelta::minutes(offset_min);
                assert_eq!(
                    lookup.detection_event_id(app, at),
                    cache.detection_event_id(app, at),
                    "app={app} offset_min={offset_min}"
                );
            }
        }
    }
}
