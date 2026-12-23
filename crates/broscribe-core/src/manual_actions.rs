//! Hand-written actions survive summary regeneration and may stand alone.
//! Only the library writer replaces actions.json. Its owners are stored as
//! selected, so undoing a profile merge restores the original assignments.

use std::collections::{BTreeSet, HashMap};

use chrono::{DateTime, FixedOffset, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::index::{ActionItem, ActionSource, Index, IndexItem};
use crate::schema::{self, ActionStatus, Meeting, ProcessingStatus, Segment};
use crate::{Error, Library, MeetingId, PersonId, Result, WriteTx, fsutil, lifecycle, ops, paths};

const VERSION: u32 = 1;
/// The most characters an action's text has.
pub const MAX_TEXT: usize = 4096;

/// Summary IDs are local to a meeting. Manual IDs are library-wide, even when linked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionKey {
    Summary {
        meeting_id: MeetingId,
        action_id: String,
    },
    Manual {
        action_id: String,
    },
}

impl ActionKey {
    pub fn new(meeting_id: Option<MeetingId>, action_id: String) -> Result<Self> {
        match (meeting_id, action_id.starts_with("ma-")) {
            (Some(meeting_id), false) => Ok(Self::Summary {
                meeting_id,
                action_id,
            }),
            (None, true) => Ok(Self::Manual { action_id }),
            _ => Err(Error::InvalidInput(
                "Use a meeting and summary action ID, or a manual action ID alone.".into(),
            )),
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File<T> {
    schema_version: u32,
    items: T,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualAction {
    pub id: String,
    pub text: String,
    pub owner_person_id: Option<PersonId>,
    pub due: Option<NaiveDate>,
    pub meeting_id: Option<MeetingId>,
    /// The second of the meeting its transcript line starts at. Not written
    /// without one: a build from before this field refuses the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_s: Option<f64>,
    pub status: ActionStatus,
    pub created_at: DateTime<FixedOffset>,
    pub updated_at: DateTime<FixedOffset>,
    pub status_updated_at: Option<DateTime<FixedOffset>>,
}

impl ManualAction {
    pub fn revision(&self) -> String {
        schema::sha256_hex(&serde_json::to_vec(self).expect("serializable action"))
    }

    /// Another meeting, or none, no longer holds the line.
    pub(crate) fn link(&mut self, meeting: Option<MeetingId>) {
        if self.meeting_id != meeting {
            self.meeting_id = meeting;
            self.at_s = None;
        }
    }

    pub(crate) fn touch(&mut self) {
        self.updated_at = schema::now();
    }

    pub(crate) fn resolved(&self, lib: &Library) -> Result<Self> {
        let mut item = self.clone();
        if let Some(id) = &self.owner_person_id {
            item.owner_person_id = ops::resolve_merged_person_id(lib, id)?;
        }
        Ok(item)
    }

    fn check(&self, lib: &Library, expected: Option<&str>) -> Result<Self> {
        if lifecycle::manual_action_deletion_pending(lib, &self.id)? {
            return Err(Error::Service {
                code: "deletion_pending",
                message: "Finish deleting the meeting before changing this action.".into(),
            });
        }
        if let Some(id) = &self.meeting_id {
            check_deletion(lib, id)?;
        }
        let current = self.resolved(lib)?;
        if expected.is_some_and(|v| v != current.revision()) {
            return Err(Error::Service {
                code: "action_changed",
                message: "This action changed. Read it again before continuing.".into(),
            });
        }
        Ok(current)
    }
}

fn check_deletion(lib: &Library, id: &MeetingId) -> Result<()> {
    if lifecycle::deletion_pending(lib, id)? {
        return Err(Error::Service {
            code: "deletion_pending",
            message: "This meeting is being deleted.".into(),
        });
    }
    Ok(())
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Create {
    pub text: String,
    pub owner: Option<PersonId>,
    pub due: Option<NaiveDate>,
    pub meeting_id: Option<MeetingId>,
    /// The start of the transcript line it comes from, in seconds.
    pub at_s: Option<f64>,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Edit {
    pub text: Option<String>,
    pub owner: Option<PersonId>,
    pub clear_owner: bool,
    pub due: Option<NaiveDate>,
    pub clear_due: bool,
    pub meeting_id: Option<MeetingId>,
    pub clear_meeting: bool,
    pub expected: Option<String>,
}

fn text(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > MAX_TEXT
        || value.chars().any(crate::names::is_name_control)
    {
        return Err(Error::InvalidInput(
            "Enter a single line of action text, up to 4096 characters.".into(),
        ));
    }
    Ok(value)
}

/// Whole milliseconds, which a file gives back unchanged. The last digit of
/// a longer number can differ after a read, and with it the revision.
fn millis(seconds: f64) -> f64 {
    (seconds * 1000.).round() / 1000.
}

/// The transcript lines that start at `at`; one with its text removed is not
/// shown. Two speakers can start together, and only the time is saved, so more
/// than one names none of them.
pub fn lines_from(meeting: &Meeting, at: f64) -> impl Iterator<Item = &Segment> {
    let lines = meeting.segments.iter();
    lines.filter(move |line| millis(line.start) == millis(at) && !line.text.trim().is_empty())
}

/// Adds the times of manual actions, which the index does not hold, to a
/// list. Without a readable file they stay unknown.
pub fn add_times(lib: &Library, items: &mut [ActionItem]) {
    if items.iter().all(|item| item.source != ActionSource::Manual) {
        return;
    }
    let saved = load(lib).unwrap_or_default().into_iter();
    let times: HashMap<_, _> = saved.map(|action| (action.id, action.at_s)).collect();
    for item in items {
        if item.source == ActionSource::Manual {
            item.at_s = times.get(&item.action_id).copied().flatten();
        }
    }
}

fn check_links(lib: &Library, owner: Option<&PersonId>, meeting: Option<&MeetingId>) -> Result<()> {
    if let Some(owner) = owner {
        lib.load_person(owner)?;
        if ops::pending_person_merge(lib)?.is_some_and(|p| &p.source == owner)
            || crate::cleanup::pending_entry(
                lib.root(),
                &crate::cleanup::Target::Person(owner.clone()),
            )?
            .is_some()
        {
            return Err(Error::InvalidInput(
                "Finish the pending profile change before assigning this action.".into(),
            ));
        }
    }
    if let Some(id) = meeting {
        check_deletion(lib, id)?;
        if lib.load_meeting(id)?.processing.status == ProcessingStatus::Provisional {
            return Err(Error::InvalidInput(
                "Wait for the meeting to finish processing.".into(),
            ));
        }
    }
    Ok(())
}

pub(crate) fn before_owner_change(tx: &WriteTx<'_>) -> Result<bool> {
    let items = load(tx.library());
    if let Ok(items) = &items
        && items.iter().all(|item| item.owner_person_id.is_none())
    {
        return Ok(false);
    }
    // A profile may be restored by Undo. Check stored IDs, even if they
    // currently resolve to no owner. Leave a damaged file pending for repair.
    tx.index_changed(IndexItem::ManualActions)?;
    Ok(items.is_ok())
}

/// A failed refresh must not strand completed cleanup or cost a merge
/// its Undo receipt. The durable mark stays until a refresh succeeds.
pub(crate) fn after_owner_change(tx: &WriteTx<'_>, index: &mut Index) {
    if let Err(error) = index.refresh_manual_actions(tx) {
        tracing::warn!(code = error.code(), "manual actions need index repair");
    }
}

pub fn load(lib: &Library) -> Result<Vec<ManualAction>> {
    let path = lib.root().join(paths::ACTIONS_JSON);
    let file: File<Vec<ManualAction>> = match fsutil::read_json(&path) {
        Ok(file) => file,
        Err(Error::NotFound(_)) if !path.is_symlink() => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    if file.schema_version != VERSION {
        return Err(Error::Schema("Unsupported actions.json version.".into()));
    }
    let mut ids = BTreeSet::new();
    for item in &file.items {
        if !item
            .id
            .strip_prefix("ma-")
            .is_some_and(|id| id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit()))
            || !ids.insert(&item.id)
            || text(&item.text).is_err()
        {
            return Err(Error::Schema(
                "Invalid or duplicate manual action in actions.json.".into(),
            ));
        }
    }
    Ok(file.items)
}

pub(crate) fn save(tx: &WriteTx<'_>, items: &[ManualAction]) -> Result<()> {
    let path = tx.root().join(paths::ACTIONS_JSON);
    let bytes = fsutil::json_bytes(
        &path,
        &File {
            schema_version: VERSION,
            items,
        },
    )?;
    tx.index_changed(IndexItem::ManualActions)?;
    let mut published = false;
    match fsutil::write_atomic_tracked_with_mode(&path, &bytes, Some(0o600), &mut published) {
        Err(_) if published => Err(ops::action_sync_uncertain()),
        result => result,
    }
}

fn resolve_items(lib: &Library, items: &[ManualAction]) -> Result<Vec<ManualAction>> {
    let mut owner_cache: HashMap<PersonId, Option<PersonId>> = HashMap::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let mut resolved = item.clone();
        if let Some(id) = &item.owner_person_id {
            if let Some(cached) = owner_cache.get(id) {
                resolved.owner_person_id = cached.clone();
            } else {
                let target = ops::resolve_merged_person_id(lib, id)?;
                owner_cache.insert(id.clone(), target.clone());
                resolved.owner_person_id = target;
            }
        }
        out.push(resolved);
    }
    Ok(out)
}

pub(crate) fn load_resolved(lib: &Library) -> Result<Vec<ManualAction>> {
    let items = load(lib)?;
    resolve_items(lib, &items)
}

fn publish(tx: &WriteTx<'_>, index: &mut Index, items: &[ManualAction]) -> Result<()> {
    // Resolve every owner before replacing the file (memoized per distinct
    // owner ID). A bad redirect must never turn an apparently failed create
    // into a duplicate on retry.
    let rows = resolve_items(tx.library(), items)?;
    save(tx, items)?;
    index
        .replace_manual_actions(&rows)
        .map_err(ops::action_saved_index_pending)?;
    tx.index_synced(&IndexItem::ManualActions);
    Ok(())
}

fn position(items: &[ManualAction], id: &str) -> Result<usize> {
    items
        .iter()
        .position(|a| a.id == id)
        .ok_or_else(|| Error::NotFound("manual action".into()))
}

pub fn get(lib: &Library, id: &str) -> Result<ManualAction> {
    let items = load(lib)?;
    items[position(&items, id)?].resolved(lib)
}

pub fn create(tx: &mut WriteTx<'_>, index: &mut Index, spec: Create) -> Result<ManualAction> {
    let lib = tx.library();
    let mut items = load(lib)?;
    let value = text(&spec.text)?;
    check_links(lib, spec.owner.as_ref(), spec.meeting_id.as_ref())?;
    let at_s = spec.at_s.map(millis);
    if let Some(at) = at_s {
        let meeting = spec.meeting_id.as_ref();
        let meeting = meeting.map(|id| lib.load_meeting_without_words(id));
        let meeting = meeting.transpose()?;
        if meeting.is_none_or(|meeting| lines_from(&meeting, at).next().is_none()) {
            return Err(Error::InvalidInput(
                "Choose a meeting and the start of one of its transcript lines.".into(),
            ));
        }
    }
    let id = loop {
        let id = format!("ma-{:012x}", rand::random::<u64>() & 0xFFFF_FFFF_FFFF);
        if !items.iter().any(|a| a.id == id) {
            break id;
        }
    };
    let now = schema::now();
    let action = ManualAction {
        id,
        text: value.into(),
        owner_person_id: spec.owner,
        meeting_id: spec.meeting_id,
        at_s,
        due: spec.due,
        status: ActionStatus::Open,
        created_at: now,
        updated_at: now,
        status_updated_at: None,
    };
    items.push(action.clone());
    publish(tx, index, &items)?;
    Ok(action)
}

pub fn edit(tx: &mut WriteTx<'_>, index: &mut Index, id: &str, spec: Edit) -> Result<ManualAction> {
    if spec.text.is_none()
        && spec.owner.is_none()
        && !spec.clear_owner
        && spec.due.is_none()
        && !spec.clear_due
        && spec.meeting_id.is_none()
        && !spec.clear_meeting
    {
        return Err(Error::InvalidInput(
            "Choose an action field to change.".into(),
        ));
    }
    if (spec.owner.is_some() && spec.clear_owner)
        || (spec.due.is_some() && spec.clear_due)
        || (spec.meeting_id.is_some() && spec.clear_meeting)
    {
        return Err(Error::InvalidInput(
            "Choose either a new value or clear the field.".into(),
        ));
    }
    let lib = tx.library();
    let mut items = load(lib)?;
    let i = position(&items, id)?;
    items[i].check(lib, spec.expected.as_deref())?;
    let item = &mut items[i];
    check_links(lib, spec.owner.as_ref(), spec.meeting_id.as_ref())?;
    let before = item.clone();
    if let Some(value) = spec.text {
        item.text = text(&value)?.into();
    }
    if spec.clear_owner || spec.owner.is_some() {
        item.owner_person_id = spec.owner;
    }
    if spec.clear_due || spec.due.is_some() {
        item.due = spec.due;
    }
    if spec.clear_meeting || spec.meeting_id.is_some() {
        item.link(spec.meeting_id);
    }
    if *item != before {
        item.touch();
        publish(tx, index, &items)?;
    }
    items[i].resolved(lib)
}

pub fn set_status(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &str,
    status: ActionStatus,
    expected: Option<&str>,
) -> Result<ManualAction> {
    change_status(tx, index, id, status, expected, Some(schema::now()))
}

/// Undo restores the previous status timestamp but advances the item revision.
pub fn restore_status(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &str,
    status: ActionStatus,
    expected: &str,
    updated: Option<DateTime<FixedOffset>>,
) -> Result<ManualAction> {
    change_status(tx, index, id, status, Some(expected), updated)
}

fn change_status(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &str,
    status: ActionStatus,
    expected: Option<&str>,
    updated: Option<DateTime<FixedOffset>>,
) -> Result<ManualAction> {
    let lib = tx.library();
    let mut items = load(lib)?;
    let i = position(&items, id)?;
    items[i].check(lib, expected)?;
    let item = &mut items[i];
    if item.status != status {
        item.status = status;
        item.touch();
        item.status_updated_at = updated;
        publish(tx, index, &items)?;
    }
    items[i].resolved(lib)
}

pub fn delete(
    tx: &mut WriteTx<'_>,
    index: &mut Index,
    id: &str,
    expected: &str,
) -> Result<ManualAction> {
    let mut items = load(tx.library())?;
    let i = position(&items, id)?;
    let removed = items[i].check(tx.library(), Some(expected))?;
    items.remove(i);
    publish(tx, index, &items)?;
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::{ActionQuery, IndexDatabase};

    #[test]
    fn standalone_actions_survive_index_loss_and_reject_unreadable_or_future_files() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let item = ops::with_index(&lib, |tx, index| {
            create(
                tx,
                index,
                Create {
                    text: "Confirm the route".into(),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let path = tmp.path().join(paths::ACTIONS_JSON);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        }
        let restored = tempfile::tempdir().unwrap();
        std::fs::copy(&path, restored.path().join(paths::ACTIONS_JSON)).unwrap();
        let only = Library::open_existing(restored.path()).unwrap();
        assert_eq!(
            Index::health(only.root()).unwrap().database,
            IndexDatabase::Missing
        );
        only.write(Index::repair_pending).unwrap();
        let index = Index::open_for_actions(&only).unwrap();
        assert_eq!(index.count_meetings_without_summary().unwrap(), 0);
        assert_eq!(
            index.list_actions(&ActionQuery::default()).unwrap()[0].action_id,
            item.id
        );
        for bad in ["{", r#"{"schema_version":2,"items":[]}"#] {
            std::fs::write(&path, bad).unwrap();
            assert!(
                ops::with_index(&lib, |tx, index| create(
                    tx,
                    index,
                    Create {
                        text: "New task".into(),
                        ..Default::default()
                    }
                ))
                .is_err()
            );
            let report = lib.write(|tx| Index::rebuild(tx)).unwrap();
            assert!(report.skipped.iter().any(|skipped| skipped.path == path));
            assert!(Index::health(lib.root()).unwrap().manual_actions);
            assert!(Index::open_for_actions(&lib).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        }
    }

    #[test]
    fn post_rename_sync_failure_reports_the_visible_action_and_leaves_repair_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        fsutil::fail_next_dir_sync_for(Some(paths::ACTIONS_JSON));
        let error = ops::with_index(&lib, |tx, index| {
            create(
                tx,
                index,
                Create {
                    text: "Check invoice".into(),
                    ..Default::default()
                },
            )
        })
        .unwrap_err();
        assert_eq!(error.code(), "action_sync_uncertain");
        assert_eq!(load(&lib).unwrap().len(), 1);
        assert!(Index::health(lib.root()).unwrap().manual_actions);
        assert_eq!(
            Index::open_for_actions(&lib)
                .unwrap()
                .list_actions(&ActionQuery::default())
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn upgrade_from_14_and_repair_of_interrupted_write_are_targeted_and_fenced() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut item = ops::with_index(&lib, |tx, index| {
            create(
                tx,
                index,
                Create {
                    text: "Review quote".into(),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        rusqlite::Connection::open(Index::path(lib.root()))
            .unwrap()
            .execute_batch(
                "DROP TABLE manual_actions; DROP TABLE manual_actions_fts;
             UPDATE meta SET value='14' WHERE key='schema_version';",
            )
            .unwrap();
        let health = Index::health(lib.root()).unwrap();
        assert!(health.is_current() && health.backfill_pending() && !health.rebuild);
        let select = || {
            Index::open_for_actions(&lib)
                .unwrap()
                .list_actions(&ActionQuery::default())
                .unwrap()
        };
        assert_eq!(select()[0].revision, Some(item.revision()));
        assert!(!Index::health(lib.root()).unwrap().needs_maintenance());
        let stale = item.revision();
        item.text = "Review budget".into();
        lib.write(|tx| save(tx, std::slice::from_ref(&item)))
            .unwrap();
        let plan = Index::repair_scope(&lib).unwrap();
        assert!(plan.health.manual_actions && !plan.health.rebuild);
        item.text = "Review terms".into();
        lib.write(|tx| save(tx, std::slice::from_ref(&item)))
            .unwrap();
        assert_eq!(
            plan.check(&Index::repair_scope(&lib).unwrap())
                .unwrap_err()
                .code(),
            crate::confirmation::CHANGED_CODE
        );
        assert!(lib.write(Index::repair_pending).unwrap().manual_actions);
        assert_eq!(select()[0].text, item.text);
        // A rebuild covers changes without a separate pending action flag.
        std::fs::write(
            lib.root().join(".index/pending.json"),
            r#"{"rebuild":true}"#,
        )
        .unwrap();
        item.text = "Review contract".into();
        lib.write(|tx| save(tx, std::slice::from_ref(&item)))
            .unwrap();
        assert!(Index::open_for_actions(&lib).is_err());
        lib.write(Index::repair_pending).unwrap();
        assert_eq!(select()[0].text, item.text);
        assert_eq!(
            ops::with_index(&lib, |tx, index| delete(tx, index, &item.id, &stale))
                .unwrap_err()
                .code(),
            "action_changed"
        );
    }

    #[test]
    fn a_manual_action_page_continues_only_the_words_it_was_read_with() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        for text in ["Voice 123", "Voice 1234", "Voice 123"] {
            ops::with_index(&lib, |tx, index| {
                let text = text.into();
                create(
                    tx,
                    index,
                    Create {
                        text,
                        ..Default::default()
                    },
                )
            })
            .unwrap();
        }
        let ro = Index::open_for_actions(&lib).unwrap();
        let read = |prefix, request: &crate::index::CursorRequest| {
            let query = ActionQuery {
                text: Some("Voice 123".into()),
                prefix,
                ..Default::default()
            };
            ro.list_actions_page(&query, request)
        };
        for prefix in [false, true] {
            let first = read(prefix, &crate::index::CursorRequest::first(1)).unwrap();
            let after = crate::index::CursorRequest::after(first.next_cursor.unwrap(), 1);
            assert_eq!(read(prefix, &after).unwrap().items.len(), 1);
            let error = read(!prefix, &after).unwrap_err();
            assert_eq!(error.code(), crate::index::CURSOR_MISMATCH);
        }
    }

    #[test]
    fn a_change_writes_its_own_row_and_words_and_repairs_a_stale_row() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let a1 = ops::with_index(&lib, |tx, index| {
            create(
                tx,
                index,
                Create {
                    text: "Prepare quarterly budget".into(),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let a2 = ops::with_index(&lib, |tx, index| {
            create(
                tx,
                index,
                Create {
                    text: "Send security notes".into(),
                    ..Default::default()
                },
            )
        })
        .unwrap();

        // A status change keeps the words searchable.
        let done = ops::with_index(&lib, |tx, index| {
            set_status(tx, index, &a1.id, ActionStatus::Done, None)
        })
        .unwrap();
        assert_eq!(done.status, ActionStatus::Done);
        let found = Index::open_for_actions(&lib)
            .unwrap()
            .list_actions(&ActionQuery {
                text: Some("quarterly".into()),
                status: Some(ActionStatus::Done),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].action_id, a1.id);

        // Text edit updates both row and FTS.
        let edited = ops::with_index(&lib, |tx, index| {
            edit(
                tx,
                index,
                &a2.id,
                Edit {
                    text: Some("Publish deployment checklist".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let ro = Index::open_for_actions(&lib).unwrap();
        assert!(
            ro.list_actions(&ActionQuery {
                text: Some("security".into()),
                ..Default::default()
            })
            .unwrap()
            .is_empty()
        );
        assert_eq!(
            ro.list_actions(&ActionQuery {
                text: Some("deployment".into()),
                ..Default::default()
            })
            .unwrap()
            .len(),
            1
        );
        drop(ro);

        // A row left at another revision does not outlive its action.
        rusqlite::Connection::open(Index::path(lib.root()))
            .unwrap()
            .execute(
                "UPDATE manual_actions SET revision = 'stale' WHERE action_id = ?1",
                [&a2.id],
            )
            .unwrap();
        ops::with_index(&lib, |tx, index| {
            delete(tx, index, &a2.id, &edited.revision())
        })
        .unwrap();
        let remaining = Index::open_for_actions(&lib)
            .unwrap()
            .list_actions(&ActionQuery::default())
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].action_id, a1.id);
    }

    #[test]
    fn restored_actions_backup_with_same_count_repairs_drifted_sibling_row_and_fts() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let a1 = ops::with_index(&lib, |tx, index| {
            create(
                tx,
                index,
                Create {
                    text: "Audit storage budget".into(),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        let a2 = ops::with_index(&lib, |tx, index| {
            create(
                tx,
                index,
                Create {
                    text: "Original zebra reminder".into(),
                    ..Default::default()
                },
            )
        })
        .unwrap();
        // Save a backup of actions.json with both actions (count = 2).
        let actions_path = tmp.path().join(paths::ACTIONS_JSON);
        let backup = std::fs::read(&actions_path).unwrap();

        // Update sibling B so SQLite reflects the newer text ("Updated giraffe").
        ops::with_index(&lib, |tx, index| {
            edit(
                tx,
                index,
                &a2.id,
                Edit {
                    text: Some("Updated giraffe reminder".into()),
                    ..Default::default()
                },
            )
        })
        .unwrap();

        // Restore the backup on disk (same item count = 2, A unchanged, B reverted).
        std::fs::write(&actions_path, backup).unwrap();

        // A change to action A must also repair sibling B and its words.
        ops::with_index(&lib, |tx, index| {
            set_status(tx, index, &a1.id, ActionStatus::Done, None)
        })
        .unwrap();

        let ro = Index::open_for_actions(&lib).unwrap();
        let zebra = ro
            .list_actions(&ActionQuery {
                text: Some("zebra".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(zebra.len(), 1);
        assert_eq!(zebra[0].action_id, a2.id);
        assert_eq!(zebra[0].text, "Original zebra reminder");
        assert!(
            ro.list_actions(&ActionQuery {
                text: Some("giraffe".into()),
                ..Default::default()
            })
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn a_line_link_needs_a_line_and_goes_away_with_its_meeting() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path()).unwrap();
        let mut meeting = schema::tests::sample_meeting();
        let line = |id, start, end| Segment {
            id,
            track: "mic".into(),
            speaker: None,
            start,
            end,
            text: format!("Synthetic line {id}."),
            original_text: None,
            words: vec![],
            speech_overlap: vec![],
        };
        // Two speakers start together at 4 s.
        meeting.segments = vec![line(1, 1.14, 6.), line(2, 4., 8.), line(3, 4., 5.)];
        let starts = |at| {
            let lines = lines_from(&meeting, at);
            lines.map(|line| line.id).collect::<Vec<_>>()
        };
        assert_eq!(starts(1.1400000000000001), [1]);
        assert_eq!(starts(4.), [2, 3]);
        assert!(starts(2.).is_empty() && starts(f64::NAN).is_empty());
        let mut removed = meeting.clone();
        removed.segments[2].text = " ".into();
        let left = lines_from(&removed, 4.).map(|line| line.id);
        assert_eq!(left.collect::<Vec<_>>(), [2]);
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let add = |meeting_id: Option<&MeetingId>, at_s| {
            ops::with_index(&lib, |tx, index| {
                let spec = Create {
                    text: "Send the quote".into(),
                    meeting_id: meeting_id.cloned(),
                    at_s,
                    ..Default::default()
                };
                create(tx, index, spec)
            })
        };
        for (meeting_id, at) in [(None, 4.), (Some(&meeting.id), 2.)] {
            let error = add(meeting_id, Some(at)).unwrap_err();
            assert_eq!(error.code(), "invalid_input");
        }
        // The number is written so that reading the file gives it back: the
        // listed revision still fits.
        let added = add(Some(&meeting.id), Some(1.1400000000000001)).unwrap();
        let ro = Index::open_for_actions(&lib).unwrap();
        let mut listed = ro.list_actions(&ActionQuery::default()).unwrap();
        assert_eq!(listed[0].at_s, None, "the index does not know it");
        add_times(&lib, &mut listed);
        assert_eq!(listed[0].at_s, Some(1.14));
        assert_eq!(listed[0].revision, Some(added.revision()));
        assert_eq!(get(&lib, &added.id).unwrap(), added);
        drop(ro);
        let (id, revision) = (&added.id, listed[0].revision.as_deref());
        ops::with_index(&lib, |tx, index| {
            set_status(tx, index, id, ActionStatus::Done, revision)
        })
        .unwrap();
        // Without a line the file stays readable for builds before the field.
        let plain = add(Some(&meeting.id), None).unwrap();
        assert!(serde_json::to_value(&plain).unwrap().get("at_s").is_none());

        let action = add(Some(&meeting.id), Some(4.)).unwrap();
        let change =
            |spec| ops::with_index(&lib, |tx, index| edit(tx, index, &action.id, spec)).unwrap();
        let kept = change(Edit {
            text: Some("Send the new quote".into()),
            meeting_id: Some(meeting.id.clone()),
            ..Default::default()
        });
        assert_eq!(kept.at_s, Some(4.));
        let unlinked = change(Edit {
            clear_meeting: true,
            ..Default::default()
        });
        assert_eq!((unlinked.meeting_id, unlinked.at_s), (None, None));
    }
}
