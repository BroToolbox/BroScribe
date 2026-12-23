//! Property-based tests for calendar occurrence matching, recording policies
//! and attendee linking (design §10.4).
//!
//! Invariants:
//! - `recording_policy_id` is 64 lowercase hex digits, invariant under
//!   timezone re-encoding of `occurrence_id` and rescheduling `start`/`end`,
//!   and `None` whenever a remote event's `ical_uid` (trimmed) or any event's
//!   `occurrence_id` is absent/invalid.
//! - `is_detection_candidate` matches iff exact app, `start < end`, and
//!   `start - 5 min <= at < end`.
//! - `CalendarCache::detection_event_id` returns `Some(id)` iff there is a
//!   unique stable occurrence matching `(app, at)` and no conflicting copy
//!   with the same `(ical_uid, occurrence_id)` disagrees on `app`, `start`, or `end`.
//! - `UpcomingEvent::allows_policy` accepts every explicit choice, above or
//!   below the app policy, exactly when the event has a stable ID.
//! - A stored choice round-trips with its `explicit_override` flag; a legacy
//!   bare-string file reads as not explicit; `clear_event_policy` removes it.
//! - `CalendarCache::upcoming` returns at most `limit` future positive-duration
//!   events in non-decreasing `start` order with `(policy_id, start)` deduplicated.
//! - `AttendeeMatcher` prefers unique email over folded name/alias, never
//!   overrides a conflicting email, and returns `None` on ambiguous keys.

use std::collections::BTreeSet;

use broscribe_core::{PersonId, calendar::EventRecordingPolicy, schema::Person};
use broscribe_integrations::{
    Attendee, CalendarCache, CalendarEvent, IntegrationId,
    upcoming::{
        AttendeeMatcher, EventPolicyChoice, UpcomingEvent, clear_event_policy, event_policy,
        set_event_policy,
    },
};
use chrono::{DateTime, FixedOffset, TimeDelta, Utc};
use proptest::prelude::*;

const APPS: &[&str] = &["teams", "zoom", "meet"];

fn prop_config(default_cases: u32, long_cases: u32) -> ProptestConfig {
    let cases = std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or_else(|| {
            let long = std::env::var("BROSCRIBE_PROPTEST_LONG")
                .ok()
                .is_some_and(|v| !v.is_empty() && v != "0");
            if long { long_cases } else { default_cases }
        });
    ProptestConfig {
        cases,
        source_file: Some(file!()),
        ..ProptestConfig::default()
    }
}

fn base_utc() -> DateTime<Utc> {
    "2026-11-20T12:00:00Z".parse::<DateTime<Utc>>().unwrap()
}

fn policy_strategy() -> impl Strategy<Value = EventRecordingPolicy> {
    prop_oneof![
        Just(EventRecordingPolicy::Auto),
        Just(EventRecordingPolicy::Ask),
        Just(EventRecordingPolicy::Never),
    ]
}

fn make_event(
    id: String,
    app: Option<String>,
    start: DateTime<Utc>,
    duration_mins: i64,
    ical_uid: Option<String>,
    occurrence_id: Option<String>,
) -> CalendarEvent {
    CalendarEvent {
        id,
        integration: IntegrationId::Google,
        title: Some("Synthetic Event".into()),
        start,
        end: start + TimeDelta::minutes(duration_mins),
        join_links: Vec::new(),
        app,
        attendees: Vec::new(),
        account_generation: None,
        remote: None,
        google: None,
        ical_uid,
        occurrence_id,
    }
}

#[derive(Clone, Debug)]
struct EventSpec {
    app_idx: Option<usize>,
    start_offset_mins: i64,
    duration_mins: i64,
    uid_idx: Option<usize>,
    occ_offset_mins: Option<i64>,
}

fn event_spec_strategy() -> impl Strategy<Value = EventSpec> {
    (
        proptest::option::of(0..APPS.len()),
        -60i64..=120i64,
        -10i64..=90i64,
        proptest::option::of(0..4usize),
        proptest::option::of(-60i64..=120i64),
    )
        .prop_map(
            |(app_idx, start_offset_mins, duration_mins, uid_idx, occ_offset_mins)| EventSpec {
                app_idx,
                start_offset_mins,
                duration_mins,
                uid_idx,
                occ_offset_mins,
            },
        )
}

proptest! {
    #![proptest_config(prop_config(64, 2000))]

    #[test]
    fn prop_recording_policy_id_invariant_across_timezones_and_reschedules(
        uid in "[A-Za-z0-9_@.-]{1,24}",
        offset_hours_a in -12i32..=14i32,
        offset_hours_b in -12i32..=14i32,
        reschedule_mins in -1440i64..=1440i64,
        other_occ_shift in 1i64..=1000i64,
    ) {
        let orig_utc = base_utc();
        let tz_a = FixedOffset::east_opt(offset_hours_a * 3600).unwrap();
        let tz_b = FixedOffset::east_opt(offset_hours_b * 3600).unwrap();

        let e_a = make_event(
            "e1".into(),
            Some("teams".into()),
            orig_utc,
            30,
            Some(uid.clone()),
            Some(orig_utc.with_timezone(&tz_a).to_rfc3339()),
        );
        let e_b = make_event(
            "e2".into(),
            Some("teams".into()),
            orig_utc + TimeDelta::minutes(reschedule_mins),
            45,
            Some(uid.clone()),
            Some(orig_utc.with_timezone(&tz_b).to_rfc3339()),
        );
        let id_a = e_a.recording_policy_id().expect("valid policy id");
        let id_b = e_b.recording_policy_id().expect("valid policy id");
        prop_assert_eq!(id_a.len(), 64);
        prop_assert!(id_a.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)));
        prop_assert_eq!(&id_a, &id_b, "timezone and reschedule must keep same occurrence ID");

        // Another occurrence in the same series has a distinct ID.
        let e_other = make_event(
            "e3".into(),
            Some("teams".into()),
            orig_utc + TimeDelta::minutes(other_occ_shift),
            30,
            Some(uid),
            Some((orig_utc + TimeDelta::minutes(other_occ_shift)).to_rfc3339()),
        );
        prop_assert_ne!(e_other.recording_policy_id().unwrap(), id_a);
    }

    #[test]
    fn prop_missing_uid_or_occurrence_never_produces_policy_id(
        blank_uid in "[ \t\r\n]{0,6}",
        bad_occ in "[a-z ]{0,16}",
    ) {
        let now = base_utc();
        let e1 = make_event("e1".into(), Some("teams".into()), now, 30, Some(blank_uid), Some(now.to_rfc3339()));
        prop_assert_eq!(e1.recording_policy_id(), None);
        let e2 = make_event("e2".into(), Some("teams".into()), now, 30, Some("uid-1".into()), Some(bad_occ));
        prop_assert_eq!(e2.recording_policy_id(), None);
        let e3 = make_event("e3".into(), Some("teams".into()), now, 30, None, Some(now.to_rfc3339()));
        prop_assert_eq!(e3.recording_policy_id(), None);
    }

    #[test]
    fn prop_detection_event_id_matches_documented_uniqueness_and_window_rules(
        specs in prop::collection::vec(event_spec_strategy(), 0..8),
        query_app_idx in 0..APPS.len(),
        at_offset_secs in -600i64..=3600i64,
    ) {
        let base = base_utc();
        let at = base + TimeDelta::seconds(at_offset_secs);
        let query_app = APPS[query_app_idx];
        let events: Vec<CalendarEvent> = specs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let start = base + TimeDelta::minutes(s.start_offset_mins);
                make_event(
                    format!("ev-{i}"),
                    s.app_idx.map(|a| APPS[a].to_owned()),
                    start,
                    s.duration_mins,
                    s.uid_idx.map(|u| format!("uid-{u}")),
                    s.occ_offset_mins.map(|m| (base + TimeDelta::minutes(m)).to_rfc3339()),
                )
            })
            .collect();

        // Oracle matching docs/design.md §10.4 directly.
        let candidates: Vec<&CalendarEvent> = events
            .iter()
            .filter(|e| {
                e.app.as_deref() == Some(query_app)
                    && e.start < e.end
                    && e.start <= at + TimeDelta::minutes(5)
                    && at < e.end
            })
            .collect();

        let expected = if let Some(first) = candidates.first() {
            if let Some(id) = first.recording_policy_id() {
                let all_agree = candidates.iter().all(|e| {
                    e.start == first.start
                        && e.end == first.end
                        && e.recording_policy_id().as_deref() == Some(id.as_str())
                });
                let conflicting_copy = events.iter().any(|e| {
                    e.ical_uid == first.ical_uid
                        && e.recording_policy_id().as_deref() == Some(id.as_str())
                        && (e.app != first.app || e.start != first.start || e.end != first.end)
                });
                (all_agree && !conflicting_copy).then_some(id)
            } else {
                None
            }
        } else {
            None
        };

        let cache = CalendarCache { events };
        let actual = cache.detection_event_id(query_app, at);
        prop_assert_eq!(actual, expected);
    }

    #[test]
    fn prop_upcoming_sorts_deduplicates_and_respects_limit(
        specs in prop::collection::vec(event_spec_strategy(), 0..12),
        limit in 0usize..=10usize,
    ) {
        let now = base_utc();
        let events: Vec<CalendarEvent> = specs
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let start = now + TimeDelta::minutes(s.start_offset_mins);
                make_event(
                    format!("ev-{i}"),
                    s.app_idx.map(|a| APPS[a].to_owned()),
                    start,
                    s.duration_mins,
                    s.uid_idx.map(|u| format!("uid-{u}")),
                    s.occ_offset_mins.map(|m| (now + TimeDelta::minutes(m)).to_rfc3339()),
                )
            })
            .collect();
        let cache = CalendarCache { events };
        let rows = cache.upcoming(now, limit);
        prop_assert!(rows.len() <= limit);
        let mut seen = BTreeSet::new();
        for w in rows.windows(2) {
            prop_assert!(w[0].start <= w[1].start, "upcoming must be chronologically sorted");
        }
        for e in &rows {
            prop_assert!(e.start >= now && e.end > e.start, "only future positive-duration events");
            if let Some(id) = e.recording_policy_id() {
                prop_assert!(
                    seen.insert((id, e.start)),
                    "duplicate (policy_id, start) in upcoming list"
                );
            }
        }
    }
}

proptest! {
    #![proptest_config(prop_config(64, 2000))]

    #[test]
    fn prop_event_policy_round_trips_on_disk(
        uid in "[a-z0-9-]{1,16}",
        policy in policy_strategy(),
        explicit_override in any::<bool>(),
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let now = base_utc();
        let event = make_event("e1".into(), Some("teams".into()), now, 30, Some(uid), Some(now.to_rfc3339()));
        let id = event.recording_policy_id().unwrap();
        prop_assert_eq!(event_policy(tmp.path(), &id).unwrap(), None);
        set_event_policy(tmp.path(), &id, policy, explicit_override).unwrap();
        prop_assert_eq!(
            event_policy(tmp.path(), &id).unwrap(),
            Some(EventPolicyChoice { policy, explicit_override })
        );
        clear_event_policy(tmp.path(), &id).unwrap();
        prop_assert_eq!(event_policy(tmp.path(), &id).unwrap(), None);
    }
}

#[test]
fn prop_allows_policy_accepts_explicit_choices_both_ways_with_a_stable_id() {
    let now = base_utc();
    let policies = [
        EventRecordingPolicy::Auto,
        EventRecordingPolicy::Ask,
        EventRecordingPolicy::Never,
    ];
    let app_policies = [
        None,
        Some(EventRecordingPolicy::Auto),
        Some(EventRecordingPolicy::Ask),
        Some(EventRecordingPolicy::Never),
    ];
    for app_policy in app_policies {
        for event_id in [Some("a".repeat(64)), None] {
            for choice in policies {
                let event = UpcomingEvent {
                    conflicting_start: false,
                    details_omitted: false,
                    event_id: event_id.clone(),
                    other_event_ids: Vec::new(),
                    title: Some("Synthetic".into()),
                    start: now,
                    end: now + TimeDelta::minutes(30),
                    join_links: Vec::new(),
                    app: Some("teams".into()),
                    meeting_app_detected: false,
                    attendees: Vec::new(),
                    policy: app_policy,
                    app_policy,
                    policy_overridden: false,
                    explicit_override: false,
                    policy_applies: true,
                    effective_policy: app_policy,
                    policy_label: String::new(),
                };
                assert_eq!(
                    event.allows_policy(choice),
                    event_id.is_some(),
                    "app_policy={app_policy:?}, choice={choice:?}, event_id={event_id:?}"
                );
            }
        }
    }
}

#[test]
fn prop_attendee_matcher_enforces_email_priority_and_uniqueness() {
    for share_alias in [false, true] {
        for supply_conflicting_email in [false, true] {
            for uppercase_email in [false, true] {
                let mut p1 = Person::new(PersonId::parse("p-000001").unwrap(), "Alex Example");
                p1.emails.push("alex@example.invalid".into());
                p1.aliases.push("Al".into());
                let mut p2 = Person::new(PersonId::parse("p-000002").unwrap(), "Blair Example");
                if share_alias {
                    p2.aliases.push("Al".into());
                } else {
                    p2.aliases.push("Bl".into());
                }
                let people = [p1.clone(), p2.clone()];
                let matcher = AttendeeMatcher::new(&people);

                // Unique email always matches p1 even if name is p2's name.
                let email = if uppercase_email {
                    " ALEX@EXAMPLE.INVALID "
                } else {
                    "alex@example.invalid"
                };
                let by_email = matcher.person_id(&Attendee {
                    name: Some("Blair Example".into()),
                    email: Some(email.into()),
                    is_self: false,
                });
                assert_eq!(by_email, Some(p1.id.clone()));

                // Shared alias is ambiguous -> None; unique alias without conflicting email -> p1.
                let alias_match = matcher.person_id(&Attendee {
                    name: Some("AL".into()),
                    email: supply_conflicting_email.then(|| "other@example.invalid".into()),
                    is_self: false,
                });
                if share_alias || supply_conflicting_email {
                    assert_eq!(alias_match, None);
                } else {
                    assert_eq!(alias_match, Some(p1.id.clone()));
                }
            }
        }
    }
}
