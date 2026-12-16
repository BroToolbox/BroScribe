//! `actions [--source manual|summary] [--owner me|<person>] [--status s] [--since] [--until]
//! [--meeting] [--query | --query-stdin] [--limit N | --page-size N
//! [--cursor C]]`,
//! `actions add|set|set-status|delete` and
//! `decisions [--topic t] [--since] [--until] [--meeting]
//! [--query | --query-stdin]` (plan M2 §2, §10.4). No default limit, unlike
//! the MCP tools; `--page-size` reads the same keyset pages MCP and the app
//! read.

use broscribe_core::index::{ActionItem, ActionSource, Index};
use broscribe_core::manual_actions::{self, ActionKey, ManualAction};
use broscribe_core::render::{NameStyle, format_hms};
use broscribe_core::schema::ActionStatus;
use broscribe_core::{Error, Library, PersonId, Result, ops};
use serde_json::{Value, json};

use super::meeting_id;
use crate::cli::{ActionStatusArg, ActionsArgs, ActionsCmd, DecisionsArgs};
use crate::query::{
    ActionFilters, DecisionFilters, action_query, decision_query, page_request, page_value,
    resolve_at,
};
use crate::{Ctx, to_value};

/// `actions --query-stdin` input, kept out of argv.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ActionsStdin {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    owner: Option<String>,
}

/// `decisions --query-stdin` input, kept out of argv.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionsStdin {
    #[serde(default)]
    query: Option<String>,
}

pub(crate) fn status_of(s: ActionStatusArg) -> ActionStatus {
    match s {
        ActionStatusArg::Open => ActionStatus::Open,
        ActionStatusArg::Done => ActionStatus::Done,
        ActionStatusArg::Dropped => ActionStatus::Dropped,
    }
}

fn status_str(s: ActionStatus) -> &'static str {
    match s {
        ActionStatus::Open => "open",
        ActionStatus::Done => "done",
        ActionStatus::Dropped => "dropped",
    }
}

/// `me` is the self person; anything else a person ID, e-mail, name or alias.
pub(crate) fn owner_id(lib: &Library, owner: &str) -> Result<PersonId> {
    if owner.trim().eq_ignore_ascii_case("me") {
        return lib.self_person()?.map(|p| p.id).ok_or_else(|| {
            Error::NotFound("no Me person yet (run `broscribe setup --name …`)".into())
        });
    }
    ops::find_person(lib, owner)?
        .map(|p| p.id)
        .ok_or_else(|| Error::NotFound(format!("no person matches {:?}", owner.trim())))
}

pub(super) fn list(ctx: &mut Ctx<'_>, mut a: ActionsArgs) -> Result<()> {
    if a.query_stdin {
        let input: ActionsStdin = ctx.input_json("actions")?;
        a.query = input.query;
        a.owner = input.owner;
    }
    let now = ctx.deps.clock.now();
    let page = page_request(a.page.page_size, a.page.cursor.as_deref(), now)?;
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let q = action_query(
        &lib,
        &ActionFilters {
            source: a.source.map(Into::into),
            owner: a.owner.as_deref(),
            status: a.status.map(status_of),
            since: a.since.as_deref(),
            until: a.until.as_deref(),
            meeting: a.meeting.as_deref(),
            query: a.query.as_deref(),
            // The grammar refuses --limit with --page-size: a page is
            // bounded by its size.
            limit: a.limit,
        },
        resolve_at(page.as_ref(), now),
    )?;
    let index = Index::open_for_actions(&lib)?.with_json_enrichment_labels(ctx.json);
    let (items, value): (Vec<ActionItem>, Value) = match &page {
        None => {
            let items = index.list_actions(&q)?;
            let value = json!({ "actions": to_value(&items)? });
            (items, value)
        }
        Some(request) => {
            let mut items = Vec::new();
            let value = page_value("actions", index.list_actions_page(&q, request)?, |i| {
                let v = to_value(&i)?;
                items.push(i);
                Ok(v)
            })?;
            (items, value)
        }
    };
    let next = value["next_cursor"].as_str().map(str::to_owned);
    ctx.emit(value, |out| {
        if items.is_empty() {
            writeln!(out, "No action items.")?;
        }
        for i in &items {
            let mut flags = String::new();
            if i.stale {
                flags.push_str(" (no longer in the summary)");
            }
            if i.enrichment_stale {
                flags.push_str(" (summary predates transcript changes)");
            }
            writeln!(
                out,
                "[{}] {}  {} {}  [{}]  {}{}{}{}",
                status_str(i.status),
                i.action_id,
                i.meeting_id.as_ref().map_or("—", |id| id.as_str()),
                i.started_at.format("%Y-%m-%d"),
                match i.source {
                    ActionSource::Manual => "manual".to_owned(),
                    ActionSource::Summary => format_hms(i.at_s),
                },
                i.text,
                i.owner
                    .as_deref()
                    .map(|o| format!(" — {}", NameStyle::Plain.apply(o)))
                    .unwrap_or_default(),
                i.due.map(|d| format!(" (due {d})")).unwrap_or_default(),
                flags
            )?;
        }
        if let Some(cursor) = &next {
            writeln!(out, "More: run again with --cursor {cursor}")?;
        }
        Ok(())
    })
}

/// A summary action has two positional IDs. A manual action always uses
/// just its own ID, including when it links to a meeting.
fn key(target: &str, action: Option<&str>) -> Result<ActionKey> {
    match action {
        Some(id) => ActionKey::new(Some(meeting_id(target)?), id.to_owned()),
        None => ActionKey::new(None, target.to_owned()),
    }
}

pub(super) fn change(ctx: &mut Ctx<'_>, cmd: ActionsCmd) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let check = || ctx.check_request_cancelled();
    match cmd {
        ActionsCmd::Add {
            text,
            owner,
            due,
            meeting,
            spec_stdin,
        } => {
            let spec = if spec_stdin {
                ctx.input_json("actions add")?
            } else {
                manual_actions::Create {
                    text: text.ok_or_else(|| Error::InvalidInput("Missing action text.".into()))?,
                    owner,
                    due,
                    meeting_id: meeting,
                }
            };
            let item = ops::with_index_checked(&lib, check, |tx, index| {
                manual_actions::create(tx, index, spec)
            })?;
            ctx.emit(manual_value(&item), |out| {
                writeln!(out, "Added action {}.", item.id)
            })
        }
        ActionsCmd::Set {
            target,
            action,
            text,
            owner,
            clear_owner,
            due,
            clear_due,
            meeting,
            clear_meeting,
            expected,
            spec_stdin,
        } => {
            let key = key(&target, action.as_deref())?;
            let spec = if spec_stdin {
                ctx.input_json("actions set")?
            } else {
                manual_actions::Edit {
                    text,
                    owner,
                    clear_owner,
                    due,
                    clear_due,
                    meeting_id: meeting,
                    clear_meeting,
                    expected,
                }
            };
            let updated = edit(&lib, check, key, spec)?;
            ctx.emit(updated, |out| {
                writeln!(
                    out,
                    "Updated action {}.",
                    action.as_ref().unwrap_or(&target).trim()
                )
            })
        }
        ActionsCmd::SetStatus {
            target,
            action,
            status,
            expected,
        } => {
            let key = key(&target, action.as_deref())?;
            let status = status_of(status);
            let updated = set_status(&lib, check, key, status, expected.as_deref())?;
            ctx.emit(updated, |out| {
                write!(out, "{}", target.trim())?;
                if let Some(id) = action {
                    write!(out, " {}", id.trim())?;
                }
                writeln!(out, ": {}", status_str(status))
            })
        }
        ActionsCmd::Delete {
            action,
            dry_run: _,
            yes,
            expected,
        } => {
            let item = delete(&lib, check, &action, yes, expected.as_deref())?;
            ctx.emit(delete_value(&item, yes), |out| {
                if yes {
                    writeln!(out, "Deleted action {}.", item.id)
                } else {
                    writeln!(
                        out,
                        "Delete action {}? {}",
                        item.id,
                        NameStyle::Plain.apply(&item.text)
                    )?;
                    writeln!(
                        out,
                        "To delete, run again with --yes --expected {}",
                        item.revision()
                    )
                }
            })
        }
    }
}

pub(crate) fn manual_value(item: &ManualAction) -> Value {
    json!({ "meeting_id": item.meeting_id, "action": item, "revision": item.revision() })
}

pub(crate) fn edit(
    lib: &Library,
    check: impl FnOnce() -> Result<()>,
    key: ActionKey,
    spec: manual_actions::Edit,
) -> Result<Value> {
    ops::with_index_checked(lib, check, |tx, index| match key {
        ActionKey::Manual { action_id } => Ok(manual_value(&manual_actions::edit(
            tx, index, &action_id, spec,
        )?)),
        ActionKey::Summary {
            meeting_id,
            action_id,
        } => {
            if spec.text.is_some()
                || spec.meeting_id.is_some()
                || spec.clear_meeting
                || spec.expected.is_some()
            {
                return Err(Error::InvalidInput(
                    "Summary actions support only owner and due date edits.".into(),
                ));
            }
            let edit = ops::ActionEdit {
                owner: spec.owner,
                clear_owner: spec.clear_owner,
                due: spec.due,
                clear_due: spec.clear_due,
                ..Default::default()
            };
            let action = ops::edit_action(tx, index, &meeting_id, &action_id, edit)?;
            Ok(json!({ "meeting_id": meeting_id, "action": action }))
        }
    })
}

pub(crate) fn set_status(
    lib: &Library,
    check: impl FnOnce() -> Result<()>,
    key: ActionKey,
    status: ActionStatus,
    expected: Option<&str>,
) -> Result<Value> {
    ops::with_index_checked(lib, check, |tx, index| match key {
        ActionKey::Manual { action_id } => Ok(manual_value(&manual_actions::set_status(
            tx, index, &action_id, status, expected,
        )?)),
        ActionKey::Summary {
            meeting_id,
            action_id,
        } => {
            if expected.is_some() {
                return Err(Error::InvalidInput(
                    "Only manual actions accept an expected revision.".into(),
                ));
            }
            let action = ops::set_action_status(tx, index, &meeting_id, &action_id, status)?;
            Ok(json!({ "meeting_id": meeting_id, "action": action }))
        }
    })
}

pub(crate) fn delete(
    lib: &Library,
    check: impl FnOnce() -> Result<()>,
    id: &str,
    confirm: bool,
    expected: Option<&str>,
) -> Result<ManualAction> {
    ActionKey::new(None, id.to_owned())?;
    if !confirm {
        return manual_actions::get(lib, id);
    }
    let revision = expected.ok_or_else(|| {
        Error::InvalidInput("Preview the action first and supply its revision as expected.".into())
    })?;
    ops::with_index_checked(lib, check, |tx, index| {
        manual_actions::delete(tx, index, id, revision)
    })
}

pub(crate) fn delete_value(item: &ManualAction, confirm: bool) -> Value {
    let mut result = manual_value(item);
    result["preview"] = json!(!confirm);
    result
}

pub(super) fn decisions(ctx: &mut Ctx<'_>, mut a: DecisionsArgs) -> Result<()> {
    if a.query_stdin {
        let input: DecisionsStdin = ctx.input_json("decisions")?;
        a.query = input.query;
    }
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let q = decision_query(
        &DecisionFilters {
            topic: a.topic.as_deref(),
            since: a.since.as_deref(),
            until: a.until.as_deref(),
            meeting: a.meeting.as_deref(),
            query: a.query.as_deref(),
            limit: a.limit,
        },
        ctx.deps.clock.now(),
    )?;
    let items = Index::open_readonly(lib.root())?
        .with_json_enrichment_labels(ctx.json)
        .list_decisions(&q)?;
    ctx.emit(json!({ "decisions": to_value(&items)? }), |out| {
        if items.is_empty() {
            writeln!(out, "No decisions.")?;
        }
        for i in &items {
            writeln!(
                out,
                "{} {}  [{}]  {}{}{}",
                i.meeting_id,
                i.started_at.format("%Y-%m-%d"),
                format_hms(i.at_s),
                i.text,
                i.by.as_deref()
                    .map(|b| format!(" — {b}"))
                    .unwrap_or_default(),
                if i.enrichment_stale {
                    " (summary predates transcript changes)"
                } else {
                    ""
                }
            )?;
        }
        Ok(())
    })
}
