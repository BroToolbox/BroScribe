//! Cached agenda data and durable recording preferences, independent of provider I/O.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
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

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpcomingEvent {
    /// Absent when the source has no stable identity for this occurrence.
    pub event_id: Option<String>,
    /// The same meeting's IDs in other calendars; a recording may be linked to any.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub other_event_ids: Vec<String>,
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
    /// The choice of this occurrence alone, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own: Option<SavedChoice>,
    /// What is saved for the whole series. Absent when the series can take no choice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub series: Option<SavedChoice>,
    /// Whose rule explains `effective_policy`, when one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<PolicySource>,
    pub policy_applies: bool,
    /// The policy of a matching detection or what would happen if one starts.
    pub effective_policy: Option<EventRecordingPolicy>,
    pub policy_label: String,
}

/// What is saved for one occurrence or for a series. A series never holds `Auto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavedChoice {
    Default,
    /// The file can't be read. Where it decides, nothing is recorded.
    Unreadable,
    #[serde(untagged)]
    Policy(EventRecordingPolicy),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicySource {
    Event,
    Series,
    App,
}

impl UpcomingEvent {
    /// The link a Join button may open, always to the service shown as [`Self::app`].
    pub fn join_link(&self) -> Option<&str> {
        super::join_link(&self.join_links, self.app.as_deref()?)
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

    /// Hash what the calendar itself names as the whole series. Its first word keeps it apart
    /// from every [`Self::recording_policy_id`].
    fn series_policy_id(&self) -> Option<String> {
        let own = self.integration.as_str();
        let (source, series) = match (self.integration, self.published_uid()) {
            // Microsoft's UIDs name single occurrences.
            (IntegrationId::MicrosoftGraph, _) => (own, self.series_id.clone()?),
            (_, Some(uid)) => ("", before_google_split(uid).unwrap_or(uid.to_owned())),
            (_, None) => (own, self.identity_key()?.to_owned()),
        };
        let key = format!("series\0{source}\0{series}");
        (!series.trim().is_empty()).then(|| sha256_hex(key.as_bytes()))
    }

    /// Whether two events with one title and time are different meetings: they name different
    /// apps, or different rooms in the first link of one form.
    fn contradicts(&self, other: &Self) -> bool {
        let others = other.rooms();
        let differs = |(form, room)| others.get(form).is_some_and(|other| other != room);
        (self.app.is_some() && other.app.is_some() && self.app != other.app)
            || self.rooms().iter().any(differs)
    }

    /// The first room of each form of meeting link. A form is the app with the first part of
    /// the path; the rest is the room. The host does not tell rooms apart (`us02web.zoom.us`
    /// is `zoom.us`), nor does the query, except on Webex.
    fn rooms(&self) -> BTreeMap<String, String> {
        let room = |link: &String| {
            let app = super::meeting_app(std::slice::from_ref(link))?;
            let path = link.split_once("://")?.1.split('#').next()?;
            let path = path.split_once('/')?.1.to_ascii_lowercase();
            let query = path.find('?').filter(|_| app != "webex");
            let path = path[..query.unwrap_or(path.len())].trim_matches('/');
            let (form, room) = match path.contains("/j.php?") {
                // Webex starts this one with the site, which belongs to the room.
                true => ("j.php", path),
                false => path.split_once('/').unwrap_or(("", path)),
            };
            Some((format!("{app}/{form}"), room.to_owned()))
        };
        // The last one collected stays, so go backwards.
        self.join_links.iter().rev().filter_map(room).collect()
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

/// The series of each occurrence, all named by their policy IDs.
#[derive(Clone, Debug, Default)]
pub struct CalendarSeries {
    of: BTreeMap<String, BTreeSet<String>>,
    repeating: BTreeSet<String>,
}

impl CalendarSeries {
    /// Every series ID of a listed event and of its copies, and whether one is known to repeat.
    pub fn ids(&self, event: &CalendarEvent) -> (Vec<String>, bool) {
        let copies = event.recording_policy_id().and_then(|id| self.of.get(&id));
        let own = || event.series_policy_id().into_iter().collect();
        let ids: Vec<_> = copies.map_or_else(own, |ids| ids.iter().cloned().collect());
        let repeats = ids.iter().any(|id| self.repeating.contains(id));
        (ids, repeats)
    }
}

/// The UID a Google series had before "this and following events" split it and added
/// `_R<date>`, *verify*. The part split off is the same series to the user.
fn before_google_split(uid: &str) -> Option<String> {
    let (id, date) = uid.strip_suffix("@google.com")?.rsplit_once("_R")?;
    let (day, time) = date.split_once('T').unwrap_or((date, "000000"));
    let digits = |text: &str, n| text.len() == n && text.bytes().all(|b| b.is_ascii_digit());
    (!id.is_empty() && digits(day, 8) && digits(time, 6)).then(|| format!("{id}@google.com"))
}

impl CalendarCache {
    /// The series of every copy. An event repeats when its provider says so or another
    /// occurrence has the same series ID.
    fn series(&self, policy_ids: &[Option<String>]) -> CalendarSeries {
        let mut series = CalendarSeries::default();
        let mut first = BTreeMap::new();
        for (event, id) in self.events.iter().zip(policy_ids) {
            let Some(whole) = event.series_policy_id() else {
                continue;
            };
            let earlier = first.entry(whole.clone()).or_insert(id);
            if event.series_id.is_some() || *earlier != id {
                series.repeating.insert(whole.clone());
            }
            if let Some(id) = id {
                series.of.entry(id.clone()).or_default().insert(whole);
            }
        }
        series
    }

    // Include even untitled and rescheduled copies. The indices stay in cache order
    // until join_sources has checked every group and removes the dropped rows.
    fn occurrence_indices(policy_ids: &[Option<String>]) -> HashMap<&str, Vec<usize>> {
        let mut indices: HashMap<_, Vec<usize>> = HashMap::with_capacity(policy_ids.len());
        for (ix, id) in policy_ids.iter().enumerate() {
            if let Some(id) = id.as_deref() {
                indices.entry(id).or_default().push(ix);
            }
        }
        indices
    }

    /// Lists a meeting read both from the system calendar and from a provider once, with the
    /// app and link any of its events names, and returns every event ID of each such meeting,
    /// the listed one first. Everything with one title and time is that one meeting, unless
    /// two of those events contradict each other or they hold two provider occurrences.
    /// macOS publishes no UID to match by, so this is only for display, choices and
    /// detection: stored calendars and recording priors are never joined.
    ///
    /// Also returns the series, by event ID. A listed meeting has those of all its copies.
    pub fn join_sources(&mut self) -> (Vec<Vec<String>>, CalendarSeries) {
        let policy_ids: Vec<_> = self
            .events
            .iter()
            .map(CalendarEvent::recording_policy_id)
            .collect();
        let mut series = self.series(&policy_ids);
        // A copy cached by an older version can lack an app that its link names.
        for event in self.events.iter_mut().filter(|event| event.app.is_none()) {
            event.app = super::meeting_app(&event.join_links);
        }
        let native = |event: &CalendarEvent| event.integration.is_native_calendar();
        if self.events.iter().all(native) || !self.events.iter().any(native) {
            return (Vec::new(), series);
        }
        let mut groups: BTreeMap<_, Vec<usize>> = BTreeMap::new();
        for (ix, event) in self.events.iter().enumerate() {
            let title = event.title.as_deref().unwrap_or_default().trim();
            if !title.is_empty() {
                let key = (event.start, event.end, title.to_owned());
                groups.entry(key).or_default().push(ix);
            }
        }
        let mut occurrences = None;
        let (mut meetings, mut dropped) = (Vec::new(), BTreeSet::new());
        for group in groups.into_values() {
            let events = &self.events;
            let (locals, copies): (Vec<usize>, Vec<usize>) =
                group.iter().partition(|ix| native(&events[**ix]));
            // The first with a meeting link, or else the first.
            let listed = locals
                .into_iter()
                .min_by_key(|ix| events[*ix].app.is_none());
            let (Some(listed), Some(&first)) = (listed, copies.first()) else {
                continue;
            };
            let complete = if let Some(id) = policy_ids[first].as_deref() {
                let indices =
                    occurrences.get_or_insert_with(|| Self::occurrence_indices(&policy_ids));
                let key = events[first].identity_key();
                indices[id]
                    .iter()
                    .copied()
                    .filter(|&ix| events[ix].identity_key() == key)
                    .eq(copies)
            } else {
                // Without an ID nothing shows that another event is a copy of this one.
                copies.len() == 1
            };
            let clear = |a: &usize| group.iter().all(|b| !events[*a].contradicts(&events[*b]));
            if !complete || !group.iter().all(clear) {
                continue;
            }
            let mut event = events[listed].clone();
            let Some(id) = &policy_ids[listed] else {
                continue;
            };
            let mut ids = vec![id.clone()];
            for &ix in &group {
                let copy = &events[ix];
                if let Some(id) = &policy_ids[ix]
                    && !ids.contains(id)
                {
                    ids.push(id.clone());
                }
                // Also of a copy without an ID, which nothing finds any more.
                if let Some(whole) = copy.series_policy_id() {
                    series.of.entry(ids[0].clone()).or_default().insert(whole);
                }
                if event.app.is_none() && (copy.app.is_some() || event.join_links.is_empty()) {
                    (event.app, event.join_links) = (copy.app.clone(), copy.join_links.clone());
                }
                if event.attendees.is_empty() {
                    event.attendees.clone_from(&copy.attendees);
                }
            }
            meetings.push(ids);
            self.events[listed] = event;
            dropped.extend(group.into_iter().filter(|ix| *ix != listed));
        }
        let mut ix = 0..;
        self.events
            .retain(|_| !dropped.contains(&ix.next().unwrap_or_default()));
        (meetings, series)
    }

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
        upcoming.sort_by_key(|event| {
            (
                event.start,
                event.app.is_none(),
                event.integration,
                event.id.as_str(),
            )
        });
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
            series_id: None,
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
    fn a_series_is_named_by_what_its_source_keeps_for_every_occurrence() {
        let event =
            |integration: &str, uid: &str, series: Option<&str>, day: u8| -> CalendarEvent {
                let start = format!("2026-11-{day}T13:00:00+00:00");
                serde_json::from_value(serde_json::json!({
                    "id": format!("local@{day}"), "integration": integration, "title": null,
                    "start": start, "end": "2026-12-30T13:00:00Z", "app": null,
                    "ical_uid": (integration != "system-calendar").then_some(uid),
                    "series_id": series, "occurrence_id": start,
                }))
                .unwrap()
            };
        let series = |events: &[&CalendarEvent]| {
            let events: Vec<_> = events.iter().copied().cloned().collect();
            let ids = events
                .iter()
                .map(|event| event.recording_policy_id().unwrap());
            let ids: Vec<_> = ids.collect();
            let series = CalendarCache {
                events: events.clone(),
            }
            .join_sources()
            .1;
            let found: Vec<_> = events.iter().map(|event| series.ids(event)).collect();
            let whole: BTreeSet<_> = found.iter().flat_map(|(whole, _)| whole).collect();
            assert!(ids.iter().all(|id| !whole.contains(id)));
            (whole.len(), found.iter().any(|(_, repeats)| *repeats))
        };
        // Google and the Mac keep one ID; two occurrences show that the event repeats.
        for source in ["google", "system-calendar"] {
            let [first, second] = [10, 17].map(|day| event(source, "uid", None, day));
            assert_eq!(series(&[&first, &second]), (1, true), "{source}");
            assert_eq!(series(&[&first]), (1, false), "{source}");
        }
        // Microsoft gives each occurrence its own UID and names the series apart.
        let teams = |uid, series, day| event("microsoft-graph", uid, series, day);
        let first = teams("one", Some("master"), 10);
        assert_eq!(series(&[&first]), (1, true));
        assert_eq!(
            series(&[&first, &teams("two", Some("master"), 17)]),
            (1, true)
        );
        // Without that name, as in an older copy, it has no series yet.
        for blank in [None, Some(""), Some(" ")] {
            let rows = [teams("one", blank, 10), teams("two", blank, 17)];
            assert_eq!(series(&[&rows[0], &rows[1]]), (0, false), "{blank:?}");
        }
        // Google names the part it splits off a series after the first one.
        let google = |uid: &str, day| event("google", uid, None, day);
        let first_part = google("abc@google.com", 10);
        for split in [
            "abc_R20261117T130000@google.com",
            "abc_R20261117@google.com",
        ] {
            assert_eq!(
                series(&[&first_part, &google(split, 17)]),
                (1, true),
                "{split}"
            );
        }
        for other in [
            "abc_R2026@google.com",
            "abc_Rx@google.com",
            "abc_R20261117@example.invalid",
            "_R20261117@google.com",
        ] {
            assert_eq!(
                series(&[&first_part, &google(other, 17)]),
                (2, false),
                "{other}"
            );
        }
        // Another calendar's copy of the occurrence has its own name for the series.
        assert_eq!(
            series(&[&first, &teams("one", Some("copy"), 10)]),
            (2, true)
        );
        // The same text from two sources never names one series.
        assert_eq!(
            series(&[&first, &event("google", "master", None, 10)]),
            (2, true)
        );
    }

    #[test]
    fn only_a_plain_https_link_to_the_shown_service_can_be_joined() {
        let join = |app: Option<&str>, links: &[&str]| {
            let event: UpcomingEvent = serde_json::from_value(serde_json::json!({
                "start": "2026-11-30T13:00:00Z", "end": "2026-11-30T13:30:00Z",
                "join_links": links, "app": app, "meeting_app_detected": false,
                "attendees": [], "policy_overridden": false, "policy_applies": false,
                "policy_label": "",
            }))
            .unwrap();
            event.join_link().map(str::to_owned)
        };
        let zoom = "https://us02web.zoom.us/j/1?pwd=synthetic#start";
        let teams = "HTTPS://Teams.Microsoft.com:443/l/meetup-join/19%3ameeting_a%40thread.v2/0";
        assert_eq!(join(Some("zoom"), &[zoom]).as_deref(), Some(zoom));
        assert_eq!(join(Some("teams"), &[teams]).as_deref(), Some(teams));
        for bad in [
            "http://zoom.us/j/1",
            "zoommtg://zoom.us/join?confno=1",
            "file://zoom.us/j/1",
            "javascript://zoom.us/%0aalert(1)",
            "https://example.invalid/j/1",
            "https://zoom.us@example.invalid/j/1",
            "https://example.invalid@zoom.us/j/1",
            // Browsers read a backslash as a slash, so this host is example.invalid.
            r"https://example.invalid\.zoom.us/j/1",
            "https://example.invalid%2f.zoom.us/j/1",
            "https://zoom.us/j/1\" --synthetic-flag",
            "https://zoom.us/j/1\n",
            "https://zoom.us/j/\u{202e}1",
            "https://z\u{43e}om.us/j/1",
            "https://zoom.us:80/j/1",
            "https://zoom.us:/j/1",
            "https://zoom.us:bad/j/1",
            "https://zoom.us:443:443/j/1",
            "https://.zoom.us/j/1",
            "https://zoom.us/j/[1]",
            "zoom.us/j/1",
            "",
        ] {
            assert_eq!(join(Some("zoom"), &[bad]), None, "{bad:?}");
            assert_eq!(join(Some("zoom"), &[bad, zoom]).as_deref(), Some(zoom));
        }
        // The meeting comes before other pages of its service, in whatever order they are.
        for (app, page, meeting) in [
            (
                "zoom",
                "https://zoom.us/rec/share/a",
                "https://zoom.us/j/1?pwd=synthetic",
            ),
            (
                "zoom",
                "https://zoom.us/download",
                "https://us02web.zoom.us/my/synthetic",
            ),
            (
                "teams",
                "https://teams.microsoft.com/l/channel/19%3Aa/General?next=/meet/",
                "https://teams.microsoft.com/l/meetup-join/19%3ameeting_a/0",
            ),
            (
                "teams",
                "https://teams.live.com",
                "https://teams.live.com/meet/1",
            ),
            // A path without its meeting, or a home page, is no meeting.
            ("zoom", "https://zoom.us/j/", "https://zoom.us/j/123456789"),
            (
                "zoom",
                "https://zoom.us/j/../download",
                "https://zoom.us/w/1?tk=a",
            ),
            ("zoom", "https://zoom.us?next=/j/1", "https://zoom.us/s/1"),
            (
                "zoom",
                "https://zoom.us/j/new",
                "https://zoom.us/my/synthetic",
            ),
            (
                "teams",
                "https://teams.live.com/meet/?p=a",
                "https://teams.live.com/meet/1?p=a",
            ),
            (
                "webex",
                "https://a.webex.com/a/j.php",
                "https://a.webex.com/meet/synthetic",
            ),
            // The query names the meeting at any place, the fragment does not.
            (
                "webex",
                "https://a.webex.com/",
                "https://a.webex.com/a/j.php?utm_source=a&MTID=1",
            ),
            (
                "webex",
                "https://a.webex.com/a/j.php?a=1#MTID=1",
                "https://a.webex.com/a/j.php?MTID=1&a=1",
            ),
            (
                "meet",
                "https://meet.google.com/",
                "https://meet.google.com/abc-defg-hij",
            ),
            (
                "meet",
                "https://meet.google.com/new",
                "https://meet.google.com/abc-defg-hij?hs=1",
            ),
            (
                "webex",
                "https://synthetic.webex.com/webappng/sites/synthetic/recording/1",
                "https://synthetic.webex.com/synthetic/j.php?MTID=1",
            ),
        ] {
            let app = Some(app);
            assert_eq!(join(app, &[page, meeting]).as_deref(), Some(meeting));
            assert_eq!(join(app, &[meeting, page]).as_deref(), Some(meeting));
            assert_eq!(join(app, &[page]).as_deref(), Some(page));
        }
        let meet = [
            "https://meet.google.com/abc-defg-hij",
            "https://meet.google.com/other",
        ];
        assert_eq!(join(Some("meet"), &meet).as_deref(), Some(meet[0]));
        // Never another service than the one the event shows.
        assert_eq!(join(Some("meet"), &[zoom]), None);
        assert_eq!(join(None, &["https://example.invalid/j/1"]), None);
    }

    fn source_event(integration: &str, id: &str, links: &[&str]) -> CalendarEvent {
        let links: Vec<_> = links.iter().map(|link| link.to_string()).collect();
        serde_json::from_value(serde_json::json!({
            "id": id,
            "integration": integration,
            "title": "Synthetic standup",
            "start": "2026-11-30T13:00:00Z",
            "end": "2026-11-30T13:30:00Z",
            "app": crate::calendar::meeting_app(&links),
            "join_links": links,
            "ical_uid": (integration != "system-calendar").then_some(id),
            "occurrence_id": "2026-11-30T13:00:00Z",
        }))
        .unwrap()
    }

    #[test]
    fn an_untitled_copy_blocks_only_its_original_occurrence() {
        let local = source_event("system-calendar", "shared", &[]);
        let google = source_event("google", "shared", &[]);
        let mut next = [local.clone(), google.clone()];
        for event in &mut next {
            event.start += TimeDelta::days(1);
            event.end += TimeDelta::days(1);
            event.occurrence_id = Some(event.start.to_rfc3339());
        }
        let id = |event: &CalendarEvent| event.recording_policy_id().unwrap();
        let today_ids = [id(&local), id(&google)];
        let next_ids = next.each_ref().map(id);
        // Calendar order differs from group order. A copy outside either title
        // group still names today's occurrence, even with a different UTC offset.
        let mut cache = CalendarCache {
            events: vec![
                next[0].clone(),
                google.clone(),
                local.clone(),
                next[1].clone(),
            ],
        };
        let mut hidden = source_event("microsoft-graph", "shared", &[]);
        hidden.title = None;
        hidden.occurrence_id = Some("2026-11-30T14:00:00+01:00".into());
        let mut ambiguous = cache.clone();
        ambiguous.events.push(hidden.clone());
        assert_eq!(ambiguous.join_sources().0, std::slice::from_ref(&next_ids));
        assert_eq!(
            ambiguous.events,
            [next[0].clone(), google, local.clone(), hidden]
        );

        let (groups, series) = cache.join_sources();
        assert_eq!(groups, [today_ids, next_ids]);
        assert_eq!(cache.events, [next[0].clone(), local]);
        for event in &cache.events {
            let (ids, repeats) = series.ids(event);
            assert_eq!(ids.len(), 2);
            assert!(repeats);
        }
    }

    #[test]
    fn an_idless_provider_still_contributes_its_series_to_the_first_linked_local() {
        let plain = source_event("system-calendar", "plain", &[]);
        let first = source_event("system-calendar", "first", &["https://zoom.us/j/1"]);
        let last = source_event("system-calendar", "last", &["https://zoom.us/j/1"]);
        let mut provider = source_event("microsoft-graph", "copy", &[]);
        provider.occurrence_id = None;
        provider.series_id = Some("master".into());
        let master = provider.series_policy_id().unwrap();
        let ids = [&first, &plain, &last].map(|event| event.recording_policy_id().unwrap());
        let mut cache = CalendarCache {
            events: vec![plain, provider, first.clone(), last],
        };
        let (groups, series) = cache.join_sources();
        assert_eq!(groups, [ids]);
        assert_eq!(cache.events, std::slice::from_ref(&first));
        let (whole, repeats) = series.ids(&first);
        assert!(whole.contains(&master) && repeats);
    }

    #[test]
    fn a_system_event_joins_only_the_one_provider_event_it_can_be() {
        let mac = |links: &[&str]| source_event("system-calendar", "local", links);
        let google = |links: &[&str]| source_event("google", "uid", links);
        let join = |events: &[&CalendarEvent]| {
            let events = events.iter().copied().cloned().collect();
            let mut cache = CalendarCache { events };
            let (meetings, _) = cache.join_sources();
            (cache.events, meetings)
        };
        let id = |event: &CalendarEvent| event.recording_policy_id().unwrap();
        let zoom = "https://zoom.us/j/1";
        let teams = "https://teams.microsoft.com/l/meetup-join/19%3ameeting_a/0?context=b";
        let webex = "https://synthetic.webex.com/synthetic/j.php?MTID=1";
        for (own, other, one) in [
            (zoom, "https://ZOOM.us:443/j/1/?pwd=synthetic#start", true),
            (zoom, "https://us02web.zoom.us/j/1", true),
            (zoom, "https://zoom.us/j/2", false),
            // Two forms of a link say nothing about each other.
            (zoom, "https://zoom.us/my/synthetic", true),
            (teams, "https://teams.microsoft.com/meet/123?p=c", true),
            (
                teams,
                "https://teams.microsoft.com/l/meetup-join/19%3ameeting_b/0",
                false,
            ),
            (webex, webex, true),
            (
                webex,
                "https://synthetic.webex.com/synthetic/j.php?MTID=2",
                false,
            ),
            // The same number at another Webex site.
            (webex, "https://other.webex.com/other/j.php?MTID=1", false),
            (zoom, "https://meet.google.com/abc-defg-hij", false),
            (zoom, "https://example.invalid/agenda", true),
        ] {
            for (local, provider) in [
                (mac(&[own]), google(&[other])),
                (mac(&[other]), google(&[own])),
            ] {
                let (events, ids) = join(&[&local, &provider]);
                assert_eq!(join(&[&provider, &local]).1, ids);
                if one {
                    assert_eq!(ids, [[id(&local), id(&provider)]], "{own} {other}");
                    assert_eq!(events.len(), 1);
                    assert_eq!(id(&events[0]), id(&local));
                    // The app and link that either names.
                    let linked = [&local, &provider].into_iter().find(|e| e.app.is_some());
                    assert_eq!(events[0].app, linked.unwrap().app);
                    assert_eq!(events[0].join_links, linked.unwrap().join_links);
                } else {
                    assert_eq!((events.len(), ids.len()), (2, 0), "{own} {other}");
                }
            }
        }
        let separate = |events: &[&CalendarEvent]| {
            let (joined, ids) = join(events);
            assert_eq!((joined.len(), ids.len()), (events.len(), 0));
        };
        // Known apps or first rooms that differ are two meetings, whatever another link says.
        separate(&[&mac(&[zoom, teams]), &google(&[teams])]);
        separate(&[&mac(&["https://zoom.us/j/2", zoom]), &google(&[zoom])]);
        for change in [
            |event: &mut CalendarEvent| event.title = Some("Synthetic review".into()),
            |event: &mut CalendarEvent| event.end += TimeDelta::minutes(5),
        ] {
            let mut other = google(&[zoom]);
            change(&mut other);
            separate(&[&mac(&[zoom]), &other]);
        }
        let mut blank = [mac(&[zoom]), google(&[zoom])];
        for event in &mut blank {
            event.title = Some(" ".into());
        }
        separate(&[&blank[0], &blank[1]]);
        // Never two events of one source, nor two providers' events.
        let second = source_event("system-calendar", "second", &[zoom]);
        separate(&[&mac(&[zoom]), &second]);
        let microsoft = |uid: &str, link: &str| source_event("microsoft-graph", uid, &[link]);
        separate(&[&google(&[zoom]), &microsoft("other", zoom)]);
        // With a provider's event they are one meeting, listed under the one with a link.
        for (plain, linked, provider) in [
            (mac(&[]), second.clone(), google(&[zoom])),
            (mac(&[]), second.clone(), google(&[])),
        ] {
            let every = [id(&linked), id(&plain), id(&provider)];
            let (events, ids) = join(&[&plain, &linked, &provider]);
            assert_eq!((events.len(), events[0].join_links.len()), (1, 1));
            assert_eq!(ids, [every]);
        }
        let other = source_event("system-calendar", "second", &[]);
        let (events, ids) = join(&[&mac(&[]), &other, &google(&[zoom])]);
        assert_eq!(events[0].app.as_deref(), Some("zoom"));
        assert_eq!(ids, [[id(&mac(&[])), id(&other), id(&google(&[]))]]);
        // Two providers hold one occurrence: both copies are the joined meeting.
        let (events, ids) = join(&[&mac(&[]), &google(&[]), &microsoft("uid", zoom)]);
        assert_eq!((events.len(), ids.len()), (1, 1));
        assert_eq!(events[0].app.as_deref(), Some("zoom"));
        // Those copies disagree, or two occurrences fit: it stays on its own.
        let mut stale = microsoft("uid", zoom);
        stale.start -= TimeDelta::hours(1);
        separate(&[&mac(&[zoom]), &google(&[zoom]), &stale]);
        separate(&[&mac(&[]), &google(&[zoom]), &microsoft("other", teams)]);
        // So do its two copies when they name two apps, or two of the Mac's meetings
        // that could both own the provider's event, in either order.
        let linked = |link| source_event("system-calendar", "linked", &[link]);
        for [a, b, c] in [
            [mac(&[]), google(&[zoom]), microsoft("uid", teams)],
            [google(&[]), mac(&[zoom]), linked(teams)],
            [google(&[]), mac(&[zoom]), linked("https://zoom.us/j/2")],
        ] {
            separate(&[&a, &b, &c]);
            separate(&[&a, &c, &b]);
        }
        // Even when some of them fit each other: the event without a link must not be
        // left over for the other meeting.
        let (block, call) = (mac(&[]), microsoft("other", teams));
        separate(&[&block, &google(&[zoom]), &second, &call]);
        separate(&[&call, &second, &google(&[zoom]), &block]);
        // Two provider events without an original start may be two meetings.
        let [mut one, mut two] = [google(&[zoom]), microsoft("uid", zoom)];
        one.occurrence_id = None;
        two.occurrence_id = None;
        separate(&[&mac(&[zoom]), &one, &two]);
        assert_eq!(join(&[&mac(&[zoom]), &one]).1, [[id(&mac(&[]))]]);
        // The Mac's event has no invitees: the provider's are kept.
        let mut invited = google(&[zoom]);
        invited.attendees.push(Attendee {
            name: Some("Casey Example".into()),
            email: None,
            is_self: false,
        });
        let (events, _) = join(&[&mac(&[zoom]), &invited]);
        assert_eq!(events[0].attendees, invited.attendees);
        // A provider's event without an ID still gives its link.
        let mut unnamed = google(&[zoom]);
        unnamed.ical_uid = None;
        let (events, ids) = join(&[&unnamed, &mac(&[])]);
        assert_eq!(events.len(), 1);
        assert_eq!(ids, [[id(&mac(&[]))]]);
        assert_eq!(id(&events[0]), id(&mac(&[])));
        assert_eq!(events[0].app.as_deref(), Some("zoom"));
        assert_eq!(events[0].join_links, [zoom]);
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
