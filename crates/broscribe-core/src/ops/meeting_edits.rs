//! Fenced edits to the saved meeting and its generated actions.

use std::path::Path;

use chrono::{DateTime, FixedOffset, NaiveDate};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{attribution::person_label, save_and_index};
use crate::config::Config;
use crate::index::Index;
use crate::retention::delete_after;
use crate::schema::{
    Action, ActionOwner, Meeting, RetentionOverride, ReviewNote, ReviewSource, Source,
};
use crate::{Error, Library, MeetingId, PersonId, Result, WriteTx};

/// What [`set_meeting_start`] saved.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StartOutcome {
    pub meeting_id: MeetingId,
    pub started_at: DateTime<FixedOffset>,
    /// The new date made the recording due for deletion, so it is kept.
    pub recording_kept: bool,
}

/// A meeting's start with what [`set_meeting_start`] changes beside it, for
/// Undo. Equal only while none of it changed.
#[derive(Clone, Debug, PartialEq)]
pub struct MeetingStart {
    // Dates compare as instants; another offset can make it another day.
    at: (DateTime<FixedOffset>, FixedOffset),
    known: bool,
    choice: Option<RetentionOverride>,
    stale: Vec<bool>,
}

impl From<&Meeting> for MeetingStart {
    fn from(meeting: &Meeting) -> Self {
        Self {
            at: (meeting.started_at, *meeting.started_at.offset()),
            known: meeting.started_at_known,
            choice: meeting
                .recording
                .as_ref()
                .and_then(|r| r.retention_override),
            stale: meeting.generated().map(|g| g.marked_stale()).collect(),
        }
    }
}

/// Corrects when an imported meeting started. The transcript, the names, the
/// notes and the folder stay; summaries and template results, written for the
/// earlier date, become out of date. `delete_after_days` counts from the
/// start: a recording the new date alone makes due is kept.
pub fn set_meeting_start(
    lib: &Library,
    data_dir: &Path,
    id: &MeetingId,
    started_at: DateTime<FixedOffset>,
    check: impl FnOnce() -> Result<()>,
) -> Result<StartOutcome> {
    write_meeting_start(lib, data_dir, id, check, |meeting, config| {
        let now = crate::schema::now();
        let due = |m: &Meeting| delete_after(m, config).is_some_and(|at| at <= now);
        let was_due = due(meeting);
        let before = meeting.known_start_and_offset();
        meeting.started_at = started_at;
        meeting.started_at_known = true;
        if meeting.known_start_and_offset() != before {
            meeting.set_generated_stale();
        }
        let now_due = !was_due && due(meeting);
        let mut recording_kept = false;
        if let Some(recording) = &mut meeting.recording
            && now_due
            && recording.retention_override.is_none()
        {
            recording.retention_override = Some(RetentionOverride::Keep);
            recording_kept = true;
        }
        StartOutcome {
            meeting_id: id.clone(),
            started_at,
            recording_kept,
        }
    })
}

/// Undoes or redoes [`set_meeting_start`]. `check` must find the meeting as
/// that edit left it.
pub fn restore_meeting_start(
    lib: &Library,
    data_dir: &Path,
    id: &MeetingId,
    start: &MeetingStart,
    check: impl FnOnce() -> Result<()>,
) -> Result<MeetingStart> {
    write_meeting_start(lib, data_dir, id, check, |meeting, _| {
        meeting.started_at = start.at.0;
        meeting.started_at_known = start.known;
        if let Some(recording) = &mut meeting.recording {
            recording.retention_override = start.choice;
        }
        for (generated, stale) in meeting.generated_mut().zip(&start.stale) {
            generated.set_stale(*stale);
        }
        MeetingStart::from(&*meeting)
    })
}

fn write_meeting_start<T>(
    lib: &Library,
    data_dir: &Path,
    id: &MeetingId,
    check: impl FnOnce() -> Result<()>,
    edit: impl FnOnce(&mut Meeting, &Config) -> T,
) -> Result<T> {
    super::with_index_checked(lib, check, |tx, index| {
        let mut meeting = tx.library().load_meeting(id)?;
        if meeting.source != Source::Import {
            return Err(Error::InvalidInput(
                "only an imported meeting's date can be changed".into(),
            ));
        }
        Config::with_current(data_dir, |config| {
            let out = edit(&mut meeting, config);
            let due = delete_after(&meeting, config);
            if let Some(recording) = &mut meeting.recording {
                recording.delete_after = due;
            }
            save_and_index(tx, index, &mut meeting)?;
            Ok(out)
        })
    })
}

/// A text and source fence that can travel in argv without carrying the note.
pub fn review_note_revision(note: &ReviewNote) -> String {
    let mut hash = Sha256::new();
    hash.update(format!("{:?}\0", note.source));
    hash.update(&note.text);
    crate::schema::hex(&hash.finalize())
}

/// Dismisses only the note shown at this one-based position.
pub fn dismiss_review_note(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &MeetingId,
    position: usize,
    expected: &str,
) -> Result<()> {
    let mut meeting = tx.load_meeting(id)?;
    let i = position
        .checked_sub(1)
        .filter(|&i| {
            meeting
                .review_notes
                .get(i)
                .is_some_and(|n| review_note_revision(n) == expected)
        })
        .ok_or_else(|| Error::Service {
            code: "review_note_changed",
            message: "The review note changed. Reload and try again.".into(),
        })?;
    if meeting.review_notes[i].source == ReviewSource::SpeakerIdentity {
        return Err(Error::Service {
            code: "speaker_identity_note",
            message: "Name this voice or dismiss it from review (Can't tell, speakers dismiss, or dismiss_speaker_review).".into(),
        });
    }
    meeting.review_notes.remove(i);
    save_and_index(tx, index, &mut meeting)
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ActionEdit {
    pub owner: Option<PersonId>,
    #[serde(default)]
    pub clear_owner: bool,
    pub due: Option<NaiveDate>,
    #[serde(default)]
    pub clear_due: bool,
    /// Outer None is an unconditional edit. Some(None) expects no deadline.
    #[serde(skip)]
    pub expected_due: Option<Option<NaiveDate>>,
    #[serde(skip)]
    pub expected_owner: Option<ActionOwnerExpectation>,
}

/// A picker's stored owner and the person it resolved to when opened.
#[derive(Clone, Debug, PartialEq)]
pub struct ActionOwnerExpectation {
    owner: ActionOwner,
    person: Option<PersonId>,
}

impl ActionOwnerExpectation {
    pub fn capture(meeting: &Meeting, action: &Action) -> Self {
        let person = if let Some(speaker) = action.owner_speaker {
            meeting
                .speaker(super::effective_speaker(meeting, speaker))
                .and_then(|speaker| speaker.named_person())
        } else {
            action
                .owner_name
                .as_deref()
                .map(str::trim)
                .filter(|name| crate::render::is_line_label(name))
                .and_then(|name| meeting.enrichment.as_ref()?.line_people.get(name))
        };
        Self {
            owner: ActionOwner {
                speaker: action.owner_speaker,
                name: action.owner_name.clone(),
            },
            person: person.cloned(),
        }
    }
}

/// Changes the fields explicitly present in the request. A cleared field is
/// also an explicit correction and carries forward through regeneration.
pub fn edit_action(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &MeetingId,
    action_id: &str,
    edit: ActionEdit,
) -> Result<Action> {
    if (edit.clear_owner && edit.owner.is_some()) || (edit.clear_due && edit.due.is_some()) {
        return Err(Error::InvalidInput(
            "Choose either a new value or clear the field".into(),
        ));
    }
    if let Some(owner) = &edit.owner {
        tx.library().load_person(owner)?;
    }
    let mut meeting = tx.load_meeting(id)?;
    let (enrichment, i) = super::find_action(&mut meeting, action_id)?;
    let mut action = enrichment.actions[i].clone();
    if (edit.due.is_some() || edit.clear_due)
        && edit
            .expected_due
            .is_some_and(|expected| expected != action.due)
    {
        return Err(Error::Service {
            code: "action_due_changed",
            message: "The due date changed. Reopen the editor to see the current date.".into(),
        });
    }
    let change_owner = edit.owner.is_some() || edit.clear_owner;
    let owner = change_owner.then(|| ActionOwnerExpectation::capture(&meeting, &action));
    if change_owner && edit.expected_owner.is_some() && edit.expected_owner != owner {
        return Err(Error::Service {
            code: "action_owner_changed",
            message: "The owner changed. Reopen the editor to see the current owner.".into(),
        });
    }
    let enrichment = meeting.enrichment.as_mut().expect("action was found");
    if let Some(owner) = owner {
        action.original_owner.get_or_insert(owner.owner);
        action.owner_speaker = None;
        action.owner_name = edit
            .owner
            .as_ref()
            .map(|p| person_label(&mut enrichment.line_people, p));
    }
    if edit.due.is_some() || edit.clear_due {
        action.due = edit.due;
        action.due_user_set = true;
    }
    if action != enrichment.actions[i] {
        enrichment.actions[i] = action.clone();
        super::save_action_and_index(tx, index, &mut meeting)?;
    }
    Ok(action)
}

/// Largest Saved Notes body, in bytes.
pub const NOTES_BODY_MAX_BYTES: usize = 256 * 1024;

/// The error code of a request made for Saved Notes that changed since.
pub const NOTES_CHANGED: &str = "notes_changed";

/// A fence for Saved Notes that can travel in argv without carrying the text:
/// the SHA-256 of the current body (of the empty string when unset).
pub fn notes_body_revision(meeting: &Meeting) -> String {
    let mut hash = Sha256::new();
    hash.update(meeting.notes_body.as_deref().unwrap_or("").as_bytes());
    crate::schema::hex(&hash.finalize())
}

/// Validates and normalises a Saved Notes body: line endings become `\n`,
/// surrounding whitespace is trimmed, and an empty result is `None`. Control
/// characters other than newline and tab, and bodies over
/// [`NOTES_BODY_MAX_BYTES`], are refused.
pub fn normalize_notes_body(text: &str) -> Result<Option<String>> {
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(Error::InvalidInput(
            "notes cannot contain control characters other than newlines and tabs".into(),
        ));
    }
    let body = text.replace("\r\n", "\n").replace('\r', "\n");
    let body = body.trim();
    if body.len() > NOTES_BODY_MAX_BYTES {
        return Err(Error::InvalidInput(format!(
            "notes have at most {} KB",
            NOTES_BODY_MAX_BYTES / 1024
        )));
    }
    Ok((!body.is_empty()).then(|| body.to_owned()))
}

/// Sets or clears (`None`, or text that is only whitespace) the meeting's
/// Saved Notes. These stay local: nothing here touches the transcript
/// revision, enrichment staleness or any provider input. `expected` is the
/// [`notes_body_revision`] the caller read; a different current body is
/// `notes_changed`. Returns the meeting afterwards.
pub fn set_meeting_notes(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &MeetingId,
    body: Option<&str>,
    expected: Option<&str>,
) -> Result<Meeting> {
    let body = body.map(normalize_notes_body).transpose()?.flatten();
    let mut meeting = tx.load_meeting(id)?;
    if expected.is_some_and(|expected| expected != notes_body_revision(&meeting)) {
        return Err(Error::Service {
            code: NOTES_CHANGED,
            message: "The notes changed. Reload and try again.".into(),
        });
    }
    if meeting.notes_body != body {
        meeting.notes_body = body;
        save_and_index(tx, index, &mut meeting)?;
    } else if !tx.meeting_markdown_is_current(&meeting)? {
        tx.save_meeting(&meeting)?;
        index.upsert_meeting(tx, &meeting)?;
    }
    Ok(meeting)
}

#[cfg(test)]
mod tests {
    use chrono::TimeDelta;
    use serde_json::json;

    use super::*;
    use crate::config::Retention;
    use crate::index::SearchQuery;
    use crate::schema::now;

    fn at(s: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(s).unwrap()
    }

    /// An import dated today by its file, with a summary and the user's words.
    fn imported(lib: &Library, source: Source) -> Meeting {
        let mut meeting = Meeting::new(MeetingId::random(), source, now());
        meeting.set_user_title(Some("Synthetic title".into()));
        meeting.notes_body = Some("My words".into());
        meeting.recording = serde_json::from_value(json!({
            "state": "available", "handling": "copy", "path": "recording.wav",
            "sha256": "0".repeat(64), "bytes": 1,
        }))
        .unwrap();
        meeting.enrichment =
            serde_json::from_value(json!({"provider": "fake", "created_at": now()})).unwrap();
        super::super::with_index(lib, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            save_and_index(tx, index, &mut meeting)
        })
        .unwrap();
        lib.load_meeting(&meeting.id).unwrap()
    }

    #[test]
    fn a_changed_start_keeps_the_words_and_the_recording_and_can_be_undone() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let mut config = Config::default();
        config.retention = Retention::DeleteAfterDays { days: 30 };
        config.save(dir.path()).unwrap();
        let before = imported(&lib, Source::Import);
        let folder = lib.meeting_dir(&before.id).unwrap();
        let start = at("2026-01-10T09:30:00-03:00");
        let set = |start| set_meeting_start(&lib, dir.path(), &before.id, start, || Ok(()));

        assert!(set(start).unwrap().recording_kept);
        let changed = lib.load_meeting(&before.id).unwrap();
        assert_eq!(changed.known_start(), Some(start));
        assert_eq!(changed.title, before.title);
        assert_eq!(changed.notes_body, before.notes_body);
        assert_eq!(lib.meeting_dir(&before.id).unwrap(), folder);
        assert!(changed.enrichment.as_ref().unwrap().stale);
        let recording = changed.recording.as_ref().unwrap();
        assert_eq!(recording.retention_override, Some(RetentionOverride::Keep));
        assert_eq!(recording.delete_after, None);
        let index = Index::open(lib.root()).unwrap();
        let hits = index.search_meetings(&SearchQuery::default()).unwrap();
        assert_eq!(hits[0].started_at, start);

        // Undo gives back the date, the retention rule and the fresh summary.
        let undo = MeetingStart::from(&before);
        restore_meeting_start(&lib, dir.path(), &before.id, &undo, || Ok(())).unwrap();
        let undone = lib.load_meeting(&before.id).unwrap();
        assert_eq!(MeetingStart::from(&undone), undo);
        assert_eq!(undone.known_start(), None);
        let due = undone.recording.unwrap().delete_after;
        assert_eq!(due, Some(before.started_at + TimeDelta::days(30)));

        // A date that leaves time follows the rule.
        assert!(!set(now() - TimeDelta::days(1)).unwrap().recording_kept);
    }

    #[test]
    fn a_recordings_own_start_cannot_be_changed() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let recorded = imported(&lib, Source::Recording);
        let error = set_meeting_start(&lib, dir.path(), &recorded.id, now(), || Ok(()));
        assert_eq!(error.unwrap_err().code(), "invalid_input");
        assert_eq!(lib.load_meeting(&recorded.id).unwrap(), recorded);
    }
}
