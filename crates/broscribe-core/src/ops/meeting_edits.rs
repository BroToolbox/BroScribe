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
        save_and_index(tx, index, &mut meeting)?;
    }
    Ok(action)
}
