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
/// Source bytes per RFC 2047 encoded word: 45 bytes encode to 60 base64
/// characters, so `=?UTF-8?B?…?=` stays within the 75-character limit.
const ENCODED_WORD_BYTES: usize = 45;
/// A header line holds at most 78 characters, `Subject: ` included.
const PLAIN_SUBJECT_CHARS: usize = 69;

/// An unsent e-mail for the person's mail client to open.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct EmailDraft {
    pub to: Vec<String>,
    pub subject: String,
    pub body: String,
}

/// A calendar event for the person's calendar app to import.
#[derive(Clone, Debug, Eq, PartialEq)]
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
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct TaskDraft {
    pub title: String,
    pub owner: Option<String>,
    /// A human label such as “Friday”, shown as written.
    pub due: Option<String>,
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
            out.push_str(&format!("To: {}\r\n", self.to.join(", ")));
        }
        out.push_str(&format!("Subject: {}\r\n", encode_subject(&self.subject)));
        out.push_str("Content-Type: text/plain; charset=utf-8\r\n");
        out.push_str("Content-Transfer-Encoding: 8bit\r\n\r\n");
        out.push_str(&crlf(&self.body));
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

/// One line per task: `- [ ] Title (Owner, due Friday)`.
pub fn format_task_list(tasks: &[TaskDraft]) -> String {
    let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    tasks
        .iter()
        .map(|task| {
            let mut line = format!("- [ ] {}", one_line(&task.title));
            let details: Vec<String> = task
                .owner
                .iter()
                .map(|owner| one_line(owner))
                .chain(task.due.iter().map(|due| format!("due {}", one_line(due))))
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
/// character, whitespace or delimiter that could end the value early.
fn check_address(address: &str) -> Result<()> {
    let ok = address.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty() && !domain.is_empty() && !domain.contains('@')
    }) && !address
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || "<>,;:\"\\".contains(c));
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

/// A subject as plain ASCII when it fits one line, else RFC 2047 encoded words.
fn encode_subject(subject: &str) -> String {
    if subject.is_ascii() && subject.len() <= PLAIN_SUBJECT_CHARS {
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
            "no-at-sign",
            "a b@example.invalid",
            "",
        ] {
            let mut draft = invite();
            draft.attendees = vec![bad.into()];
            assert_eq!(draft.render_ics().unwrap_err().code(), "invalid_input");
        }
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
             To: ada@example.invalid, bo@example.invalid\r\n\
             Subject: Notes\r\n\
             Content-Type: text/plain; charset=utf-8\r\n\
             Content-Transfer-Encoding: 8bit\r\n\r\n\
             one\r\ntwo\r\nthree\r\nfour"
        );
    }

    #[test]
    fn eml_encodes_non_ascii_and_long_subjects() {
        let decode = |eml: &str| {
            let header = eml.split("\r\n\r\n").next().unwrap();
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
        for subject in ["Résumé de la réunion", &"é".repeat(60), &"long ".repeat(30)] {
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
                ..TaskDraft::default()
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
    }
}
