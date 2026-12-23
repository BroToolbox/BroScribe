//! Fenced edits to the saved meeting and its generated actions.

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{attribution::person_label, save_and_index};
use crate::index::Index;
use crate::schema::{Action, ActionOwner, Meeting, ReviewNote, ReviewSource};
use crate::{Error, MeetingId, PersonId, Result, WriteTx};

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
