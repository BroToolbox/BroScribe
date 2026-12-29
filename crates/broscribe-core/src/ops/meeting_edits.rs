//! Fenced edits to the saved meeting and its generated actions.

use std::path::Path;

use chrono::{DateTime, FixedOffset, NaiveDate};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{attribution::person_label, save_and_index};
use crate::config::Config;
use crate::index::Index;
use crate::retention::{delete_after, legacy_storage_status};
use crate::schema::{
    Action, ActionOwner, Bookmark, Meeting, RetentionOverride, ReviewNote, ReviewSource, Source,
};
use crate::{Error, MeetingId, PersonId, Result, WriteTx};

/// What [`set_meeting_start`] saved.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StartOutcome {
    pub meeting_id: MeetingId,
    pub started_at: DateTime<FixedOffset>,
    /// When `delete_after_days` will delete the recording, counted from the
    /// new date.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete_after: Option<DateTime<FixedOffset>>,
    /// The new date made the recording due for deletion, so it is kept.
    pub recording_kept: bool,
    /// Problems with follow-up work after the date was saved.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub followup_warnings: Vec<&'static str>,
}

/// A start to set: a corrected date, or the one Undo goes back to. It holds
/// no retention choice: an edit of the date can set Keep, never clear it.
#[derive(Clone, Debug, PartialEq)]
pub struct MeetingStart {
    // Dates compare as instants; another offset can make it another day.
    at: (DateTime<FixedOffset>, FixedOffset),
    known: bool,
    /// Which generated results were out of date; `None` for a new date.
    stale: Option<Vec<bool>>,
}

impl From<DateTime<FixedOffset>> for MeetingStart {
    fn from(at: DateTime<FixedOffset>) -> Self {
        Self {
            at: (at, *at.offset()),
            known: true,
            stale: None,
        }
    }
}

impl From<&Meeting> for MeetingStart {
    fn from(meeting: &Meeting) -> Self {
        Self {
            known: meeting.started_at_known,
            stale: Some(meeting.generated().map(|g| g.marked_stale()).collect()),
            ..meeting.started_at.into()
        }
    }
}

/// Corrects when an imported meeting started, and undoes or redoes that. The
/// transcript, the names, the notes and the folder stay; summaries and
/// template results, written for the earlier date, become out of date.
///
/// `delete_after_days` counts from the start. A recording that this write
/// alone makes due, under the policy of this moment, is kept, and stays kept
/// until the user takes Keep back. Audio from before the update, which that
/// rule never deletes, gets no deadline and no Keep.
pub fn set_meeting_start(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    data_dir: &Path,
    id: &MeetingId,
    start: &MeetingStart,
) -> Result<StartOutcome> {
    let mut meeting = tx.library().load_meeting(id)?;
    if meeting.source != Source::Import {
        return Err(Error::InvalidInput(
            "only an imported meeting's date can be changed".into(),
        ));
    }
    let folder = tx.meeting_dir(id)?;
    let legacy = legacy_storage_status(tx.library(), &folder, &meeting).is_some();
    Config::with_current(data_dir, |config| {
        let now = crate::schema::now();
        let deadline = |m: &Meeting| delete_after(m, config).filter(|_| !legacy);
        let due = |m: &Meeting| {
            let choice = m.recording.as_ref().and_then(|r| r.retention_override);
            choice.is_none() && deadline(m).is_some_and(|at| at <= now)
        };
        let was_due = due(&meeting);
        let before = meeting.known_start_and_offset();
        meeting.started_at = start.at.0;
        meeting.started_at_known = start.known;
        if let Some(stale) = &start.stale {
            for (generated, stale) in meeting.generated_mut().zip(stale) {
                generated.set_stale(*stale);
            }
        } else if meeting.known_start_and_offset() != before {
            meeting.set_generated_stale();
        }
        let recording_kept = !was_due && due(&meeting);
        if recording_kept && let Some(recording) = &mut meeting.recording {
            recording.retention_override = Some(RetentionOverride::Keep);
        }
        let delete_after = deadline(&meeting);
        if let Some(recording) = &mut meeting.recording {
            recording.delete_after = delete_after;
        }
        let followup_warnings = super::publish_and_index(tx, index, &mut meeting)?;
        Ok(StartOutcome {
            meeting_id: id.clone(),
            started_at: meeting.started_at,
            delete_after,
            recording_kept,
            followup_warnings,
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

/// Zero without its sign, and any other time as it is.
fn positive_zero(at_s: f64) -> f64 {
    if at_s == 0.0 { 0.0 } else { at_s }
}

/// This time saved in `meeting.json` and read again: its last bit can move.
fn json_roundtrip(at_s: f64) -> f64 {
    let text = serde_json::to_string(&at_s).unwrap_or_default();
    serde_json::from_str(&text).unwrap_or(at_s)
}

/// The time to save for a new bookmark, one that the file gives back as it is.
/// One trip settles it, but some below a microsecond need a few steps more.
pub(super) fn stable_time(at_s: f64) -> f64 {
    let mut at_s = json_roundtrip(positive_zero(at_s));
    while at_s > 0.0 && json_roundtrip(at_s) != at_s {
        at_s = at_s.next_down();
    }
    at_s
}

/// A bookmark with a typed label, saved on one line and only when it has words.
pub fn bookmark(at_s: f64, label: Option<&str>) -> Bookmark {
    let words = label.unwrap_or_default();
    let words = words.split(|c: char| c.is_whitespace() || c.is_control());
    let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
    let label = (!words.is_empty()).then(|| words.join(" "));
    let at_s = positive_zero(at_s);
    Bookmark { at_s, label }
}

/// The bookmark with this typed label at exactly this time, else the only one
/// in the same millisecond, which is what `meeting timeline` prints.
fn find_bookmark(marks: &[Bookmark], mark: &Bookmark) -> Option<usize> {
    let ms = |at_s: f64| (at_s * 1000.0).round();
    let mut near = (0..marks.len()).filter(|&i| {
        mark.at_s >= 0.0
            && ms(marks[i].at_s) == ms(mark.at_s)
            && bookmark(0.0, marks[i].label.as_deref()).label == mark.label
    });
    let exact = near.clone().find(|&i| marks[i].at_s == mark.at_s);
    exact.or(near.next().filter(|_| near.next().is_none()))
}

/// Adds this bookmark to a finished meeting or, with `remove`, takes it away.
/// Until the meeting is finished, the recording journal is the only source.
/// Results stay current: the next one reads the bookmarks as they are.
/// Returns the bookmark, how many there are like it, itself included, and
/// what failed after the save. Undo is the opposite call with that number as
/// `copies`: it takes this very bookmark, and only while the number is right.
pub fn edit_bookmark(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &MeetingId,
    mark: &Bookmark,
    remove: bool,
    copies: Option<usize>,
) -> Result<(Bookmark, usize, Vec<&'static str>)> {
    let changed = || Error::Service {
        code: "bookmark_changed",
        message: "There is no such bookmark, or there is more than one.".into(),
    };
    let mut meeting = match super::processed_meeting(tx, id, "changing its bookmarks") {
        Err(Error::NotFound(_)) if copies.is_some() => return Err(changed()),
        meeting => meeting?,
    };
    let marks = &mut meeting.bookmarks;
    let found = match copies {
        None if remove => Some(find_bookmark(marks, mark).ok_or_else(changed)?),
        _ => None,
    };
    let mut mark = found.map_or(mark, |at| &marks[at]).clone();
    mark.at_s = match copies {
        None if !remove => stable_time(mark.at_s),
        _ => positive_zero(mark.at_s),
    };
    let same = |b: &Bookmark| b.at_s == mark.at_s && b.label == mark.label;
    let like = marks.iter().filter(|b| same(b)).count() + usize::from(!remove);
    // Another tool can save a time that moves: Undo cannot tell which it was.
    let moves = || json_roundtrip(mark.at_s) != mark.at_s;
    if copies.is_some_and(|copies| copies != like || moves()) {
        return Err(changed());
    }
    if remove {
        let at = found.or_else(|| marks.iter().position(same));
        marks.remove(at.ok_or_else(changed)?);
    } else {
        let ends = meeting.segments.iter().map(|s| s.end);
        if !(0.0..=ends.fold(meeting.duration_s, f64::max)).contains(&mark.at_s) {
            return Err(Error::InvalidInput(
                "The bookmark must be within the recording.".into(),
            ));
        }
        let at = marks.partition_point(|b| b.at_s <= mark.at_s);
        marks.insert(at, mark.clone());
    }
    let warnings = super::publish_and_index(tx, index, &mut meeting)?;
    Ok((mark, like, warnings))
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

/// Preserve unsaved edits. Validate with `normalize_notes_body` before
/// handing off or saving. A local recording has no other copy to recover.
pub fn append_note_draft(current: &str, words: &str) -> String {
    let separator = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    format!("{current}{separator}{}", words.trim())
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
    } else if Index::pending_review_meetings(tx.root())?.contains(id) {
        // An interrupted save left the files right and the index behind.
        Index::repair_meeting(tx, &meeting, &tx.meeting_dir(id)?)?;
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
    use crate::Library;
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
            let folder = tx.create_meeting_dir(&meeting)?;
            std::fs::write(folder.join("recording.wav"), b"x").unwrap();
            save_and_index(tx, index, &mut meeting)
        })
        .unwrap();
        lib.load_meeting(&meeting.id).unwrap()
    }

    fn set(lib: &Library, id: &MeetingId, start: impl Into<MeetingStart>) -> Result<StartOutcome> {
        let data_dir = lib.root().parent().unwrap();
        super::super::with_index(lib, |tx, index| {
            set_meeting_start(tx, index, data_dir, id, &start.into())
        })
    }

    fn policy(lib: &Library, retention: Retention) {
        let data_dir = lib.root().parent().unwrap();
        let mut config = Config::load(data_dir).unwrap();
        config.retention = retention;
        config.save(data_dir).unwrap();
    }

    fn choice(meeting: &Meeting) -> Option<RetentionOverride> {
        meeting.recording.as_ref().unwrap().retention_override
    }

    #[test]
    fn a_changed_start_keeps_the_words_and_the_recording_and_can_be_undone() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        policy(&lib, Retention::DeleteAfterDays { days: 30 });
        let before = imported(&lib, Source::Import);
        let folder = lib.meeting_dir(&before.id).unwrap();
        let start = at("2026-01-10T09:30:00-03:00");

        assert!(set(&lib, &before.id, start).unwrap().recording_kept);
        let changed = lib.load_meeting(&before.id).unwrap();
        assert_eq!(changed.known_start(), Some(start));
        assert_eq!(changed.title, before.title);
        assert_eq!(changed.notes_body, before.notes_body);
        assert_eq!(lib.meeting_dir(&before.id).unwrap(), folder);
        assert!(changed.enrichment.as_ref().unwrap().stale);
        assert_eq!(choice(&changed), Some(RetentionOverride::Keep));
        assert_eq!(changed.recording.unwrap().delete_after, None);
        let index = Index::open(lib.root()).unwrap();
        let hits = index.search_meetings(&SearchQuery::default()).unwrap();
        assert_eq!(hits[0].started_at, start);

        // Undo gives back the date and the fresh summary; Keep stays.
        let undo = MeetingStart::from(&before);
        set(&lib, &before.id, undo.clone()).unwrap();
        let undone = lib.load_meeting(&before.id).unwrap();
        assert_eq!(MeetingStart::from(&undone), undo);
        assert_eq!(undone.known_start(), None);
        assert_eq!(choice(&undone), Some(RetentionOverride::Keep));
    }

    #[test]
    fn no_replay_of_a_date_makes_a_recording_due() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let days = |days| policy(&lib, Retention::DeleteAfterDays { days });
        let ago = |days| now() - TimeDelta::days(days);
        // What the history keeps: the meeting's start as it is now.
        let now_at = |id: &MeetingId| MeetingStart::from(&lib.load_meeting(id).unwrap());

        // Undo, after the rule got shorter than the age of the first date.
        days(30);
        let first = imported(&lib, Source::Import).id;
        set(&lib, &first, ago(10)).unwrap();
        let undo = now_at(&first);
        set(&lib, &first, ago(5)).unwrap();
        days(7);
        assert!(set(&lib, &first, undo).unwrap().recording_kept);

        // Redo, after a rule came that did not count when the date was set.
        policy(&lib, Retention::KeepForever);
        let second = imported(&lib, Source::Import).id;
        let undo = now_at(&second);
        assert!(!set(&lib, &second, ago(60)).unwrap().recording_kept);
        let redo = now_at(&second);
        set(&lib, &second, undo).unwrap();
        days(30);
        assert!(set(&lib, &second, redo).unwrap().recording_kept);

        // A date that leaves time follows the rule.
        let third = imported(&lib, Source::Import).id;
        let start = now() - TimeDelta::days(1);
        let outcome = set(&lib, &third, start).unwrap();
        assert_eq!(outcome.delete_after, Some(start + TimeDelta::days(30)));
        assert!(!outcome.recording_kept);
        assert_eq!(choice(&lib.load_meeting(&third).unwrap()), None);
    }

    #[test]
    fn a_date_promises_nothing_about_audio_that_storage_never_deletes() {
        use crate::ledger::{Kind, Owner, Store};
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        policy(&lib, Retention::DeleteAfterDays { days: 30 });
        for legacy in [true, false] {
            let id = imported(&lib, Source::Import).id;
            let store = Store::library(lib.root());
            let owner = Owner::Meeting(id.clone());
            let audio = lib.meeting_dir(&id).unwrap().join("recording.wav");
            store.record(&owner, &audio, Kind::Recording).unwrap();
            let mut ledger = store.read(&owner).unwrap().unwrap();
            for entry in &mut ledger.entries {
                entry.legacy = Some(legacy);
            }
            store.write(&ledger).unwrap();
            // Before and after the day the rule would delete it.
            for (days, kept) in [(29, false), (31, true)] {
                let start = now() - TimeDelta::days(days);
                let outcome = set(&lib, &id, start).unwrap();
                let deadline = (!legacy && !kept).then(|| start + TimeDelta::days(30));
                assert_eq!(outcome.delete_after, deadline, "{legacy} {days}");
                assert_eq!(outcome.recording_kept, !legacy && kept);
                let saved = lib.load_meeting(&id).unwrap();
                assert_eq!(choice(&saved).is_some(), !legacy && kept);
                assert_eq!(saved.recording.unwrap().delete_after, deadline);
            }
        }
    }

    #[test]
    fn undoing_a_date_leaves_a_keep_someone_else_chose() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        policy(&lib, Retention::DeleteAfterDays { days: 30 });
        let before = imported(&lib, Source::Import);
        set(&lib, &before.id, now() - TimeDelta::days(2)).unwrap();
        super::super::set_recording_keep(&lib, dir.path(), &before.id, true, None).unwrap();
        set(&lib, &before.id, MeetingStart::from(&before)).unwrap();
        let undone = lib.load_meeting(&before.id).unwrap();
        assert_eq!(choice(&undone), Some(RetentionOverride::Keep));
    }

    #[test]
    fn a_saved_date_counts_when_its_markdown_fails() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let id = imported(&lib, Source::Import).id;
        let start = at("2026-01-10T09:30:00-03:00");
        crate::library::FAIL_AFTER_MEETING_JSON.set(true);
        let outcome = set(&lib, &id, start).unwrap();
        assert_eq!(outcome.followup_warnings, ["meeting_save_incomplete"]);
        assert_eq!(lib.load_meeting(&id).unwrap().known_start(), Some(start));
    }

    #[test]
    fn a_recordings_own_start_cannot_be_changed() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let recorded = imported(&lib, Source::Recording);
        let error = set(&lib, &recorded.id, now()).unwrap_err();
        assert_eq!(error.code(), "invalid_input");
        assert_eq!(lib.load_meeting(&recorded.id).unwrap(), recorded);
    }
}
