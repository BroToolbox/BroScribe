//! Cached agenda data and durable recording preferences, independent of provider I/O.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use broscribe_core::{
    PersonId,
    calendar::{AccountRef, EventRecordingPolicy},
    names::folded_name,
    schema::{Person, sha256_hex},
};
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::{Attendee, CalendarCache, CalendarEvent};
use crate::{
    Capability, IntegrationId, Result,
    store::{read_json_opt, remove_file_if_exists, write_json_private},
};

pub const UPCOMING_DEFAULT: usize = 10;
pub const UPCOMING_MAX: usize = 100;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalendarCacheSource {
    pub integration: IntegrationId,
    pub account: Option<AccountRef>,
    pub calendar_status: Capability,
    /// Oldest last-success timestamp across the selected calendars, when all have one.
    pub last_synced_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpcomingCalendar {
    pub read_at: DateTime<Utc>,
    pub sources: Vec<CalendarCacheSource>,
    pub events: Vec<UpcomingEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpcomingEvent {
    /// Absent when the source has no stable identity for this occurrence.
    pub event_id: Option<String>,
    /// Calendar copies disagree about when this occurrence starts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conflicting_start: bool,
    /// Optional invitee and join details were omitted to fit the IPC response.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub details_omitted: bool,
    pub title: Option<String>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub join_links: Vec<String>,
    /// App linked by the cached event.
    pub app: Option<String>,
    pub meeting_app_detected: bool,
    pub attendees: Vec<UpcomingAttendee>,
    /// The user's choice, or the configured app default. Unknown without either.
    pub policy: Option<EventRecordingPolicy>,
    /// Configured app policy, before the event preference and detection rules.
    #[serde(default)]
    pub app_policy: Option<EventRecordingPolicy>,
    pub policy_overridden: bool,
    /// The saved choice replaces the app rule instead of only lowering it.
    #[serde(default)]
    pub explicit_override: bool,
    pub policy_applies: bool,
    /// The policy of a matching detection or what would happen if one starts.
    pub effective_policy: Option<EventRecordingPolicy>,
    pub policy_label: String,
}

impl UpcomingEvent {
    /// Whether this occurrence can take an explicit choice, in either direction
    /// from the app rule. Without a stable event ID nothing can be saved.
    pub fn allows_policy(&self, _choice: EventRecordingPolicy) -> bool {
        self.event_id.is_some()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpcomingAttendee {
    #[serde(flatten)]
    pub attendee: Attendee,
    pub person_id: Option<PersonId>,
}

impl CalendarEvent {
    /// An occurrence starting at or after the read time with a positive duration.
    pub fn is_upcoming(&self, now: DateTime<Utc>) -> bool {
        self.start >= now && self.end > self.start
    }

    /// What names the event's series: the published iCalendar UID, or a system calendar
    /// event's own identifier when it has none. Events with different keys never share a
    /// [`Self::recording_policy_id`].
    pub fn identity_key(&self) -> Option<&str> {
        self.published_uid().or_else(|| {
            // `<identifier>@<original start>`; EventKit adds `/RID=…` to the identifier
            // once an occurrence is edited, and the choice must survive that.
            let id = self.id.rsplit_once('@').map_or(&*self.id, |(id, _)| id);
            let series = id.split("/RID=").next()?;
            (self.integration.is_native_calendar() && !series.trim().is_empty()).then_some(series)
        })
    }

    fn published_uid(&self) -> Option<&str> {
        self.ical_uid
            .as_deref()
            .filter(|uid| !uid.trim().is_empty())
    }

    /// Hash both fields with a length prefix, so arbitrary calendar identifiers cannot
    /// become path components or collide at a separator. Normalize the original start
    /// to UTC without losing subsecond precision. A local ID also carries its source, so
    /// it never equals a published UID's.
    pub fn recording_policy_id(&self) -> Option<String> {
        let identity = self.identity_key()?;
        let original = DateTime::parse_from_rfc3339(self.occurrence_id.as_deref()?).ok()?;
        let mut key = Vec::with_capacity(identity.len() + 40);
        if self.published_uid().is_none() {
            key.extend_from_slice(self.integration.as_str().as_bytes());
        }
        key.extend_from_slice(&(identity.len() as u64).to_be_bytes());
        key.extend_from_slice(identity.as_bytes());
        key.extend_from_slice(&original.timestamp().to_be_bytes());
        key.extend_from_slice(&original.timestamp_subsec_nanos().to_be_bytes());
        Some(sha256_hex(&key))
    }

    /// Whether these are one meeting read from the system calendar and from a provider:
    /// same title and times, and meeting links that do not contradict each other. macOS
    /// publishes no UID to match by, so this never merges events or their IDs.
    pub fn is_copy_of(&self, other: &Self) -> bool {
        fn title(event: &CalendarEvent) -> Option<&str> {
            let title = event.title.as_deref().map(str::trim);
            title.filter(|title| !title.is_empty())
        }
        if self.integration.is_native_calendar() == other.integration.is_native_calendar()
            || (self.start, self.end) != (other.start, other.end)
            || title(self).is_none()
            || title(self) != title(other)
        {
            return false;
        }
        let (own, others) = (self.meeting_addresses(), other.meeting_addresses());
        own.is_empty() || others.is_empty() || own.iter().any(|address| others.contains(address))
    }

    /// Host and path of each meeting link. The query holds passwords and account hints,
    /// except on Webex, where it names the meeting.
    fn meeting_addresses(&self) -> Vec<String> {
        self.join_links
            .iter()
            .filter_map(|link| {
                let app = super::meeting_app(std::slice::from_ref(link))?;
                let address = link.split_once("://")?.1.split('#').next()?;
                let end = address.find('?').filter(|_| app != "webex");
                let address = &address[..end.unwrap_or(address.len())];
                Some(address.trim_end_matches('/').to_ascii_lowercase())
            })
            .collect()
    }

    /// This event's ID, then those of its copies in another source.
    pub fn meeting_ids(&self, events: &[Self]) -> Vec<String> {
        std::iter::once(self)
            .chain(events.iter().filter(|event| event.is_copy_of(self)))
            .filter_map(Self::recording_policy_id)
            .collect()
    }

    /// The agenda's order. Of one meeting's copies, the first is the one Today offers a
    /// choice on, so it speaks for the others.
    pub fn agenda_order(&self) -> (DateTime<Utc>, bool, IntegrationId, &str) {
        (self.start, self.app.is_none(), self.integration, &self.id)
    }

    /// This app could be the call for this event, including up to five minutes
    /// before the scheduled start. Other eligible events can make the link ambiguous.
    pub fn is_detection_candidate(&self, app: &str, at: DateTime<Utc>) -> bool {
        let early = at
            .checked_add_signed(TimeDelta::minutes(5))
            .unwrap_or(DateTime::<Utc>::MAX_UTC);
        self.app.as_deref() == Some(app)
            && self.start <= early
            && at < self.end
            && self.start < self.end
    }
}

impl CalendarCache {
    /// Upcoming starts in chronological order. Copies of one occurrence at the same
    /// scheduled start are shown once. Conflicting start times remain visible.
    pub fn upcoming(&self, now: DateTime<Utc>, limit: usize) -> Vec<&CalendarEvent> {
        self.agenda(now, limit, false)
    }

    /// The Today screen can also show earlier starts on this local date.
    pub fn agenda(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        include_today: bool,
    ) -> Vec<&CalendarEvent> {
        self.agenda_rows(now, limit, include_today, false)
    }

    /// Live needs ongoing occurrences even across midnight. A one-row limit
    /// should prefer an ongoing occurrence over a later start.
    pub fn active_and_upcoming(&self, now: DateTime<Utc>, limit: usize) -> Vec<&CalendarEvent> {
        self.agenda_rows(now, limit, false, true)
    }

    fn agenda_rows(
        &self,
        now: DateTime<Utc>,
        limit: usize,
        include_today: bool,
        include_active: bool,
    ) -> Vec<&CalendarEvent> {
        let today = now.with_timezone(&chrono::Local).date_naive();
        let mut upcoming: Vec<_> = self
            .events
            .iter()
            .filter(|event| {
                event.is_upcoming(now)
                    || (include_active && event.start < now && event.end > now)
                    || (include_today
                        && event.end > event.start
                        && event.start.with_timezone(&chrono::Local).date_naive() == today)
            })
            .collect();
        upcoming.sort_by_key(|event| event.agenda_order());
        let mut seen = BTreeSet::new();
        if !include_today {
            if limit == 0 {
                return Vec::new();
            }
            // Stop deduplicating once the page is full so off-page future
            // events do not compute SHA-256 policy IDs unnecessarily.
            return upcoming
                .into_iter()
                .filter(|event| {
                    event
                        .recording_policy_id()
                        .is_none_or(|id| seen.insert((id, event.start)))
                })
                .take(limit)
                .collect();
        }
        upcoming.retain(|event| {
            event
                .recording_policy_id()
                .is_none_or(|id| seen.insert((id, event.start)))
        });
        // Earlier meetings may fill a busy day. Make room for the next start
        // without changing the order, dropping the oldest past rows first.
        if limit > 0 && upcoming.len() > limit {
            let past = upcoming.partition_point(|event| event.start < now);
            let keep_past = limit.saturating_sub(upcoming.len() - past);
            // Reserve at least one slot for today's history when possible.
            let keep_past = keep_past.max((limit / 2).min(past));
            upcoming.drain(..past.saturating_sub(keep_past));
        }
        upcoming.truncate(limit);
        upcoming
    }

    /// Link a detection only to a unique occurrence of the same app at this time.
    /// Allow up to five minutes for joining early. Overlapping occurrences,
    /// conflicting copies and events without a stable ID yield no policy match.
    pub fn detection_event_id(&self, app: &str, at: DateTime<Utc>) -> Option<String> {
        let mut matches = self
            .events
            .iter()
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
        // A second copy disagreeing on the app or time is also ambiguous.
        if self.events.iter().any(|event| {
            event.identity_key() == first.identity_key()
                && (event.app != first.app || event.start != first.start || event.end != first.end)
                && event.recording_policy_id().as_ref() == Some(&id)
        }) {
            return None;
        }
        Some(id)
    }

    /// Every copy's event ID when a call in this app can only be one meeting read from two
    /// sources; empty otherwise. [`Self::detection_event_id`] finds such copies ambiguous.
    pub fn detection_copy_ids(&self, app: &str, at: DateTime<Utc>) -> Vec<String> {
        let mut matches = self
            .events
            .iter()
            .filter(|event| event.is_detection_candidate(app, at));
        let Some(first) = matches.next() else {
            return Vec::new();
        };
        let mut ids = first.meeting_ids(&self.events);
        let one_meeting = matches.all(|event| {
            event.is_copy_of(first)
                || ((event.start, event.end) == (first.start, first.end)
                    && event.recording_policy_id() == first.recording_policy_id())
        });
        if ids.len() < 2 || !one_meeting {
            ids.clear();
        }
        ids
    }
}

fn policy_path(data_dir: &Path, id: &str) -> Result<PathBuf> {
    if id.len() != 64
        || !id
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(broscribe_core::Error::InvalidInput(
            "expected an event ID from calendar upcoming".into(),
        )
        .into());
    }
    Ok(data_dir
        .join("calendar-policies")
        .join(format!("{id}.json")))
}

/// A saved occurrence preference. Without `explicit_override` it is a legacy
/// choice that only lowers the app rule; with it the choice replaces the rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPolicyChoice {
    pub policy: EventRecordingPolicy,
    #[serde(default)]
    pub explicit_override: bool,
}

/// Files written before explicit overrides hold the bare policy string;
/// new files hold `{policy, explicit_override}`. Anything else (such as a
/// positional JSON array) is rejected so callers fail closed.
struct StoredPolicy(EventPolicyChoice);

impl<'de> Deserialize<'de> for StoredPolicy {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        struct Visitor;

        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = StoredPolicy;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a recording policy string or {policy, explicit_override} object")
            }

            fn visit_str<E: serde::de::Error>(
                self,
                value: &str,
            ) -> std::result::Result<Self::Value, E> {
                let policy = EventRecordingPolicy::deserialize(
                    serde::de::value::StrDeserializer::<E>::new(value),
                )?;
                Ok(StoredPolicy(EventPolicyChoice {
                    policy,
                    explicit_override: false,
                }))
            }

            fn visit_map<M: serde::de::MapAccess<'de>>(
                self,
                map: M,
            ) -> std::result::Result<Self::Value, M::Error> {
                EventPolicyChoice::deserialize(serde::de::value::MapAccessDeserializer::new(map))
                    .map(StoredPolicy)
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

pub fn event_policy(data_dir: &Path, id: &str) -> Result<Option<EventPolicyChoice>> {
    Ok(read_json_opt::<StoredPolicy>(&policy_path(data_dir, id)?)?.map(|stored| stored.0))
}

pub fn set_event_policy(
    data_dir: &Path,
    id: &str,
    policy: EventRecordingPolicy,
    explicit_override: bool,
) -> Result<()> {
    write_json_private(
        &policy_path(data_dir, id)?,
        &EventPolicyChoice {
            policy,
            explicit_override,
        },
    )
}

/// Return the occurrence to the app rule. Clearing nothing is not an error.
pub fn clear_event_policy(data_dir: &Path, id: &str) -> Result<()> {
    remove_file_if_exists(&policy_path(data_dir, id)?)
}

/// Unique matches only. A supplied email takes priority; a name or alias alone
/// cannot override a different known email or an ambiguous email match.
pub struct AttendeeMatcher<'a> {
    emails: BTreeMap<String, Option<&'a Person>>,
    names: BTreeMap<String, Option<&'a Person>>,
}

impl<'a> AttendeeMatcher<'a> {
    pub fn new(people: &'a [Person]) -> Self {
        let mut matcher = Self {
            emails: BTreeMap::new(),
            names: BTreeMap::new(),
        };
        for person in people {
            for email in &person.emails {
                Self::index(
                    &mut matcher.emails,
                    email.trim().to_ascii_lowercase(),
                    person,
                );
            }
            for name in std::iter::once(&person.name).chain(&person.aliases) {
                Self::index(&mut matcher.names, folded_name(name), person);
            }
        }
        matcher
    }

    fn index(map: &mut BTreeMap<String, Option<&'a Person>>, key: String, person: &'a Person) {
        if !key.is_empty() {
            map.entry(key)
                .and_modify(|entry| {
                    if entry.is_some_and(|existing| existing.id != person.id) {
                        *entry = None;
                    }
                })
                .or_insert(Some(person));
        }
    }

    pub fn person_id(&self, attendee: &Attendee) -> Option<PersonId> {
        let email = attendee
            .email
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty());
        if let Some(matched) = email.and_then(|email| self.emails.get(&email.to_ascii_lowercase()))
        {
            return matched.map(|person| person.id.clone());
        }
        let matched = self
            .names
            .get(&folded_name(attendee.name.as_deref()?))?
            .as_ref()?;
        (email.is_none() || matched.emails.is_empty()).then(|| matched.id.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attendees_match_unique_email_then_alias() {
        let person = |id: &str, name| Person::new(PersonId::parse(id).unwrap(), name);
        let mut casey = person("p-000001", "Casey Example");
        casey.emails.push("casey@example.invalid".into());
        let mut drew = person("p-000002", "Drew Example");
        drew.aliases
            .extend(["D. Example".into(), "Ambiguous".into()]);
        let mut sam = person("p-000003", "Sam Example");
        sam.aliases.push("Ambiguous".into());
        let people = [casey, drew, sam];
        let matcher = AttendeeMatcher::new(&people);
        let matches = |name: &str, email: Option<&str>| {
            matcher.person_id(&Attendee {
                name: Some(name.into()),
                email: email.map(str::to_owned),
                is_self: false,
            })
        };
        assert_eq!(
            matches("D. Example", Some(" CASEY@example.invalid ")),
            Some(people[0].id.clone())
        );
        assert_eq!(matches("D. EXAMPLE", None), Some(people[1].id.clone()));
        assert_eq!(
            matches("Casey Example", Some("other@example.invalid")),
            None
        );
        assert_eq!(matches("Ambiguous", None), None);
    }

    #[test]
    fn recurring_policy_is_private_and_bound_to_original_occurrence() {
        let data = tempfile::tempdir().unwrap();
        let start = "2026-11-30T13:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let event = CalendarEvent {
            id: "provider-copy".into(),
            integration: IntegrationId::Google,
            title: None,
            start,
            end: start + TimeDelta::hours(1),
            join_links: vec![],
            app: Some("teams".into()),
            attendees: vec![],
            account_generation: None,
            remote: None,
            google: None,
            ical_uid: Some("synthetic-series".into()),
            occurrence_id: Some(start.to_rfc3339()),
        };
        let id = event.recording_policy_id().unwrap();
        let cache = CalendarCache {
            events: vec![event.clone()],
        };
        let just_after = start + TimeDelta::nanoseconds(1);
        assert!(cache.upcoming(just_after, 10).is_empty());
        let mut later = event.clone();
        later.start += TimeDelta::hours(4);
        later.end += TimeDelta::hours(4);
        let live = CalendarCache {
            events: vec![later.clone(), event.clone()],
        };
        assert_eq!(
            live.active_and_upcoming(just_after, 1)[0].start,
            event.start
        );
        assert_eq!(live.active_and_upcoming(event.end, 1)[0].start, later.start);
        assert_eq!(cache.agenda(just_after, 10, true).len(), 1);
        assert!(
            cache
                .agenda(start + TimeDelta::days(2), 10, true)
                .is_empty()
        );
        assert!(event.is_upcoming(start));
        assert!(!event.is_upcoming(start + TimeDelta::nanoseconds(1)));
        assert_eq!(event_policy(data.path(), &id).unwrap(), None);
        set_event_policy(data.path(), &id, EventRecordingPolicy::Never, true).unwrap();
        let mut moved = event.clone();
        moved.start += TimeDelta::days(1);
        moved.end += TimeDelta::days(1);
        moved.occurrence_id = Some("2026-11-30T14:00:00+01:00".into());
        assert_eq!(moved.recording_policy_id().as_deref(), Some(id.as_str()));
        assert_eq!(
            event_policy(data.path(), &moved.recording_policy_id().unwrap()).unwrap(),
            Some(EventPolicyChoice {
                policy: EventRecordingPolicy::Never,
                explicit_override: true
            })
        );
        let mut next = moved.clone();
        next.occurrence_id = Some(next.start.to_rfc3339());
        let next_id = next.recording_policy_id().unwrap();
        assert_ne!(next_id, id);
        assert_eq!(event_policy(data.path(), &next_id).unwrap(), None);
        set_event_policy(data.path(), &next_id, EventRecordingPolicy::Ask, true).unwrap();
        assert_eq!(
            event_policy(data.path(), &id).unwrap().map(|c| c.policy),
            Some(EventRecordingPolicy::Never)
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(policy_path(data.path(), &id).unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let mut cache = CalendarCache {
            events: vec![next, moved.clone()],
        };
        assert_eq!(cache.detection_event_id("teams", moved.start), None);
        cache.events.pop();
        assert_eq!(
            cache.detection_event_id("teams", moved.start).as_deref(),
            Some(next_id.as_str())
        );
        assert_eq!(cache.detection_event_id("zoom", moved.start), None);
        assert_eq!(cache.detection_event_id("teams", moved.end), None);
    }

    #[test]
    fn a_system_calendar_event_without_a_uid_is_named_by_its_own_id() {
        let data = tempfile::tempdir().unwrap();
        let start = "2026-11-30T13:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let event: CalendarEvent = serde_json::from_value(serde_json::json!({
            "id": "local:synthetic@1764507600",
            "integration": "system-calendar",
            "start": start,
            "end": start + TimeDelta::hours(1),
            "occurrence_id": start.to_rfc3339(),
        }))
        .unwrap();
        let id = event.recording_policy_id().unwrap();
        // Moving this occurrence, which also changes its identifier, keeps its choice.
        let mut moved = event.clone();
        moved.id = "local:synthetic/RID=801234000@1764507600".into();
        moved.start += TimeDelta::hours(2);
        moved.end += TimeDelta::hours(2);
        let moved_id = moved.recording_policy_id().unwrap();
        set_event_policy(data.path(), &moved_id, EventRecordingPolicy::Never, true).unwrap();
        assert!(event_policy(data.path(), &id).unwrap().is_some());
        // Another occurrence of the edited series and another series do not.
        moved.occurrence_id = Some(moved.start.to_rfc3339());
        let mut other = event.clone();
        other.id = "local:other@1764507600".into();
        for event in [moved, other] {
            let id = event.recording_policy_id().unwrap();
            assert_eq!(event_policy(data.path(), &id).unwrap(), None);
        }
        for blank in ["", " ", "@1764507600", "/RID=801234000@1764507600"] {
            let mut event = event.clone();
            event.id = blank.into();
            assert_eq!(event.recording_policy_id(), None, "{blank:?}");
        }
        // A provider's UID spelled the same is another identity, and a remote
        // event still needs one.
        let mut remote = event.clone();
        remote.integration = IntegrationId::Google;
        assert_eq!(remote.recording_policy_id(), None);
        remote.ical_uid = Some(event.id.clone());
        assert_ne!(remote.recording_policy_id(), Some(id));
    }

    #[test]
    fn only_two_sources_with_agreeing_links_hold_copies_of_one_meeting() {
        let event = |integration: &str, link: &str| -> CalendarEvent {
            serde_json::from_value(serde_json::json!({
                "id": "synthetic",
                "integration": integration,
                "title": "Synthetic standup",
                "start": "2026-11-30T13:00:00Z",
                "end": "2026-11-30T13:30:00Z",
                "join_links": [link],
            }))
            .unwrap()
        };
        let local = |link| event("system-calendar", link);
        let google = |link| event("google", link);
        let zoom = "https://zoom.us/j/1";
        for (link, copy) in [
            ("https://ZOOM.us/j/1/?pwd=synthetic#start", true),
            ("https://zoom.us/j/2", false),
            ("https://meet.google.com/abc-defg-hij", false),
            // Not a meeting link, so it contradicts nothing.
            ("https://example.invalid/agenda", true),
        ] {
            assert_eq!(local(link).is_copy_of(&google(zoom)), copy, "{link}");
            assert_eq!(google(zoom).is_copy_of(&local(link)), copy, "{link}");
        }
        let webex = "https://synthetic.webex.com/j.php?MTID=1";
        assert!(local(webex).is_copy_of(&google(webex)));
        assert!(!local(webex).is_copy_of(&google("https://synthetic.webex.com/j.php?MTID=2")));
        assert!(!local(zoom).is_copy_of(&local(zoom)));
        assert!(!google(zoom).is_copy_of(&event("microsoft-graph", zoom)));
        for change in [
            |event: &mut CalendarEvent| event.title = Some("Synthetic review".into()),
            |event: &mut CalendarEvent| event.end += TimeDelta::minutes(5),
        ] {
            let mut other = google(zoom);
            change(&mut other);
            assert!(!local(zoom).is_copy_of(&other));
        }
        let mut blank = [local(zoom), google(zoom)];
        for event in &mut blank {
            event.title = Some(" ".into());
        }
        assert!(!blank[0].is_copy_of(&blank[1]));
    }

    #[test]
    fn legacy_files_stay_non_explicit_and_clear_restores_the_app_rule() {
        let data = tempfile::tempdir().unwrap();
        let id = "a".repeat(64);
        let path = policy_path(data.path(), &id).unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "\"auto\"").unwrap();
        assert_eq!(
            event_policy(data.path(), &id).unwrap(),
            Some(EventPolicyChoice {
                policy: EventRecordingPolicy::Auto,
                explicit_override: false
            })
        );
        // An object without the new field is also a legacy choice.
        std::fs::write(&path, r#"{"policy":"ask"}"#).unwrap();
        assert!(
            !event_policy(data.path(), &id)
                .unwrap()
                .unwrap()
                .explicit_override
        );
        set_event_policy(data.path(), &id, EventRecordingPolicy::Auto, true).unwrap();
        assert!(
            event_policy(data.path(), &id)
                .unwrap()
                .unwrap()
                .explicit_override
        );
        clear_event_policy(data.path(), &id).unwrap();
        assert_eq!(event_policy(data.path(), &id).unwrap(), None);
        clear_event_policy(data.path(), &id).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert!(event_policy(data.path(), &id).is_err());
        // A positional JSON array must not deserialize as an explicit override.
        std::fs::write(&path, r#"["auto",true]"#).unwrap();
        assert!(event_policy(data.path(), &id).is_err());
    }
}
