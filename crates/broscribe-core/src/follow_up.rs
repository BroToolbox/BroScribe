//! Follow-up drafts: an unsent e-mail (`.eml`), a calendar invite (`.ics`)
//! and a copyable task list. Everything here is pure text: the platform
//! `FollowUpLauncher` writes the rendered file with mode 0600 and opens it, so
//! no draft text ever reaches a child process's arguments.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::{DateTime, Duration, Utc};

use crate::{Error, Result};

/// An RFC 5545 content line may hold at most 75 octets before folding.
const ICS_LINE_OCTETS: usize = 75;
/// Source bytes per RFC 2047 encoded word: 39 bytes encode to 52 base64
/// characters, so `Subject: =?UTF-8?B?…?=` (9 + 64 = 73) stays within the
/// RFC 2047 §2 76-character header-line limit.
const ENCODED_WORD_BYTES: usize = 39;
/// A plain ASCII header line holds at most 76 characters, `Subject: ` included.
const PLAIN_SUBJECT_CHARS: usize = 67;
/// RFC 2045 §6.7 quoted-printable soft-break limit (76 including trailing `=`).
const QP_LINE_OCTETS: usize = 75;

/// An unsent e-mail for the person's mail client to open.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct EmailDraft {
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
}

/// A calendar event for the person's calendar app to import.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct CalendarInviteDraft {
    pub uid: String,
    pub title: String,
    pub start: DateTime<Utc>,
    pub duration_minutes: u32,
    pub attendees: Vec<String>,
    pub agenda: String,
    pub dtstamp: DateTime<Utc>,
}

/// One follow-up action for the clipboard or the system Reminders list.
#[derive(Clone, Debug, Default, Eq, PartialEq, serde::Serialize)]
pub struct TaskDraft {
    pub title: String,
    pub owner: Option<String>,
    /// A human label such as “Friday”, shown as written.
    pub due: Option<String>,
}

/// The user-visible outgoing fields only. Never serialize the meeting or its private notes.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct FollowUp {
    pub mail: EmailDraft,
    pub invite: CalendarInviteDraft,
    pub tasks: Vec<TaskDraft>,
    /// The action each task comes from, in the same order. Never sent out:
    /// two actions can look the same.
    #[serde(skip)]
    pub task_ids: Vec<String>,
    pub summary_stale: bool,
}

impl FollowUp {
    /// The addresses to offer for the drafts, read from the library now: the
    /// preview and the handoff both ask here.
    pub fn participant_addresses(
        lib: &crate::Library,
        meeting: &crate::schema::Meeting,
    ) -> Result<Vec<String>> {
        let leaving = crate::ops::people_leaving(lib)?;
        let forgotten = |address: &str, name: Option<&str>| {
            let since = meeting.started_at;
            crate::ops::person_forgotten_since(lib, &leaving, since, Some(address), name)
                .unwrap_or(true)
        };
        let leaving = |id: &crate::PersonId| leaving.contains_key(id);
        let people = lib.list_people()?.into_iter().filter(|p| !leaving(&p.id));
        let people = crate::render::PeopleLookup::new(people);
        Ok(offered_addresses(meeting, &people, leaving, forgotten))
    }

    /// Drafts start without recipients. Call this only when the user asks.
    pub fn address_to(&mut self, addresses: Vec<String>) {
        self.invite.attendees.clone_from(&addresses);
        self.mail.to = addresses;
    }

    pub fn from_meeting(
        meeting: &crate::schema::Meeting,
        people: &crate::render::PeopleLookup,
        now: DateTime<Utc>,
    ) -> Result<Self> {
        use crate::render::{enrichment_who, substitute_speakers};
        if !meeting.import_kind.is_meeting() {
            return Err(Error::InvalidInput("Follow-up needs a meeting.".into()));
        }
        let title = meeting
            .title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Untitled meeting");
        Ok(Self::localized(
            meeting,
            title,
            now,
            |e, text| substitute_speakers(meeting, &e.line_people, text, people),
            |e, a| {
                enrichment_who(
                    meeting,
                    &e.line_people,
                    a.owner_speaker,
                    a.owner_name.as_deref(),
                    people,
                )
            },
        ))
    }

    /// The app localizes placeholder names. Eligibility and outgoing fields stay shared.
    pub fn localized(
        meeting: &crate::schema::Meeting,
        title: &str,
        now: DateTime<Utc>,
        text: impl Fn(&crate::schema::Enrichment, &str) -> String,
        owner: impl Fn(&crate::schema::Enrichment, &crate::schema::Action) -> Option<String>,
    ) -> Self {
        let title = title.replace(char::is_control, " ");
        let summary_stale = crate::ops::enrichment_is_stale(meeting);
        let mut body = String::new();
        let (mut task_ids, mut tasks) = (Vec::new(), Vec::new());
        if let Some(e) = meeting.enrichment.as_ref().filter(|_| !summary_stale) {
            body = text(e, &e.summary);
            (task_ids, tasks) = e
                .actions
                .iter()
                .filter(|a| a.status == crate::schema::ActionStatus::Open && !a.stale)
                .map(|a| {
                    let task = TaskDraft {
                        title: text(e, &a.text),
                        owner: owner(e, a).filter(|s| !s.is_empty()),
                        due: a.due.map(|date| date.to_string()),
                    };
                    (a.id.clone(), task)
                })
                .unzip();
        }
        let invite = CalendarInviteDraft {
            uid: format!("{}-{}", meeting.id, now.timestamp_micros()),
            title: title.clone(),
            start: now + Duration::days(7),
            duration_minutes: 30,
            attendees: Vec::new(),
            agenda: body.clone(),
            dtstamp: now,
        };
        let mail = EmailDraft {
            to: Vec::new(),
            subject: title,
            body,
        };
        Self {
            mail,
            invite,
            tasks,
            task_ids,
            summary_stale,
        }
    }
}

/// One address for each person at the meeting except the user: the one the
/// calendar invited, else the first of the live profile of someone the user
/// chose or whose voice they confirmed. A name never offers an address, but it
/// can withhold one: a guest's who was forgotten by name, and a profile's while
/// a guest nobody knows was invited under that name.
fn offered_addresses(
    meeting: &crate::schema::Meeting,
    people: &crate::render::PeopleLookup,
    leaving: impl Fn(&crate::PersonId) -> bool,
    forgotten: impl Fn(&str, Option<&str>) -> bool,
) -> Vec<String> {
    use crate::fold;
    use crate::names::folded_name;
    use crate::schema::{Assignment, Participant, Person};
    use std::collections::HashSet;
    let rows = &meeting.participants;
    let has = |person: &Person, address: &str| person.emails.iter().any(|e| fold(e) == address);
    // An address belongs to the one live profile that has it, else to the
    // person its row is linked to, else to a guest.
    let holder = |row: &Participant| {
        let address = fold(row.email.as_deref()?);
        let mut holders = people.iter().filter(|person| has(person, &address));
        holders.next().filter(|_| holders.next().is_none())
    };
    let linked = |row: &Participant| people.get(row.person_id.as_ref()?);
    // The user's profiles and addresses.
    let own: Vec<_> = rows.iter().filter(|row| row.is_self).collect();
    let own_ids: HashSet<_> = (own.iter())
        .flat_map(|row| [row.person_id.as_ref(), holder(row).map(|person| &person.id)])
        .flatten()
        .chain(people.iter().filter(|p| p.is_self).map(|p| &p.id))
        .collect();
    let own_addresses: HashSet<_> = (people.iter())
        .filter(|person| own_ids.contains(&person.id))
        .flat_map(|person| &person.emails)
        .chain(own.iter().filter_map(|row| row.email.as_ref()))
        .map(|address| fold(address))
        .collect();

    let calendar = |row: &&Participant| row.evidence.iter().any(|e| e == "calendar");
    // Whoever has that address too: it goes with the person of the row.
    let staying = |row: &&Participant| !row.person_id.as_ref().is_some_and(&leaving);
    let invited = rows.iter().filter(calendar).filter(staying);
    let invited = invited.filter_map(|row| {
        let person = holder(row).or_else(|| linked(row));
        // A link to a profile that is gone is a forget under way.
        let known = person.is_some() || row.person_id.is_none();
        let name = row.name.as_deref().filter(|_| person.is_none());
        known.then_some((person, row.email.as_deref()?, name))
    });
    let invited: Vec<_> = invited.collect();
    let guests: Vec<_> = (invited.iter())
        .filter_map(|(_, _, name)| name.map(folded_name))
        .filter(|name| !name.is_empty())
        .collect();
    // By the user: while recording, or in an import by an address of theirs.
    let chosen = rows.iter().filter_map(|row| {
        let person = linked(row)?;
        let address = row.email.as_deref().filter(|_| row.evidence.is_empty());
        let imported = address.is_some_and(|address| has(person, &fold(address)));
        (imported || row.evidence.iter().any(|e| e == "user")).then_some(person)
    });
    let voices = meeting.speakers.iter();
    let voices = voices.filter(|speaker| speaker.assignment == Assignment::Confirmed);
    let certain = chosen
        .chain(voices.filter_map(|speaker| people.get(speaker.person_id.as_ref()?)))
        .filter(|person| {
            let mut names = std::iter::once(&person.name).chain(&person.aliases);
            !names.any(|name| guests.contains(&folded_name(name)))
        })
        .flat_map(|person| {
            person
                .emails
                .iter()
                .map(move |e| (Some(person), &**e, None))
        });

    let mut offered: Vec<(Option<&Person>, &str)> = Vec::new();
    for (person, address, name) in invited.iter().copied().chain(certain) {
        let (address, key) = (address.trim(), fold(address));
        // The first one of a person is the one.
        let taken = offered.iter().any(|(other, address)| {
            let theirs = |person: &Person| {
                other.is_some_and(|other| other.id == person.id) || has(person, &fold(address))
            };
            fold(address) == key || person.is_some_and(theirs)
        });
        let users = person.is_some_and(|p| own_ids.contains(&p.id)) || own_addresses.contains(&key);
        if !taken && !users && check_address(address).is_ok() && !forgotten(&key, name) {
            offered.push((person, address));
        }
    }
    let addresses = offered.into_iter().map(|(_, address)| address.to_owned());
    addresses.collect()
}

impl EmailDraft {
    /// The message in `.eml` form with CRLF line ends, flagged `X-Unsent: 1`
    /// so mail clients open it as a draft. Recipients and subject must be
    /// free of control characters, so no header can be injected.
    pub fn render_eml(&self) -> Result<String> {
        for address in &self.to {
            check_address(address)?;
        }
        check_header_text("subject", &self.subject)?;
        if self.body.contains('\0') {
            return Err(Error::InvalidInput("the body contains a NUL".into()));
        }
        let mut out = String::from("MIME-Version: 1.0\r\nX-Unsent: 1\r\n");
        if !self.to.is_empty() {
            out.push_str(&format!("To: {}\r\n", self.to.join(",\r\n ")));
        }
        out.push_str(&format!("Subject: {}\r\n", encode_subject(&self.subject)));
        out.push_str("Content-Type: text/plain; charset=utf-8\r\n");
        out.push_str("Content-Transfer-Encoding: quoted-printable\r\n\r\n");
        out.push_str(&encode_quoted_printable(&crlf(&self.body)));
        Ok(out)
    }
}

impl CalendarInviteDraft {
    /// The event as an RFC 5545 `VCALENDAR` with CRLF line ends, UTC times,
    /// escaped text and lines folded at 75 octets on character boundaries.
    pub fn render_ics(&self) -> Result<String> {
        check_header_text("uid", &self.uid)?;
        if self.uid.is_empty() {
            return Err(Error::InvalidInput("the invite needs a UID".into()));
        }
        if self.duration_minutes == 0 {
            return Err(Error::InvalidInput(
                "the invite duration must be at least one minute".into(),
            ));
        }
        for address in &self.attendees {
            check_address(address)?;
        }
        let end = self
            .start
            .checked_add_signed(Duration::minutes(i64::from(self.duration_minutes)))
            .ok_or_else(|| Error::InvalidInput("the invite ends beyond the calendar".into()))?;
        let stamp = |time: DateTime<Utc>| time.format("%Y%m%dT%H%M%SZ");
        let mut lines = vec![
            "BEGIN:VCALENDAR".to_owned(),
            "VERSION:2.0".to_owned(),
            "PRODID:-//BroScribe//Follow-up//EN".to_owned(),
            "CALSCALE:GREGORIAN".to_owned(),
            "BEGIN:VEVENT".to_owned(),
            format!("UID:{}", escape_text(&self.uid)),
            format!("DTSTAMP:{}", stamp(self.dtstamp)),
            format!("DTSTART:{}", stamp(self.start)),
            format!("DTEND:{}", stamp(end)),
            format!("SUMMARY:{}", escape_text(&self.title)),
            format!("DESCRIPTION:{}", escape_text(&self.agenda)),
        ];
        lines.extend(
            self.attendees
                .iter()
                .map(|address| format!("ATTENDEE:mailto:{address}")),
        );
        lines.extend(["END:VEVENT".to_owned(), "END:VCALENDAR".to_owned()]);
        let mut out = String::new();
        for line in &lines {
            fold_into(&mut out, line);
        }
        Ok(out)
    }
}

/// Validates tasks before creating native reminders (non-empty list, every
/// task has a non-blank title). Shared by real launchers and test fakes.
pub fn validate_task_drafts(tasks: &[TaskDraft]) -> Result<()> {
    if tasks.is_empty() {
        return Err(Error::InvalidInput("there are no tasks to add".into()));
    }
    for task in tasks {
        if task.title.trim().is_empty() {
            return Err(Error::InvalidInput("a task has no title".into()));
        }
    }
    Ok(())
}

/// One line per task: `- [ ] Title (Owner, due Friday)`.
pub fn format_task_list(tasks: &[TaskDraft]) -> String {
    format_task_list_with(tasks, |due| format!("due {due}"))
}

/// Keep the same checklist syntax when the UI localizes the due date.
pub fn format_task_list_with(tasks: &[TaskDraft], format_due: impl Fn(&str) -> String) -> String {
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    tasks
        .iter()
        .map(|task| {
            let mut line = format!("- [ ] {}", one_line(&task.title));
            let details: Vec<String> = task
                .owner
                .iter()
                .map(|owner| one_line(owner))
                .filter(|owner| !owner.is_empty())
                .chain(
                    task.due
                        .iter()
                        .map(|due| one_line(due))
                        .filter(|due| !due.is_empty())
                        .map(|due| format_due(&due)),
                )
                .collect();
            if !details.is_empty() {
                line.push_str(&format!(" ({})", details.join(", ")));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// An address shared by `To:` and `ATTENDEE`: one `@`, and no control
/// character, whitespace, header delimiter or URI query/fragment character
/// (`?`, `#`, `%`) that could end or reshape `mailto:`.
fn check_address(address: &str) -> Result<()> {
    let ok = address.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && !domain.is_empty() && !domain.contains('@')
    }) && !address
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || "<>,;:\"\\?#%".contains(c));
    if ok {
        Ok(())
    } else {
        Err(Error::InvalidInput(
            "an address is empty or has characters that are not allowed".into(),
        ))
    }
}

fn check_header_text(field: &str, text: &str) -> Result<()> {
    if text.chars().any(char::is_control) {
        return Err(Error::InvalidInput(format!(
            "the {field} contains a control character"
        )));
    }
    Ok(())
}

/// Encode subjects that a mail reader could trim or interpret as encoded words.
fn encode_subject(subject: &str) -> String {
    if subject.is_ascii()
        && subject.len() <= PLAIN_SUBJECT_CHARS
        && !subject.contains("=?")
        && subject.trim() == subject
    {
        return subject.to_owned();
    }
    let mut words = Vec::new();
    let mut start = 0;
    while start < subject.len() {
        let mut end = (start + ENCODED_WORD_BYTES).min(subject.len());
        while !subject.is_char_boundary(end) {
            end -= 1;
        }
        words.push(format!(
            "=?UTF-8?B?{}?=",
            BASE64.encode(&subject.as_bytes()[start..end])
        ));
        start = end;
    }
    words.join("\r\n ")
}

fn crlf(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\n', "\r\n")
}

/// RFC 2045 §6.7 quoted-printable encoding for a CRLF-normalised UTF-8 body,
/// keeping every output line within 76 octets (RFC 5322 §2.1.1).
fn encode_quoted_printable(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split("\r\n").enumerate() {
        if idx > 0 {
            out.push_str("\r\n");
        }
        let bytes = line.as_bytes();
        let mut col = 0usize;
        for (i, &b) in bytes.iter().enumerate() {
            let is_last = i + 1 == bytes.len();
            let literal =
                matches!(b, 33..=60 | 62..=126) || ((b == b' ' || b == b'\t') && !is_last);
            let token_len = if literal { 1 } else { 3 };
            let max_col = if is_last {
                QP_LINE_OCTETS + 1
            } else {
                QP_LINE_OCTETS
            };
            if col + token_len > max_col {
                out.push_str("=\r\n");
                col = 0;
            }
            if literal {
                out.push(b as char);
            } else {
                out.push('=');
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0F) as usize] as char);
            }
            col += token_len;
        }
    }
    out
}

/// RFC 5545 TEXT: escape `\`, `;`, `,` and line breaks; drop other control
/// characters other than tab.
fn escape_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' | ';' | ',' => {
                out.push('\\');
                out.push(c);
            }
            '\r' => {
                chars.next_if_eq(&'\n');
                out.push_str("\\n");
            }
            '\n' => out.push_str("\\n"),
            c if c.is_control() && c != '\t' => {}
            c => out.push(c),
        }
    }
    out
}

/// Appends `line` and CRLF, folding at 75 octets without splitting a
/// multi-byte character; a continuation starts with one space.
fn fold_into(out: &mut String, line: &str) {
    let mut octets = 0;
    for c in line.chars() {
        if octets + c.len_utf8() > ICS_LINE_OCTETS {
            out.push_str("\r\n ");
            octets = 1;
        }
        out.push(c);
        octets += c.len_utf8();
    }
    out.push_str("\r\n");
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;

    fn invite() -> CalendarInviteDraft {
        CalendarInviteDraft {
            uid: "synthetic-1@broscribe.invalid".into(),
            title: "Plan, review; ship".into(),
            start: Utc.with_ymd_and_hms(2026, 12, 14, 9, 30, 0).unwrap(),
            duration_minutes: 45,
            attendees: vec!["ada@example.invalid".into()],
            agenda: "Line one\nLine two \\ done".into(),
            dtstamp: Utc.with_ymd_and_hms(2026, 12, 12, 8, 0, 0).unwrap(),
        }
    }

    #[test]
    fn ics_has_utc_times_escaped_text_and_crlf() {
        let ics = invite().render_ics().unwrap();
        assert!(ics.starts_with("BEGIN:VCALENDAR\r\nVERSION:2.0\r\n"));
        assert!(ics.ends_with("END:VEVENT\r\nEND:VCALENDAR\r\n"));
        for expected in [
            "DTSTAMP:20261212T080000Z",
            "DTSTART:20261214T093000Z",
            "DTEND:20261214T101500Z",
            "SUMMARY:Plan\\, review\\; ship",
            "DESCRIPTION:Line one\\nLine two \\\\ done",
            "ATTENDEE:mailto:ada@example.invalid",
        ] {
            assert!(ics.contains(&format!("\r\n{expected}\r\n")), "{expected}");
        }
        assert!(!ics.replace("\r\n", "").contains(['\r', '\n']));
    }

    #[test]
    fn ics_folds_at_75_octets_without_splitting_characters() {
        let mut draft = invite();
        draft.agenda = "é".repeat(100) + &"a".repeat(80) + "日本語";
        let ics = draft.render_ics().unwrap();
        let mut unfolded = String::new();
        for line in ics.split("\r\n").filter(|line| !line.is_empty()) {
            assert!(line.len() <= 75, "{} octets: {line}", line.len());
            match line.strip_prefix(' ') {
                Some(rest) => unfolded.push_str(rest),
                None => unfolded.push_str(&format!("\n{line}")),
            }
        }
        assert!(unfolded.contains(&format!("\nDESCRIPTION:{}", draft.agenda)));
    }

    #[test]
    fn ics_rejects_injected_attendees_and_uids() {
        for bad in [
            "a@example.invalid\r\nATTENDEE:mailto:b@example.invalid",
            "a@example.invalid\0",
            "a@example.invalid?subject=x",
            "a@example.invalid#frag",
            "a%20@example.invalid",
            "no-at-sign",
            "a b@example.invalid",
            "",
        ] {
            let mut draft = invite();
            draft.attendees = vec![bad.into()];
            assert_eq!(draft.render_ics().unwrap_err().code(), "invalid_input");
        }
        let mut draft = invite();
        draft.duration_minutes = 0;
        assert_eq!(draft.render_ics().unwrap_err().code(), "invalid_input");
        let mut draft = invite();
        draft.uid = "x\r\nEND:VEVENT".into();
        assert_eq!(draft.render_ics().unwrap_err().code(), "invalid_input");
        draft.uid.clear();
        assert_eq!(draft.render_ics().unwrap_err().code(), "invalid_input");
    }

    #[test]
    fn eml_is_an_unsent_utf8_draft() {
        let eml = EmailDraft {
            to: vec!["ada@example.invalid".into(), "bo@example.invalid".into()],
            subject: "Notes".into(),
            body: "one\ntwo\r\nthree\rfour".into(),
        }
        .render_eml()
        .unwrap();
        assert_eq!(
            eml,
            "MIME-Version: 1.0\r\nX-Unsent: 1\r\n\
             To: ada@example.invalid,\r\n bo@example.invalid\r\n\
             Subject: Notes\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Transfer-Encoding: quoted-printable\r\n\r\n\
             one\r\ntwo\r\nthree\r\nfour"
        );
    }

    #[test]
    fn eml_wraps_long_utf8_bodies_within_rfc_line_limits() {
        let long_body = format!("{} = trailing ", "Résumé ".repeat(200));
        let eml = EmailDraft {
            to: (0..40)
                .map(|i| format!("person{i}@example.invalid"))
                .collect(),
            subject: "a".repeat(70),
            body: long_body.clone(),
        }
        .render_eml()
        .unwrap();
        for line in eml.split("\r\n") {
            assert!(line.len() <= 76, "line {} bytes: {line}", line.len());
        }
        let encoded_body = eml.split("\r\n\r\n").nth(1).unwrap();
        let joined = encoded_body.replace("=\r\n", "");
        let bytes = joined.as_bytes();
        let mut decoded = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'=' {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap();
                decoded.push(u8::from_str_radix(hex, 16).unwrap());
                i += 3;
            } else {
                decoded.push(bytes[i]);
                i += 1;
            }
        }
        assert_eq!(String::from_utf8(decoded).unwrap(), long_body);
    }

    #[test]
    fn eml_preserves_encoded_word_literals_non_ascii_and_long_subjects() {
        let decode = |eml: &str| {
            let header = eml.split("\r\n\r\n").next().unwrap();
            for line in header.split("\r\n") {
                assert!(line.len() <= 76, "header line {} bytes: {line}", line.len());
            }
            let subject = header.split("Subject: ").nth(1).unwrap();
            let subject = subject.split("\r\nContent-Type").next().unwrap();
            subject
                .split("\r\n ")
                .map(|word| {
                    assert!(word.len() <= 75, "{word}");
                    let b64 = word
                        .strip_prefix("=?UTF-8?B?")
                        .and_then(|w| w.strip_suffix("?="))
                        .unwrap();
                    String::from_utf8(BASE64.decode(b64).unwrap()).unwrap()
                })
                .collect::<String>()
        };
        for subject in [
            " Notes",
            "Notes ",
            "  ",
            "=?UTF-8?B?SGVsbG8=?=",
            "Résumé de la réunion",
            &"é".repeat(60),
            &"a".repeat(70),
            &"long ".repeat(30),
        ] {
            let eml = EmailDraft {
                subject: subject.to_string(),
                ..EmailDraft::default()
            }
            .render_eml()
            .unwrap();
            assert!(!eml.contains("\r\nTo:"));
            assert_eq!(decode(&eml), *subject);
        }
    }

    #[test]
    fn eml_rejects_header_injection() {
        for (to, subject) in [
            ("a@example.invalid\r\nBcc: x@example.invalid", "Hi"),
            ("a@example.invalid, b@example.invalid", "Hi"),
            ("a@example.invalid", "Hi\r\nBcc: x@example.invalid"),
            ("a@example.invalid", "Hi\0"),
            ("a@example.invalid", "Hi\n"),
        ] {
            let draft = EmailDraft {
                to: vec![to.into()],
                subject: subject.into(),
                body: String::new(),
            };
            assert_eq!(draft.render_eml().unwrap_err().code(), "invalid_input");
        }
    }

    #[test]
    fn task_list_shows_owner_and_due_when_present() {
        let tasks = [
            TaskDraft {
                title: "Send  the\nnotes".into(),
                owner: Some("Ada".into()),
                due: Some("Friday".into()),
            },
            TaskDraft {
                title: "Book a room".into(),
                owner: None,
                due: Some("next week".into()),
            },
            TaskDraft {
                title: "Review".into(),
                owner: Some("Bo".into()),
                due: None,
            },
            TaskDraft {
                title: "Archive".into(),
                owner: Some("   ".into()),
                due: Some("\t".into()),
            },
        ];
        assert_eq!(
            format_task_list(&tasks),
            "- [ ] Send the notes (Ada, due Friday)\n\
             - [ ] Book a room (due next week)\n\
             - [ ] Review (Bo)\n\
             - [ ] Archive"
        );
        assert_eq!(format_task_list(&[]), "");
        assert!(validate_task_drafts(&tasks).is_ok());
        assert_eq!(
            validate_task_drafts(&[]).unwrap_err().code(),
            "invalid_input"
        );
        assert_eq!(
            validate_task_drafts(&[TaskDraft {
                title: " \n ".into(),
                ..TaskDraft::default()
            }])
            .unwrap_err()
            .code(),
            "invalid_input"
        );
    }

    use crate::schema::{Assignment, Meeting, Participant, Person};
    const ADA: &str = "p-a1a1a1";
    const SAM: &str = "p-b2b2b2";
    const BO: &str = "p-d4d4d4";
    const ME: &str = "p-e5e5e5";
    const NONE: [&str; 0] = [];

    fn row(evidence: &str, id: &str, name: &str, email: &str) -> Participant {
        Participant {
            name: Some(name.into()),
            email: (!email.is_empty()).then(|| email.into()),
            is_self: false,
            person_id: crate::PersonId::parse(id).ok(),
            evidence: vec![evidence.into()],
        }
    }

    /// What is offered for a meeting with these rows and confirmed voices.
    fn offered(rows: &[Participant], voices: &[&str]) -> Vec<String> {
        let person = |id: &str, name: &str, emails: &[&str]| Person {
            emails: emails.iter().map(|&email| email.into()).collect(),
            aliases: vec![format!("{} at work", &name[..2]), "(Guest)".into()],
            is_self: id == ME,
            ..Person::new(crate::PersonId::parse(id).unwrap(), name)
        };
        let people = crate::render::PeopleLookup::new([
            person(ADA, "Ada Example", &["ada@home.test", "ada@work.test"]),
            person(SAM, "Sam Example", &["sam@one.test"]),
            person("p-c3c3c3", "Sam Example", &["sam@two.test"]),
            person(BO, "Bo Example", &["not an address", "bo@new.test"]),
            person(ME, "Me Example", &["me@work.test", "me@home.test"]),
        ]);
        let mut meeting: Meeting = crate::schema::tests::sample_meeting();
        meeting.participants = rows.to_vec();
        let voice = meeting.speakers[0].clone();
        let confirmed = voices.iter().map(|id| {
            let mut voice = voice.clone();
            voice.person_id = crate::PersonId::parse(id).ok();
            voice.assignment = Assignment::Confirmed;
            voice
        });
        meeting.speakers = confirmed.collect();
        let forgotten = |address: &str, name: Option<&str>| {
            address == "gone@example.test" || name == Some("Gone Example")
        };
        offered_addresses(&meeting, &people, |_| false, forgotten)
    }

    #[test]
    fn one_address_is_offered_for_each_person_and_never_by_name_alone() {
        // The invitation decides, whichever row of the person comes first. A
        // merge can leave two invitations of one person.
        let captions = row("captions", ADA, "Ada Example", "");
        let invited = row("calendar", ADA, "Ada Example", "ada@work.test");
        let second = row("calendar", ADA, "Ada Example", "ada@home.test");
        for rows in [
            vec![captions.clone(), invited.clone()],
            vec![invited, captions, second],
        ] {
            assert_eq!(offered(&rows, &[ADA]), ["ada@work.test"], "{rows:?}");
        }
        // Someone the user chose has the address of today's profile. An
        // earlier version copied theirs into the row, and Ada has it now.
        let chosen = row("user", BO, "Bo Example", "ada@work.test");
        assert_eq!(offered(&[chosen], &[]), ["bo@new.test"]);
        // An import by an address of theirs, not by a name.
        let imported = |email: &str| {
            let evidence = vec![];
            let row = row("", ADA, "Ada Example", email);
            offered(&[Participant { evidence, ..row }], &[])
        };
        assert_eq!(imported("Ada@work.test"), ["ada@home.test"]);
        assert_eq!(imported(""), NONE);
        assert_eq!(imported("bo@new.test"), NONE);
        // A name may be the other Sam's. A guest without an invitation, and
        // a person whose profile is gone, have no address to offer.
        for unknown in [
            row("roster", ADA, "Ada Example", "ada@work.test"),
            row("roster", SAM, "Sam Example", ""),
            row("captions", SAM, "Sam Example", ""),
            row("roster", "", "Guest Example", "guest@meeting.test"),
            row("calendar", "p-f6f6f6", "Eve Example", "eve@example.test"),
            row("calendar", "", "Eve Example", "eve@x.test\r\nBcc: y@x.test"),
        ] {
            let row = std::slice::from_ref(&unknown);
            assert_eq!(offered(row, &[]), NONE, "{unknown:?}");
        }
        // The user confirmed that Sam's voice, listed as a participant or not.
        let sam = row("roster", SAM, "Sam Example", "");
        assert_eq!(offered(&[], &[SAM]), ["sam@one.test"]);
        assert_eq!(offered(&[sam], &[SAM]), ["sam@one.test"]);
    }

    #[test]
    fn a_name_withholds_an_address_but_never_offers_one() {
        // Forgotten by name: the profile had no address.
        let gone = row("calendar", "", "Gone Example", "work@example.test");
        assert_eq!(offered(&[gone], &[]), NONE);
        // The guest invited as Ada, or under her alias, is probably her.
        for name in ["ADA Example", "Ad at work"] {
            let guest = row("calendar", "", name, "ada@third.test");
            let chosen = row("user", ADA, "Ada Example", "");
            for (rows, voices) in [
                (vec![guest.clone()], &[ADA][..]),
                (vec![chosen, guest], &[]),
            ] {
                assert_eq!(offered(&rows, voices), ["ada@third.test"], "{rows:?}");
            }
        }
        // The other Sam has a profile, so these are two people.
        let other = row("calendar", "", "Sam Example", "sam@two.test");
        let both = ["sam@two.test", "sam@one.test"];
        assert_eq!(offered(&[other], &[SAM]), both);
        // This is no name.
        let nameless = row("calendar", "", "(Guest)", "guest@example.test");
        let both = ["guest@example.test", "sam@one.test"];
        assert_eq!(offered(&[nameless], &[SAM]), both);
    }

    #[test]
    fn two_invitations_of_one_profile_are_one_person() {
        // Each under another name, and neither row is linked.
        let work = row("calendar", "", "Ada at work", "ada@work.test");
        let home = row("calendar", "", "A. Example", " ADA@home.test");
        assert_eq!(offered(&[work, home], &[]), ["ada@work.test"]);
    }

    #[test]
    fn a_forgotten_address_is_withheld_whoever_its_row_is_linked_to() {
        let wrong = row("calendar", SAM, "Sam Example", "Gone@example.test");
        assert_eq!(offered(&[wrong], &[]), NONE);
    }

    #[test]
    fn no_address_of_the_user_is_offered() {
        // In their profile, or on a row marked as theirs.
        let mine = row("calendar", "", "Someone", "Me@home.test");
        let old = row("calendar", ME, "Me Example", "me@old.test");
        assert_eq!(offered(&[mine, old], &[]), NONE);
        let me = |row: Participant| Participant {
            is_self: true,
            ..row
        };
        let marked = me(row("calendar", "", "Me Example", "me@third.test"));
        let again = row("calendar", "", "Someone", "me@third.test");
        let linked = me(row("roster", BO, "Bo Example", ""));
        assert_eq!(offered(&[marked, again, linked], &[BO]), NONE);
        // The profile that has the address of a marked row is theirs too.
        let work = me(row("calendar", "", "Someone", "ada@work.test"));
        let home = row("calendar", "", "Ada Example", "ada@home.test");
        assert_eq!(offered(&[work, home], &[ADA]), NONE);
    }

    #[test]
    fn drafts_start_without_the_offered_addresses() {
        let meeting = crate::schema::tests::sample_meeting();
        let people = crate::render::PeopleLookup::new([]);
        let mut draft = FollowUp::from_meeting(&meeting, &people, Utc::now()).unwrap();
        assert!(draft.mail.to.is_empty() && draft.invite.attendees.is_empty());
        let invited = row("calendar", "", "Eve Example", "eve@example.test");
        draft.address_to(offered(&[invited], &[]));
        assert_eq!(draft.mail.to, ["eve@example.test"]);
        assert!(draft.mail.render_eml().is_ok() && draft.invite.render_ics().is_ok());
    }
}
