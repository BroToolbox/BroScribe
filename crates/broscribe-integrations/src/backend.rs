//! Read-only Graph and Google adapters. Pagination never sends credentials to another origin.

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::calendar::{Attendee, CalendarEvent, meeting_app};
use crate::config::{Endpoints, GraphDirectory, IntegrationId, IntegrationSettings};
use crate::encode::{build_query, pct_encode};
use crate::http::{Http, Reply};
use crate::{GoogleCalendarStamp, IntegrationError, Result};

#[path = "microsoft.rs"]
mod microsoft;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryPerson {
    pub remote_id: String,
    pub name: Option<String>,
    pub email: Option<String>,
    /// Provider-supplied photo location; not persisted in the library.
    pub photo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<crate::AccountDirectorySource>,
}

/// One Google calendar the signed-in account may read events of (role reader or above).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoogleCalendar {
    pub id: String,
    pub name: Option<String>,
    pub primary: bool,
    pub access_role: String,
}

/// The Google event fields BroScribe reads; descriptions, locations, time zones and
/// attachments are never requested. Top-level `etag` is included so single-page
/// conditional revalidation still works if an intermediary strips the HTTP `ETag` header.
const GOOGLE_EVENT_FIELDS: &str = "etag,items(id,status,summary,start(dateTime,date),end(dateTime,date),visibility,hangoutLink,conferenceData/entryPoints(entryPointType,uri),attendees(email,displayName,self,resource,responseStatus),iCalUID,originalStartTime(dateTime,date)),nextPageToken";

const GOOGLE_EVENTS_MAX_RESULTS: &str = "2500";
const GOOGLE_EVENTS_FALLBACK_MAX_RESULTS: &str = "250";

/// The Google People fields BroScribe reads alongside `readMask`; omits unused metadata.
const GOOGLE_PEOPLE_FIELDS: &str =
    "people(resourceName,names/displayName,emailAddresses/value,photos/url),nextPageToken";

/// OData minimal-wire JSON header for Microsoft Graph GETs: strips `@odata.context` and
/// per-item `@odata.etag` while preserving `@odata.nextLink` per the OData JSON spec.
const GRAPH_JSON_ACCEPT: &str = "application/json;odata.metadata=none";

pub(crate) struct Backend<'a> {
    pub id: IntegrationId,
    pub settings: &'a IntegrationSettings,
    pub endpoints: &'a Endpoints,
    pub http: &'a Http,
}

/// Fenced single-page Google calendar cache entries eligible for conditional `If-None-Match`.
#[derive(Debug, Default)]
pub(crate) struct GoogleConditionalCache {
    pub etags: BTreeMap<String, String>,
    pub events_by_calendar: BTreeMap<String, Vec<CalendarEvent>>,
}

/// One read of the selected Google calendars.
#[derive(Debug, Default)]
pub(crate) struct GoogleCalendarRead {
    pub events: Vec<CalendarEvent>,
    /// Calendar ID owning each entry in `events` (1:1 by index).
    pub event_calendars: Vec<String>,
    /// Single-page ETags returned (or confirmed via 304) per calendar ID.
    pub etags: BTreeMap<String, String>,
    /// Selected calendars this account can no longer read (deleted, unshared or refused),
    /// kept even when another calendar's read then failed or its credential was rejected.
    pub lost: Vec<String>,
    /// The read stopped at this failure (a credential rejection, a transient or an
    /// unexpected error, not a loss): `events` are then incomplete and must never be
    /// published as the selection's copy.
    pub failure: Option<IntegrationError>,
}

enum GoogleEventPages {
    NotModified {
        etag: Option<String>,
    },
    Modified {
        items: Vec<Value>,
        etag: Option<String>,
    },
}

impl GoogleCalendarRead {
    /// The access token was rejected (API 401): the read stopped, the losses stand.
    pub fn rejected(&self) -> bool {
        matches!(self.failure, Some(IntegrationError::ReauthRequired(_)))
    }
}

fn text(v: &Value, field: &str) -> Option<String> {
    v.get(field)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}
fn date(v: &Value) -> Option<DateTime<Utc>> {
    if let Some(t) = v.get("dateTime").and_then(Value::as_str) {
        DateTime::parse_from_rfc3339(t)
            .map(|t| t.with_timezone(&Utc))
            .ok()
            .or_else(|| {
                NaiveDateTime::parse_from_str(t, "%Y-%m-%dT%H:%M:%S%.f")
                    .ok()
                    .map(|t| t.and_utc())
            })
    } else {
        NaiveDate::parse_from_str(v.get("date")?.as_str()?, "%Y-%m-%d")
            .ok()?
            .and_hms_opt(0, 0, 0)
            .map(|t| t.and_utc())
    }
}
fn same_origin(a: &str, b: &str) -> bool {
    let parse = |s: &str| s.parse::<ureq::http::Uri>().ok();
    match (parse(a), parse(b)) {
        (Some(a), Some(b)) => a.scheme_str() == b.scheme_str() && a.authority() == b.authority(),
        _ => false,
    }
}

/// Graph People search for `query` as one literal: Graph's search language
/// needs quotes around names with spaces and e-mail addresses (`@`), and URL
/// encoding alone does not supply them.
#[cfg(test)]
fn graph_people_search_url(base: &str, query: &str) -> String {
    graph_people_search_url_with_top(base, query, 100)
}

fn graph_people_search_url_with_top(base: &str, query: &str, top: usize) -> String {
    let search = graph_search_literal(query);
    let top = top.to_string();
    format!(
        "{base}/me/people?{}",
        build_query(&[
            ("$search", &search),
            (
                "$select",
                "id,displayName,userPrincipalName,scoredEmailAddresses",
            ),
            ("$top", &top),
        ])
    )
}

/// `query` as a double-quoted search literal, inner quotes and backslashes
/// escaped with a backslash.
fn graph_search_literal(query: &str) -> String {
    let mut out = String::with_capacity(query.len() + 2);
    out.push('"');
    for c in query.chars() {
        if matches!(c, '"' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

impl Backend<'_> {
    fn json_accept(&self) -> &'static str {
        if self.id.is_graph() {
            GRAPH_JSON_ACCEPT
        } else {
            "application/json"
        }
    }

    fn get_json(&self, url: &str, token: &str) -> Result<Value> {
        self.get_json_with_headers(url, token, &[])
    }

    fn get_json_with_headers(
        &self,
        url: &str,
        token: &str,
        extra: &[(&str, &str)],
    ) -> Result<Value> {
        let mut headers = Vec::with_capacity(extra.len() + 1);
        headers.push(("Accept", self.json_accept()));
        headers.extend_from_slice(extra);
        let reply = self.http.get(url, Some(token), &[], &headers, None)?;
        match reply.status {
            200..=299 => reply.json("provider API"),
            _ => Err(self.response_error(&reply)),
        }
    }

    fn get_json_conditional(
        &self,
        url: &str,
        token: &str,
        if_none_match: Option<&str>,
    ) -> Result<(Option<Value>, Option<String>)> {
        let headers = [("Accept", self.json_accept())];
        let reply = self
            .http
            .get(url, Some(token), &[], &headers, if_none_match)?;
        match reply.status {
            304 if if_none_match.is_some() => Ok((None, reply.etag)),
            200..=299 => Ok((Some(reply.json("provider API")?), reply.etag)),
            _ => Err(self.response_error(&reply)),
        }
    }

    fn response_error(&self, reply: &Reply) -> IntegrationError {
        let rate_limited = self.id == IntegrationId::Google
            && reply.status == 403
            && serde_json::from_slice::<Value>(&reply.body)
                .ok()
                .is_some_and(|body| {
                    body.pointer("/error/errors")
                        .and_then(Value::as_array)
                        .is_some_and(|errors| {
                            errors.iter().any(|error| {
                                matches!(
                                    error.get("reason").and_then(Value::as_str),
                                    Some("rateLimitExceeded" | "userRateLimitExceeded")
                                )
                            })
                        })
                });
        match reply.status {
            401 => IntegrationError::ReauthRequired(self.id.to_string()),
            403 if !rate_limited => IntegrationError::Forbidden(self.id.to_string()),
            404 if self.id == IntegrationId::Google => {
                IntegrationError::Core(broscribe_core::Error::NotFound("Google resource".into()))
            }
            403 | 408 | 429 | 500..=599 => {
                IntegrationError::Transient(format!("provider API HTTP {}", reply.status))
            }
            _ => IntegrationError::Service(format!("provider API HTTP {}", reply.status)),
        }
    }

    fn pages(
        &self,
        initial: String,
        base: &str,
        token: &str,
        collection: &str,
    ) -> Result<Vec<Value>> {
        self.pages_with_headers(initial, base, token, collection, &[])
    }

    fn pages_with_headers(
        &self,
        initial: String,
        base: &str,
        token: &str,
        collection: &str,
        extra: &[(&str, &str)],
    ) -> Result<Vec<Value>> {
        let mut out = Vec::new();
        let mut url = initial.clone();
        let mut seen = std::collections::HashSet::new();
        loop {
            if !same_origin(&url, base) || !seen.insert(url.clone()) {
                return Err(crate::service::service_error(
                    "invalid_pagination",
                    "invalid provider pagination URL",
                ));
            }
            if seen.len() > 100 || out.len() > 10_000 {
                return Err(crate::service::service_error(
                    "pagination_limit",
                    "provider pagination exceeded its bound",
                ));
            }
            let mut page = self.get_json_with_headers(&url, token, extra)?;
            if self.id.is_graph() && !page.get(collection).is_some_and(Value::is_array) {
                return Err(crate::service::service_error(
                    "invalid_provider_response",
                    "provider collection is missing or invalid",
                ));
            }
            if let Some(Value::Array(items)) = page.get_mut(collection).map(Value::take) {
                out.extend(items);
                if out.len() > 10_000 {
                    return Err(crate::service::service_error(
                        "pagination_limit",
                        "provider collection exceeded its bound",
                    ));
                }
            }
            if self.id.is_graph() {
                let Some(next) = text(&page, "@odata.nextLink") else {
                    break;
                };
                url = next;
            } else {
                let Some(next) = text(&page, "nextPageToken") else {
                    break;
                };
                url = format!("{initial}&{}", build_query(&[("pageToken", &next)]));
            }
        }
        Ok(out)
    }

    /// Google `events.list` pagination with optional page-1 `If-None-Match` conditional read.
    /// Single-page responses retain their `ETag`; multi-page responses omit it conservatively.
    fn google_event_pages(
        &self,
        initial: String,
        base: &str,
        token: &str,
        if_none_match: Option<&str>,
    ) -> Result<GoogleEventPages> {
        let mut out = Vec::new();
        let mut url = initial.clone();
        let mut seen = std::collections::HashSet::new();
        let mut first_page = true;
        let mut first_etag = None;
        loop {
            if !same_origin(&url, base) || !seen.insert(url.clone()) {
                return Err(crate::service::service_error(
                    "invalid_pagination",
                    "invalid provider pagination URL",
                ));
            }
            if seen.len() > 100 || out.len() > 10_000 {
                return Err(crate::service::service_error(
                    "pagination_limit",
                    "provider pagination exceeded its bound",
                ));
            }
            let cond = if first_page { if_none_match } else { None };
            let (page, etag) = self.get_json_conditional(&url, token, cond)?;
            let Some(mut page) = page else {
                return Ok(GoogleEventPages::NotModified {
                    etag: etag
                        .filter(|tag| crate::service::is_valid_http_etag(tag))
                        .or_else(|| if_none_match.map(str::to_owned)),
                });
            };
            if first_page {
                first_etag = etag
                    .filter(|tag| crate::service::is_valid_http_etag(tag))
                    .or_else(|| {
                        text(&page, "etag").filter(|tag| crate::service::is_valid_http_etag(tag))
                    });
                first_page = false;
            }
            if let Some(Value::Array(items)) = page.get_mut("items").map(Value::take) {
                out.extend(items);
                if out.len() > 10_000 {
                    return Err(crate::service::service_error(
                        "pagination_limit",
                        "provider collection exceeded its bound",
                    ));
                }
            }
            let Some(next) = text(&page, "nextPageToken") else {
                break;
            };
            first_etag = None;
            url = format!("{initial}&{}", build_query(&[("pageToken", &next)]));
        }
        Ok(GoogleEventPages::Modified {
            items: out,
            etag: first_etag,
        })
    }

    fn google_only(&self) -> Result<&str> {
        if self.id != IntegrationId::Google {
            return Err(crate::service::service_error(
                "account_required",
                "Microsoft calendar reads require an explicit account and route",
            ));
        }
        Ok(self.endpoints.api.trim_end_matches('/'))
    }

    /// The signed-in Google account as the calendar read scope reports it: the primary
    /// calendar's identifier is the account address. No profile or e-mail scope is used.
    pub fn google_identity(&self, token: &str) -> Result<crate::AccountInfo> {
        let base = self.google_only()?;
        let primary = self.get_json(
            &format!(
                "{base}/calendars/primary?{}",
                build_query(&[("fields", "id,summary")])
            ),
            token,
        )?;
        let email = text(&primary, "id")
            .filter(|id| id.contains('@'))
            .map(|id| id.to_lowercase())
            .ok_or_else(|| {
                crate::service::service_error(
                    "account_identity_unavailable",
                    "Google did not report the signed-in account",
                )
            })?;
        let name = text(&primary, "summary").filter(|s| !s.eq_ignore_ascii_case(&email));
        Ok(crate::AccountInfo {
            name,
            email: Some(email),
        })
    }

    /// Calendars of the signed-in Google account whose events it may read.
    pub fn google_calendars(&self, token: &str) -> Result<Vec<GoogleCalendar>> {
        let base = self.google_only()?;
        let url = format!(
            "{base}/users/me/calendarList?{}",
            build_query(&[
                ("minAccessRole", "reader"),
                ("maxResults", "250"),
                (
                    "fields",
                    "items(id,summary,summaryOverride,primary,accessRole),nextPageToken"
                ),
            ])
        );
        Ok(self
            .pages(url, &self.endpoints.api, token, "items")?
            .into_iter()
            .filter_map(|v| {
                let access_role = text(&v, "accessRole")?;
                if !matches!(access_role.as_str(), "reader" | "writer" | "owner") {
                    return None;
                }
                Some(GoogleCalendar {
                    id: text(&v, "id")?,
                    name: text(&v, "summaryOverride").or_else(|| text(&v, "summary")),
                    primary: v.get("primary").and_then(Value::as_bool) == Some(true),
                    access_role,
                })
            })
            .collect())
    }

    /// Minimal single-page check of whether the account's calendar access itself still
    /// stands after every selected calendar was refused (403). Avoids downloading every
    /// page of the calendar list just to distinguish per-calendar loss from account-wide
    /// withdrawal.
    fn google_calendar_access_probe(&self, token: &str) -> Result<()> {
        let base = self.google_only()?;
        let url = format!(
            "{base}/users/me/calendarList?{}",
            build_query(&[
                ("minAccessRole", "reader"),
                ("maxResults", "1"),
                ("fields", "items(id)"),
            ])
        );
        self.get_json(&url, token).map(|_| ())
    }

    /// Events of the explicitly selected Google calendars, stamped with the account and
    /// selection generations they are read under. Only the fields used below are requested.
    /// A selected calendar Google no longer has for this account (404) or refuses (403) is
    /// reported lost while the others are still read. Any other failure, a rejected access
    /// token included, stops the read and is returned in [`GoogleCalendarRead::failure`]
    /// beside the losses already observed.
    /// When no calendar was read and one was refused under an accepted token, the account's
    /// calendar list decides: refused there too means the account's calendar access itself
    /// was withdrawn (`Forbidden`); a list that cannot be read is a failure that keeps the
    /// losses, and a rejected token there replaces an earlier failure.
    /// Only that withdrawal is an `Err`.
    pub fn calendar(
        &self,
        token: &str,
        calendar_ids: &[String],
        stamp: GoogleCalendarStamp,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        cached: &mut GoogleConditionalCache,
    ) -> Result<GoogleCalendarRead> {
        let base = self.google_only()?;
        let from = start.to_rfc3339();
        let to = end.to_rfc3339();
        let mut read = GoogleCalendarRead::default();
        let mut any_read = false;
        let mut refused = false;
        let events_url = |calendar_id: &str, max_results: &str| {
            format!(
                "{base}/calendars/{}/events?{}",
                pct_encode(calendar_id),
                build_query(&[
                    ("timeMin", &from),
                    ("timeMax", &to),
                    ("singleEvents", "true"),
                    ("maxResults", max_results),
                    ("fields", GOOGLE_EVENT_FIELDS),
                ])
            )
        };
        let mut seen_calendars = std::collections::HashSet::with_capacity(calendar_ids.len());
        for calendar_id in calendar_ids {
            if !seen_calendars.insert(calendar_id.as_str()) {
                continue;
            }
            let url = events_url(calendar_id, GOOGLE_EVENTS_MAX_RESULTS);
            let if_none_match = cached.etags.get(calendar_id).map(String::as_str);
            let result =
                match self.google_event_pages(url, &self.endpoints.api, token, if_none_match) {
                    Err(error) if crate::http::is_reply_too_large(&error) => {
                        // A very dense 2,500-event page exceeded the 16 MiB response cap:
                        // retry from page 1 with the smaller legacy page size (without reusing
                        // an ETag cached for `maxResults=2500`).
                        let fallback = events_url(calendar_id, GOOGLE_EVENTS_FALLBACK_MAX_RESULTS);
                        self.google_event_pages(fallback, &self.endpoints.api, token, None)
                            .map(|pages| match pages {
                                GoogleEventPages::Modified { items, .. } => {
                                    GoogleEventPages::Modified { items, etag: None }
                                }
                                other => other,
                            })
                    }
                    other => other,
                };
            match result {
                Ok(GoogleEventPages::NotModified { etag }) => {
                    any_read = true;
                    if let Some(events) = cached.events_by_calendar.remove(calendar_id) {
                        read.event_calendars
                            .extend(std::iter::repeat_n(calendar_id.clone(), events.len()));
                        read.events.extend(events);
                    }
                    if let Some(etag) = etag {
                        read.etags.insert(calendar_id.clone(), etag);
                    }
                }
                Ok(GoogleEventPages::Modified { items, etag }) => {
                    any_read = true;
                    for event in items.iter().filter_map(|v| self.google_event(v, stamp)) {
                        read.events.push(event);
                        read.event_calendars.push(calendar_id.clone());
                    }
                    if let Some(etag) = etag {
                        read.etags.insert(calendar_id.clone(), etag);
                    }
                }
                Err(IntegrationError::Forbidden(_)) => {
                    refused = true;
                    read.lost.push(calendar_id.clone());
                }
                Err(IntegrationError::Core(broscribe_core::Error::NotFound(_))) => {
                    read.lost.push(calendar_id.clone());
                }
                // A rejected token (401) included: the losses stay with the read.
                Err(error) => {
                    read.failure = Some(error);
                    break;
                }
            }
        }
        if refused && !any_read && !read.rejected() {
            match self.google_calendar_access_probe(token) {
                Ok(_) => {}
                Err(error @ IntegrationError::Forbidden(_)) => return Err(error),
                // A rejected token is retried with fresh credentials whatever failed before.
                Err(error @ IntegrationError::ReauthRequired(_)) => read.failure = Some(error),
                // A failure seen earlier stays the one reported.
                Err(error) => {
                    if read.failure.is_none() {
                        read.failure = Some(error);
                    }
                }
            }
        }
        Ok(read)
    }

    fn google_event(&self, v: &Value, stamp: GoogleCalendarStamp) -> Option<CalendarEvent> {
        if v.get("status").and_then(Value::as_str) == Some("cancelled")
            || v.pointer("/start/date").is_some()
            || matches!(
                v.get("visibility").and_then(Value::as_str),
                Some("private" | "confidential")
            )
            || v.get("attendees")
                .and_then(Value::as_array)
                .is_some_and(|attendees| {
                    attendees.iter().any(|a| {
                        a.get("self").and_then(Value::as_bool) == Some(true)
                            && a.get("responseStatus").and_then(Value::as_str) == Some("declined")
                    })
                })
        {
            return None;
        }
        let id = text(v, "id")?;
        let start = v.get("start").and_then(date)?;
        let end = v.get("end").and_then(date)?;
        let mut links: Vec<String> = text(v, "hangoutLink").into_iter().collect();
        for entry in v
            .pointer("/conferenceData/entryPoints")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if entry.get("entryPointType").and_then(Value::as_str) == Some("video")
                && let Some(l) = text(entry, "uri")
                && !links.contains(&l)
            {
                links.push(l);
            }
        }
        let attendees = v
            .get("attendees")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|a| {
                a.get("resource").and_then(Value::as_bool) != Some(true)
                    && a.get("responseStatus").and_then(Value::as_str) != Some("declined")
            })
            .map(|a| Attendee {
                name: text(a, "displayName"),
                email: text(a, "email"),
                is_self: a.get("self").and_then(Value::as_bool).unwrap_or(false),
            })
            .collect();
        Some(CalendarEvent {
            id,
            integration: self.id,
            title: text(v, "summary"),
            start,
            end,
            app: meeting_app(&links),
            join_links: links,
            attendees,
            account_generation: None,
            remote: None,
            google: Some(stamp),
            ical_uid: text(v, "iCalUID"),
            occurrence_id: match v.get("originalStartTime") {
                Some(original) => date(original),
                None => Some(start),
            }
            .map(|original| original.to_rfc3339()),
        })
    }

    fn directory_url(&self, base: &str, query: &str, page_size: usize) -> String {
        let size = page_size.to_string();
        if self.id.is_graph() {
            if self.settings.directory == GraphDirectory::PeopleRead {
                graph_people_search_url_with_top(base, query, page_size)
            } else {
                let escaped = query.replace('\'', "''");
                let filter =
                    format!("startswith(displayName,'{escaped}') or startswith(mail,'{escaped}')");
                format!(
                    "{base}/users?{}",
                    build_query(&[
                        ("$filter", &filter),
                        ("$select", "id,displayName,mail,userPrincipalName"),
                        ("$top", &size)
                    ])
                )
            }
        } else {
            format!(
                "{base}/people:searchDirectoryPeople?{}",
                build_query(&[
                    ("query", query),
                    ("readMask", "names,emailAddresses,photos"),
                    ("fields", GOOGLE_PEOPLE_FIELDS),
                    ("sources", "DIRECTORY_SOURCE_TYPE_DOMAIN_PROFILE"),
                    ("pageSize", &size)
                ])
            )
        }
    }

    fn parse_directory_person(&self, base: &str, v: Value) -> Option<DirectoryPerson> {
        if self.id.is_graph() {
            let remote_id = text(&v, "id")?;
            let email = text(&v, "mail")
                .or_else(|| text(&v, "userPrincipalName"))
                .or_else(|| {
                    v.pointer("/scoredEmailAddresses/0/address")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let photo_url =
                (self.settings.directory == GraphDirectory::UserReadBasicAll).then(|| {
                    format!(
                        "{base}/users/{}/photos/120x120/$value",
                        pct_encode(&remote_id)
                    )
                });
            Some(DirectoryPerson {
                remote_id,
                name: text(&v, "displayName"),
                email,
                photo_url,
                source: None,
            })
        } else {
            Some(DirectoryPerson {
                source: None,
                remote_id: text(&v, "resourceName")?,
                name: v
                    .pointer("/names/0/displayName")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                email: v
                    .pointer("/emailAddresses/0/value")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                photo_url: v
                    .pointer("/photos/0/url")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        }
    }

    pub fn directory(&self, token: &str, query: &str) -> Result<Vec<DirectoryPerson>> {
        self.directory_with_options(token, query, 100, None, None)
    }

    /// Bounded exact-email directory lookup (used for standalone photo caching): uses a
    /// smaller page size, stops paginating as soon as a page contains an exact
    /// case-insensitive match for `email`, and caps pagination at 2 pages so a non-matching
    /// alias never issues dozens of small requests.
    pub fn directory_for_email(&self, token: &str, email: &str) -> Result<Vec<DirectoryPerson>> {
        self.directory_with_options(token, email, 10, Some(email), Some(2))
    }

    /// Minimal single-page (`$top=1`) directory check for incremental permission verification.
    pub(crate) fn verify_directory(&self, token: &str) -> Result<()> {
        let base = self.endpoints.directory_api.trim_end_matches('/');
        let url = self.directory_url(base, "BroScribe permission check", 1);
        let page = self.get_json(&url, token)?;
        if self.id.is_graph() && !page.get("value").is_some_and(Value::is_array) {
            return Err(crate::service::service_error(
                "invalid_provider_response",
                "provider collection is missing or invalid",
            ));
        }
        Ok(())
    }

    fn directory_with_options(
        &self,
        token: &str,
        query: &str,
        page_size: usize,
        stop_on_email: Option<&str>,
        max_pages: Option<usize>,
    ) -> Result<Vec<DirectoryPerson>> {
        let base = self.endpoints.directory_api.trim_end_matches('/');
        let initial = self.directory_url(base, query, page_size);
        let collection = if self.id.is_graph() {
            "value"
        } else {
            "people"
        };
        let mut people = Vec::new();
        let mut raw_count = 0usize;
        let mut url = initial.clone();
        let mut seen = std::collections::HashSet::new();
        loop {
            if !same_origin(&url, base) || !seen.insert(url.clone()) {
                return Err(crate::service::service_error(
                    "invalid_pagination",
                    "invalid provider pagination URL",
                ));
            }
            if seen.len() > 100 || raw_count > 10_000 {
                return Err(crate::service::service_error(
                    "pagination_limit",
                    "provider pagination exceeded its bound",
                ));
            }
            let page = self.get_json(&url, token)?;
            if self.id.is_graph() && !page.get(collection).is_some_and(Value::is_array) {
                return Err(crate::service::service_error(
                    "invalid_provider_response",
                    "provider collection is missing or invalid",
                ));
            }
            let mut matched = false;
            if let Some(items) = page.get(collection).and_then(Value::as_array) {
                raw_count += items.len();
                if raw_count > 10_000 {
                    return Err(crate::service::service_error(
                        "pagination_limit",
                        "provider collection exceeded its bound",
                    ));
                }
                for v in items {
                    if let Some(person) = self.parse_directory_person(base, v.clone()) {
                        if stop_on_email.is_some_and(|want| {
                            person
                                .email
                                .as_deref()
                                .is_some_and(|e| e.eq_ignore_ascii_case(want))
                        }) {
                            matched = true;
                        }
                        people.push(person);
                    }
                }
            }
            if matched || max_pages.is_some_and(|cap| seen.len() >= cap) {
                break;
            }
            if self.id.is_graph() {
                let Some(next) = text(&page, "@odata.nextLink") else {
                    break;
                };
                url = next;
            } else {
                let Some(next) = text(&page, "nextPageToken") else {
                    break;
                };
                url = format!("{initial}&{}", build_query(&[("pageToken", &next)]));
            }
        }
        Ok(people)
    }

    pub fn photo(&self, token: &str, person: &DirectoryPerson) -> Result<Option<Vec<u8>>> {
        let Some(url) = person.photo_url.as_deref() else {
            return Ok(None);
        };
        let own_origin = same_origin(url, &self.endpoints.directory_api);
        // Google serves profile images from a separate public image CDN. Never send its bearer token there.
        let google_cdn = !self.id.is_graph()
            && url.parse::<ureq::http::Uri>().ok().is_some_and(|u| {
                u.scheme_str() == Some("https")
                    && u.host().is_some_and(|h| {
                        h == "googleusercontent.com" || h.ends_with(".googleusercontent.com")
                    })
            });
        if !own_origin && !google_cdn {
            return Err(IntegrationError::Service("unexpected photo origin".into()));
        }
        let bearer = own_origin.then_some(token);
        let r = self.http.get(url, bearer, &[], &[], None)?;
        match r.status {
            200 => Ok(Some(r.body)),
            404 => {
                // Microsoft Graph serves 120x120 thumbnails for most directory avatars; fall
                // back to the full photo endpoint only when that thumbnail size is absent.
                if self.id.is_graph()
                    && own_origin
                    && let Some(prefix) = url.strip_suffix("/photos/120x120/$value")
                {
                    let fallback = format!("{prefix}/photo/$value");
                    let r = self.http.get(&fallback, bearer, &[], &[], None)?;
                    return match r.status {
                        200 => Ok(Some(r.body)),
                        404 => Ok(None),
                        _ => Err(self.response_error(&r)),
                    };
                }
                Ok(None)
            }
            _ => Err(self.response_error(&r)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::pct_decode;

    fn search_of(url: &str) -> String {
        let (path, query) = url.split_once('?').unwrap();
        assert_eq!(path, "https://graph.example.invalid/v1.0/me/people");
        let (key, value) = query.split('&').next().unwrap().split_once('=').unwrap();
        assert_eq!(key, "%24search");
        pct_decode(value).unwrap()
    }

    #[test]
    fn graph_people_search_sends_quoted_escaped_literals() {
        let base = "https://graph.example.invalid/v1.0";
        let name = graph_people_search_url(base, "Mira Example");
        assert_eq!(
            name,
            format!(
                "{base}/me/people?%24search=%22Mira%20Example%22&%24select=id%2CdisplayName%2CuserPrincipalName%2CscoredEmailAddresses&%24top=100"
            )
        );
        assert_eq!(search_of(&name), "\"Mira Example\"");
        let email = graph_people_search_url(base, "mira@example.invalid");
        assert_eq!(search_of(&email), "\"mira@example.invalid\"");
        assert!(email.contains("%22mira%40example.invalid%22"));
        let odd = graph_people_search_url(base, r#"Mi"ra \ Ex"#);
        assert_eq!(search_of(&odd), r#""Mi\"ra \\ Ex""#);
    }
}
