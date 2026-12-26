use broscribe_core::{
    Error, Library, MeetingId, Result, config::Config, ops, publication::TranscriptRevision,
    schema::Bookmark,
};
use serde_json::json;

use crate::Ctx;

pub(crate) fn snapshot(lib: &Library, config: &Config) -> Result<serde_json::Value> {
    let model = &config.profile.speaker_embedding;
    let thresholds = config.thresholds(model);
    let mut files = ops::ReviewFiles::new(lib);
    let groups = ops::configured_review_queue_using(lib, config, &mut files)?.groups?;
    Ok(json!({
        "identification": groups,
        "duplicates": ops::review_person_duplicates(lib, model, thresholds.as_ref(), &mut files)?,
        "pending_merge": ops::pending_person_merge(lib)?,
    }))
}

pub(super) fn review(ctx: &mut Ctx<'_>) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    ctx.try_review_index_upgrade(&lib)?;
    let value = snapshot(&lib, &config)?;
    let groups = value["identification"].as_array().map_or(0, Vec::len);
    let pairs = value["duplicates"].as_array().map_or(0, Vec::len);
    ctx.emit(value, |out| {
        writeln!(
            out,
            "{groups} voices to identify, {pairs} possible duplicate profiles."
        )?;
        Ok(())
    })
}

fn identify_publications(outcome: &ops::IdentifyOutcome) -> Vec<TranscriptRevision> {
    let mut latest = std::collections::BTreeMap::new();
    for named in &outcome.named {
        if let Some(target) = &named.retention {
            let revision = target.revision().clone();
            latest.insert(revision.meeting().clone(), revision);
        }
    }
    latest.into_values().collect()
}

pub(super) fn identify(ctx: &mut Ctx<'_>, batch: ops::IdentifyBatch) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let model = &config.profile.speaker_embedding;
    let outcome = ops::with_index(&lib, |tx, index| {
        ops::identify_batch(tx, index, &batch, model, config.thresholds(model).as_ref())
    })?;
    let publications = identify_publications(&outcome);
    super::retain_publications(ctx, &lib, &publications);
    // Every committed `NameOutcome` carries a queued `LearningRequest`.
    if !outcome.named.is_empty() {
        super::kick_recheck(ctx);
    }
    ctx.emit(json!(outcome), |out| {
        writeln!(
            out,
            "Linked {} in {} meetings.",
            outcome.person_name, outcome.meeting_count
        )?;
        let warnings: std::collections::BTreeSet<_> = outcome
            .named
            .iter()
            .flat_map(|named| named.followup_warnings.iter().copied())
            .collect();
        super::write::write_followups(out, &Vec::from_iter(warnings))?;
        if let Some(error) = outcome.error {
            writeln!(
                out,
                "Identification stopped ({error}). {} voices could not be verified as named. \
                 Review again before retrying.",
                outcome.incomplete.len()
            )?;
        }
        Ok(())
    })
}

pub(super) fn merge_preview(ctx: &mut Ctx<'_>, a: &str, b: &str) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let pair = ops::PersonPair::new(
        super::require_person_id(&lib, a)?,
        super::require_person_id(&lib, b)?,
    );
    let preview = ops::preview_person_merge(&lib, &pair, &config.profile.speaker_embedding)?;
    ctx.emit(json!(preview), |out| {
        writeln!(
            out,
            "{} and {}. Suggested profile to keep: {}.",
            preview.names[0], preview.names[1], preview.keep
        )?;
        writeln!(out, "Preview revision: {}", preview.revision)?;
        Ok(())
    })
}

pub(super) fn merge(ctx: &mut Ctx<'_>, resume: bool) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let model = &config.profile.speaker_embedding;
    let spec = if resume {
        ops::pending_person_merge(&lib)?
            .ok_or_else(|| Error::NotFound("pending profile merge".into()))?
    } else {
        ctx.input_json::<ops::MergePeople>("people merge")?
    };
    let outcome = ops::with_index(&lib, |tx, index| {
        ops::merge_people(tx, index, &spec, model, config.thresholds(model).as_ref())
    })?;
    if outcome.learning_requested {
        super::kick_recheck(ctx);
    }
    ctx.emit(json!(outcome), |out| {
        writeln!(
            out,
            "Merged {} into {}. Updated {} meetings.",
            outcome.source, outcome.keep, outcome.meetings_changed
        )?;
        for path in &outcome.left_in_place {
            writeln!(out, "Left in place: {}", path.display())?;
        }
        Ok(())
    })
}

pub(super) fn not_same(ctx: &mut Ctx<'_>, a: &str, b: &str) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let pair = lib.write(|tx| {
        let pair = ops::PersonPair::new(
            super::require_person_id(tx.library(), a)?,
            super::require_person_id(tx.library(), b)?,
        );
        ops::dismiss_person_duplicate(tx, &pair)?;
        Ok(pair)
    })?;
    ctx.emit(json!({ "separate": pair }), |out| {
        writeln!(out, "Marked {} and {} as separate people.", pair.0, pair.1)?;
        Ok(())
    })
}

/// Undo receipts live for the length of the client session. Each command
/// releases the library lock before waiting for a new line.
#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum SessionCommand {
    Rename {
        meeting: broscribe_core::MeetingId,
        title: String,
    },
    Tags {
        meeting: broscribe_core::MeetingId,
        #[serde(default)]
        add: Vec<String>,
        #[serde(default)]
        remove: Vec<String>,
    },
    AttributeLines {
        meeting: broscribe_core::MeetingId,
        fingerprints: Vec<ops::SegmentFingerprint>,
        person: Option<String>,
    },
    SetNotes {
        meeting: broscribe_core::MeetingId,
        /// Absent or `null` clears the notes.
        body: Option<String>,
        revision: Option<String>,
    },
    Bookmark {
        meeting: broscribe_core::MeetingId,
        at_s: f64,
        label: Option<String>,
        #[serde(default)]
        remove: bool,
    },
    EditTranscriptText {
        meeting: broscribe_core::MeetingId,
        #[serde(default)]
        edits: Vec<ops::SegmentTextEdit>,
        #[serde(default)]
        restore: Vec<ops::SegmentFingerprint>,
        fence: Option<ops::SpeakerFence>,
    },
    ReplaceText {
        meeting: broscribe_core::MeetingId,
        find: String,
        replace: String,
        whole_words: Option<bool>,
        revision: Option<String>,
    },
    SplitTranscriptLine {
        meeting: broscribe_core::MeetingId,
        #[serde(default)]
        fingerprints: Vec<ops::SegmentFingerprint>,
        #[serde(default)]
        word_index: Option<usize>,
        #[serde(default)]
        split_at_s: Option<f64>,
        #[serde(default)]
        speaker_id: Option<broscribe_core::SpeakerId>,
        #[serde(default)]
        split_segment: Option<ops::SegmentSplitPoint>,
        #[serde(default)]
        trailing_fingerprints: Vec<ops::SegmentFingerprint>,
        #[serde(default)]
        target: Option<ops::SplitSpeakerTarget>,
        fence: Option<ops::SpeakerFence>,
    },
    MergeTranscriptLines {
        meeting: broscribe_core::MeetingId,
        into: Vec<ops::SegmentFingerprint>,
        from: Vec<ops::SegmentFingerprint>,
        #[serde(default)]
        into_person: Option<broscribe_core::PersonId>,
        #[serde(default)]
        from_person: Option<broscribe_core::PersonId>,
        #[serde(default)]
        speaker_revisions: std::collections::BTreeMap<broscribe_core::SpeakerId, String>,
        fence: Option<ops::SpeakerFence>,
    },
    ActionStatus {
        meeting: broscribe_core::MeetingId,
        id: String,
        status: broscribe_core::schema::ActionStatus,
    },
    EditAction {
        meeting: broscribe_core::MeetingId,
        id: String,
        edit: ops::ActionEdit,
    },
    SpeakerReview {
        meeting: broscribe_core::MeetingId,
        speaker: broscribe_core::SpeakerId,
        dismiss: bool,
        fence: Option<ops::SpeakerFence>,
    },
    Undo,
    Redo,
    Identify {
        spec: ops::IdentifyBatch,
    },
    Merge {
        spec: ops::MergePeople,
    },
    DifferentPeople {
        pair: ops::PersonPair,
    },
    Name {
        meeting: broscribe_core::MeetingId,
        speaker: broscribe_core::SpeakerId,
        person: String,
        fence: Option<ops::SpeakerFence>,
    },
    Unconfirm {
        meeting: broscribe_core::MeetingId,
        speaker: broscribe_core::SpeakerId,
        person: Option<String>,
        fence: Option<ops::SpeakerFence>,
        revision: Option<String>,
    },
    RemoveSample {
        person: String,
        sample_id: String,
    },
    KeepIdentification {
        decision: ops::IdentityCheckDecision,
    },
    KeepSample {
        decision: ops::SampleOutlierDecision,
    },
    ReopenIdentification {
        person: String,
        meeting: Option<broscribe_core::MeetingId>,
        speaker: Option<broscribe_core::SpeakerId>,
    },
    ReopenSample {
        person: String,
        sample_id: String,
    },
    Group {
        meeting: broscribe_core::MeetingId,
        kept: broscribe_core::SpeakerId,
        members: Vec<broscribe_core::SpeakerId>,
        fence: Option<ops::SpeakerFence>,
    },
    Ungroup {
        meeting: broscribe_core::MeetingId,
        group: String,
        fence: Option<ops::SpeakerFence>,
    },
    DifferentSpeakers {
        meeting: broscribe_core::MeetingId,
        a: broscribe_core::SpeakerId,
        b: broscribe_core::SpeakerId,
        fence: Option<ops::SpeakerFence>,
    },
}

const CLI_UNDO_LIMIT: usize = 20;
const MCP_UNDO_LIMIT: usize = 64;

#[derive(Clone)]
pub(crate) enum Edit {
    Review(Box<ops::ReviewEdit>),
    /// The meeting, how many bookmarks were like this one, and whether the
    /// edit removed it.
    Bookmark(MeetingId, Bookmark, usize, bool),
}

#[derive(Default)]
pub(crate) struct EditHistory {
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

impl EditHistory {
    pub(crate) fn status(&self) -> (bool, bool) {
        (!self.undo.is_empty(), !self.redo.is_empty())
    }
}

pub(super) fn edit_session(ctx: &mut Ctx<'_>) -> Result<()> {
    use std::io::BufRead as _;

    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    if let Some(history) = ctx.request_edit_history.clone() {
        let command = ctx.input_json("identity edit-session")?;
        let mut history = history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let value =
            apply_session_command(ctx, &lib, &config, command, &mut history, MCP_UNDO_LIMIT)?;
        return ctx.emit_json(value);
    }
    let mut history = EditHistory::default();
    let input = ctx.request_input.clone();
    let mut process_line = |line: String| -> Result<()> {
        if line.trim().is_empty() {
            return Ok(());
        }
        let result = serde_json::from_str(&line)
            .map_err(|e| Error::InvalidInput(format!("identity edit session request: {e}")))
            .and_then(|command| {
                apply_session_command(ctx, &lib, &config, command, &mut history, CLI_UNDO_LIMIT)
            });
        let value = match result {
            Ok(result) => result,
            Err(e) => crate::error_envelope(&e),
        };
        if ctx.json {
            writeln!(ctx.out, "{value}")?;
        } else {
            super::write_value(ctx.out, &value, 0)?;
        }
        ctx.out.flush()?;
        Ok(())
    };
    if let Some(input) = input {
        for line in input.lines() {
            process_line(line.to_owned())?;
        }
    } else {
        for line in std::io::stdin().lock().lines() {
            let line = line.map_err(|e| Error::io("reading the identity edit session", e))?;
            process_line(line)?;
        }
    }
    Ok(())
}

fn apply_session_command(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    command: SessionCommand,
    history: &mut EditHistory,
    undo_limit: usize,
) -> Result<serde_json::Value> {
    ctx.check_request_cancelled()?;
    // A bookmark edit leaves the agent nothing to do.
    let bookmark = match &command {
        SessionCommand::Bookmark { .. } => true,
        SessionCommand::Undo => matches!(history.undo.last(), Some(Edit::Bookmark(..))),
        SessionCommand::Redo => matches!(history.redo.last(), Some(Edit::Bookmark(..))),
        _ => false,
    };
    let (result, publications, warning) = session_command(
        lib,
        config,
        command,
        &mut history.undo,
        &mut history.redo,
        undo_limit,
        || ctx.check_request_cancelled(),
    )?;
    super::retain_publications(ctx, lib, &publications);
    if !bookmark && let Err(e) = super::kick_agent(ctx) {
        ctx.note(format!("note: the agent could not be notified: {e}"));
    }
    let mut reply = json!({ "result": result, "can_undo": !history.undo.is_empty(), "can_redo": !history.redo.is_empty() });
    if let Some(code) = warning {
        reply["followup_warnings"] = json!([code]);
    }
    Ok(reply)
}

fn session_command(
    lib: &Library,
    config: &Config,
    command: SessionCommand,
    undo: &mut Vec<Edit>,
    redo: &mut Vec<Edit>,
    undo_limit: usize,
    check: impl FnOnce() -> Result<()>,
) -> Result<(
    serde_json::Value,
    Vec<TranscriptRevision>,
    Option<&'static str>,
)> {
    if matches!(command, SessionCommand::Undo | SessionCommand::Redo) {
        let redoing = matches!(command, SessionCommand::Redo);
        let (from, to) = if redoing { (redo, undo) } else { (undo, redo) };
        let mut edit = from
            .pop()
            .ok_or_else(|| Error::NotFound("identity edit".into()))?;
        let replayed = match &mut edit {
            Edit::Review(edit) => edit
                .replay_checked(lib, redoing, check)
                .map(|warning| warning.map(|(code, _)| code)),
            Edit::Bookmark(meeting, mark, copies, removed) => {
                ops::with_index_checked(lib, check, |tx, index| {
                    let remove = *removed == redoing;
                    ops::edit_bookmark(tx, index, meeting, mark, remove, Some(*copies))
                })
                .map(|(_, _, warnings)| warnings.first().copied())
            }
        };
        match replayed {
            Ok(warning) => {
                to.push(edit);
                let result = if redoing { "redone" } else { "undone" };
                return Ok((json!(result), Vec::new(), warning));
            }
            Err(e) => {
                if !matches!(e.code(), "identity_edit_changed" | "bookmark_changed") {
                    from.push(edit);
                }
                return Err(e);
            }
        }
    }
    let mut remember = |edit| {
        if undo.len() == undo_limit {
            undo.remove(0);
        }
        undo.push(edit);
        redo.clear();
    };
    if let SessionCommand::Bookmark {
        meeting,
        at_s,
        label,
        remove,
    } = command
    {
        let mark = ops::bookmark(at_s, label.as_deref());
        let (mark, copies, warnings) = ops::with_index_checked(lib, check, |tx, index| {
            ops::edit_bookmark(tx, index, &meeting, &mark, remove, None)
        })?;
        let result = json!({ "meeting_id": meeting, "bookmark": mark, "removed": remove, "followup_warnings": warnings });
        remember(Edit::Bookmark(meeting, mark, copies, remove));
        return Ok((result, Vec::new(), None));
    }
    let model = &config.profile.speaker_embedding;
    let thresholds = config.thresholds(model);
    let (result, edit) = ops::with_index_checked(lib, check, |tx, index| {
        ops::record_review_edit(tx, index, model, |tx, index| {
            use broscribe_core::schema::GroupOrigin;

            let current_fence =
                |tx: &broscribe_core::WriteTx<'_>, meeting: &broscribe_core::MeetingId, fence| {
                    match fence {
                        Some(fence) => Ok(fence),
                        None => tx
                            .load_meeting(meeting)
                            .map(|meeting| ops::SpeakerFence::of(&meeting)),
                    }
                };
            let mut publications = Vec::new();
            let mut refresh = None;
            let mut value = match command {
                SessionCommand::Rename { meeting, title } => {
                    let before = tx.load_meeting(&meeting)?;
                    if before.processing.status != broscribe_core::schema::ProcessingStatus::Done {
                        return Err(Error::LibraryBusy("wait for the meeting to finish processing before making a reversible rename".into()));
                    }
                    let saved = ops::set_title(tx, index, &meeting, &title)?;
                    json!({ "meeting_id": saved.id, "title": saved.title })
                }
                SessionCommand::Tags {
                    meeting,
                    add,
                    remove,
                } => {
                    json!({ "meeting_id": meeting, "tags": ops::tag(tx, index, &meeting, &add, &remove)? })
                }
                SessionCommand::SetNotes {
                    meeting,
                    body,
                    revision,
                } => {
                    let saved = ops::set_meeting_notes(
                        tx,
                        index,
                        &meeting,
                        body.as_deref(),
                        revision.as_deref(),
                    )?;
                    json!({
                        "meeting_id": saved.id,
                        "notes_set": saved.notes_body.is_some(),
                        "notes_revision": ops::notes_body_revision(&saved),
                    })
                }
                SessionCommand::AttributeLines {
                    meeting,
                    fingerprints,
                    person,
                } => {
                    ops::set_utterance_people(
                        tx,
                        index,
                        &meeting,
                        &fingerprints,
                        person.as_deref(),
                        model,
                    )?;
                    refresh = Some(meeting.clone());
                    json!({ "meeting_id": meeting, "lines": fingerprints.len() })
                }
                SessionCommand::EditTranscriptText {
                    meeting,
                    edits,
                    restore,
                    fence,
                } => {
                    let outcome = super::write::apply_transcript_text_spec(
                        tx,
                        index,
                        &meeting,
                        &edits,
                        &restore,
                        fence.as_ref(),
                        Some(model),
                    )?;
                    if outcome.changed {
                        refresh = Some(meeting);
                    }
                    json!(outcome)
                }
                SessionCommand::ReplaceText {
                    meeting,
                    find,
                    replace,
                    whole_words,
                    revision,
                } => {
                    let plan = ops::replace_transcript_text(
                        tx,
                        index,
                        &meeting,
                        &find,
                        &replace,
                        whole_words.unwrap_or(true),
                        revision.as_deref(),
                        Some(model),
                    )?;
                    let value = super::write::replacement_value(&meeting, &plan);
                    if plan.replaced > 0 {
                        refresh = Some(meeting);
                    }
                    value
                }
                SessionCommand::SplitTranscriptLine {
                    meeting,
                    fingerprints,
                    word_index,
                    split_at_s,
                    speaker_id,
                    split_segment,
                    trailing_fingerprints,
                    target,
                    fence,
                } => {
                    let spec = if !fingerprints.is_empty() {
                        let word_index = word_index.ok_or_else(|| {
                            Error::InvalidInput(
                                "give `word_index` with `fingerprints` to split a line".into(),
                            )
                        })?;
                        super::write::SplitStdin::Line(super::write::LineSplitSpec {
                            fingerprints,
                            word_index,
                            split_at_s,
                            speaker_id,
                            fence,
                        })
                    } else {
                        super::write::SplitStdin::Spec(ops::SplitSegmentSpec {
                            split_segment,
                            trailing_fingerprints,
                            target: target.unwrap_or_default(),
                            fence,
                        })
                    };
                    let before = tx.load_meeting(&meeting)?;
                    let resolved = super::write::resolve_split_stdin(&before, &spec)?;
                    let outcome =
                        ops::split_transcript_line(tx, index, &meeting, &resolved, model)?;
                    refresh = Some(meeting);
                    json!(outcome)
                }
                SessionCommand::MergeTranscriptLines {
                    meeting,
                    into,
                    from,
                    into_person,
                    from_person,
                    speaker_revisions,
                    fence,
                } => {
                    let loaded = tx.load_meeting(&meeting)?;
                    let spec = ops::MergeLinesSpec::joining_in(
                        &loaded,
                        into,
                        from,
                        into_person,
                        from_person,
                        speaker_revisions,
                        fence,
                    );
                    let outcome = ops::merge_transcript_lines(
                        tx,
                        index,
                        &meeting,
                        &spec,
                        model,
                        &config.live,
                    )?;
                    publications.push(outcome.publication.clone());
                    refresh = Some(meeting);
                    json!(outcome)
                }
                SessionCommand::ActionStatus {
                    meeting,
                    id,
                    status,
                } => json!(ops::set_action_status(tx, index, &meeting, &id, status)?),
                SessionCommand::EditAction { meeting, id, edit } => {
                    json!(ops::edit_action(tx, index, &meeting, &id, edit)?)
                }
                SessionCommand::SpeakerReview {
                    meeting,
                    speaker,
                    dismiss,
                    fence,
                } => {
                    let fence = current_fence(tx, &meeting, fence)?;
                    let work = if dismiss {
                        ops::dismiss_review
                    } else {
                        ops::restore_review
                    };
                    json!(work(tx, index, &meeting, speaker, &fence)?)
                }
                SessionCommand::Identify { spec } => {
                    let outcome =
                        ops::identify_batch(tx, index, &spec, model, thresholds.as_ref())?;
                    publications = identify_publications(&outcome);
                    json!(outcome)
                }
                SessionCommand::Merge { spec } => {
                    json!(ops::merge_people(
                        tx,
                        index,
                        &spec,
                        model,
                        thresholds.as_ref()
                    )?)
                }
                SessionCommand::DifferentPeople { pair } => {
                    ops::dismiss_person_duplicate(tx, &pair)?;
                    json!({ "separate": pair })
                }
                SessionCommand::Name {
                    meeting,
                    speaker,
                    person,
                    fence,
                } => {
                    if let Some(fence) = fence {
                        ops::check_speaker_fence_at(tx, &meeting, &fence)?;
                    }
                    let outcome =
                        ops::name_and_queue(tx, index, &meeting, speaker, &person, model)?;
                    if let Some(target) = &outcome.retention {
                        publications.push(target.revision().clone());
                    }
                    json!(outcome)
                }
                SessionCommand::Unconfirm {
                    meeting,
                    speaker,
                    person,
                    fence,
                    revision,
                } => {
                    let outcome = ops::unconfirm_speaker_checked(
                        tx,
                        index,
                        &meeting,
                        speaker,
                        person.as_deref(),
                        fence.as_ref(),
                        revision.as_deref(),
                        model,
                        thresholds.as_ref(),
                    )?;
                    if !outcome.separated.is_empty() {
                        refresh = Some(meeting);
                    }
                    if let Some(target) = &outcome.retention {
                        publications.push(target.revision().clone());
                    }
                    json!(outcome)
                }
                SessionCommand::RemoveSample { person, sample_id } => {
                    let person_id = super::require_person_id(tx.library(), &person)?;
                    json!(ops::remove_voice_sample(tx, &person_id, &sample_id)?)
                }
                SessionCommand::KeepIdentification { decision } => {
                    ops::keep_identification(tx, &decision, config)?;
                    json!({ "kept": decision })
                }
                SessionCommand::KeepSample { decision } => {
                    ops::keep_sample_outlier(tx, &decision, config)?;
                    json!({ "kept_sample": decision })
                }
                SessionCommand::ReopenIdentification {
                    person,
                    meeting,
                    speaker,
                } => {
                    let person_id = super::require_person_id(tx.library(), &person)?;
                    let reopened = ops::reopen_identification(
                        tx,
                        &person_id,
                        meeting.as_ref(),
                        speaker,
                        model,
                    )?;
                    json!({
                        "person_id": person_id,
                        "meeting_id": meeting,
                        "speaker_id": speaker,
                        "reopened": reopened,
                    })
                }
                SessionCommand::ReopenSample { person, sample_id } => {
                    let person_id = super::require_person_id(tx.library(), &person)?;
                    let reopened = ops::reopen_sample_outlier(tx, &person_id, &sample_id, model)?;
                    json!({
                        "person_id": person_id,
                        "sample_id": sample_id,
                        "reopened": reopened,
                    })
                }
                SessionCommand::Group {
                    meeting,
                    kept,
                    members,
                    fence,
                } => {
                    let fence = current_fence(tx, &meeting, fence)?;
                    let outcome = ops::group_speakers(
                        tx,
                        index,
                        &meeting,
                        kept,
                        &members,
                        GroupOrigin::User,
                        &fence,
                        model,
                        thresholds.as_ref(),
                    )?;
                    if outcome.changed {
                        refresh = Some(meeting);
                    }
                    json!(outcome)
                }
                SessionCommand::Ungroup {
                    meeting,
                    group,
                    fence,
                } => {
                    let fence = current_fence(tx, &meeting, fence)?;
                    let outcome = ops::ungroup_speakers(tx, index, &meeting, &group, &fence)?;
                    refresh = Some(meeting);
                    json!(outcome)
                }
                SessionCommand::DifferentSpeakers {
                    meeting,
                    a,
                    b,
                    fence,
                } => {
                    let fence = current_fence(tx, &meeting, fence)?;
                    json!(ops::mark_not_same(tx, index, &meeting, a, b, &fence)?)
                }
                SessionCommand::Bookmark { .. } | SessionCommand::Undo | SessionCommand::Redo => {
                    unreachable!("handled before the write")
                }
            };
            // The edit is already saved. A busy Search queue must not
            // discard its Undo entry or invite the caller to repeat it.
            if let Some(meeting) = refresh
                && let Err(error) = broscribe_core::queue::request_vectors(tx, &meeting, None)
            {
                tracing::warn!(
                    code = error.code(),
                    "session edit saved; search refresh could not be queued"
                );
                let warning = "search_refresh_failed";
                if let Some(warnings) = value["followup_warnings"].as_array_mut() {
                    warnings.push(json!(warning));
                } else {
                    value["followup_warnings"] = json!([warning]);
                }
            }
            Ok((value, publications))
        })
    })?;
    if let Some(edit) = edit {
        remember(Edit::Review(Box::new(edit)));
    }
    Ok((result.0, result.1, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::{
        MeetingId, SpeakerId,
        schema::{Meeting, ProcessingStatus, Source, Speaker},
    };

    #[test]
    fn undo_history_evicts_at_the_cli_and_mcp_limits() {
        for limit in [CLI_UNDO_LIMIT, MCP_UNDO_LIMIT] {
            let dir = tempfile::tempdir().unwrap();
            let lib = Library::open(dir.path()).unwrap();
            let config = Config::default();
            let id = MeetingId::parse("m-0000a3").unwrap();
            let mut meeting =
                Meeting::new(id.clone(), Source::Import, broscribe_core::schema::now());
            meeting.processing.status = ProcessingStatus::Done;
            lib.write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
            let rename = |title: &str| {
                serde_json::from_value(json!({
                    "action":"rename","meeting":id,"title":title,
                }))
                .unwrap()
            };

            let mut undo = Vec::new();
            let mut redo = Vec::new();
            session_command(
                &lib,
                &config,
                rename("First edit"),
                &mut undo,
                &mut redo,
                limit,
                || Ok(()),
            )
            .unwrap();
            undo.resize(limit, undo[0].clone());
            session_command(
                &lib,
                &config,
                rename("Latest edit"),
                &mut undo,
                &mut redo,
                limit,
                || Ok(()),
            )
            .unwrap();
            assert_eq!(undo.len(), limit);
            session_command(
                &lib,
                &config,
                SessionCommand::Undo,
                &mut undo,
                &mut redo,
                limit,
                || Ok(()),
            )
            .unwrap();
            assert_eq!(
                lib.load_meeting(&id).unwrap().title.as_deref(),
                Some("First edit")
            );
        }
    }

    #[test]
    fn deleted_target_does_not_block_another_meetings_history() {
        for (redo, bookmark) in [(false, false), (true, false), (false, true), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let lib = Library::open(dir.path()).unwrap();
            let config = Config::default();
            let now = broscribe_core::schema::now();
            let mut a = Meeting::new(MeetingId::parse("m-0000a1").unwrap(), Source::Import, now);
            a.processing.status = ProcessingStatus::Done;
            let mut b = a.clone();
            b.id = MeetingId::parse("m-0000b1").unwrap();
            b.duration_s = 5.0;
            for n in [1, 2] {
                let speaker = SpeakerId::new(n).unwrap();
                b.speakers.push(Speaker::new(speaker, "t0"));
                b.segments.push(
                    serde_json::from_value(json!({
                        "id": n, "track": "t0", "speaker": speaker,
                        "start": n, "end": n + 1, "text": "Synthetic line."
                    }))
                    .unwrap(),
                );
            }
            lib.write(|tx| {
                for meeting in [&a, &b] {
                    tx.create_meeting_dir(meeting)?;
                    tx.save_meeting(meeting)?;
                }
                Ok(())
            })
            .unwrap();
            let (mut undo, mut redos) = (Vec::new(), Vec::new());
            let mut apply = |request| {
                session_command(
                    &lib,
                    &config,
                    serde_json::from_value(request).unwrap(),
                    &mut undo,
                    &mut redos,
                    CLI_UNDO_LIMIT,
                    || Ok(()),
                )
            };
            let rename = json!({"action":"rename", "meeting":a.id, "title":"Updated"});
            let (edit, stale) = if bookmark {
                let mark = json!({"action":"bookmark", "meeting":b.id, "at_s":1});
                (mark, "bookmark_changed")
            } else {
                let merge = json!({"action":"merge_transcript_lines", "meeting":b.id,
                    "into":[ops::segment_fingerprint(&b.segments[0])],
                    "from":[ops::segment_fingerprint(&b.segments[1])]});
                (merge, "identity_edit_changed")
            };
            if redo {
                apply(edit).unwrap();
                apply(rename).unwrap();
                apply(json!({"action":"undo"})).unwrap();
                apply(json!({"action":"undo"})).unwrap();
            } else {
                apply(rename).unwrap();
                apply(edit).unwrap();
            }

            let step = json!({"action": if redo { "redo" } else { "undo" }});
            let path = lib.meeting_dir(&b.id).unwrap();
            // An unreadable record is retryable. A deleted one is obsolete.
            std::fs::write(path.join("meeting.json"), b"{").unwrap();
            assert_ne!(apply(step.clone()).unwrap_err().code(), stale);
            std::fs::remove_dir_all(path).unwrap();
            assert_eq!(apply(step.clone()).unwrap_err().code(), stale);
            apply(step).unwrap();
            assert_eq!(
                lib.load_meeting(&a.id).unwrap().title.as_deref(),
                redo.then_some("Updated")
            );
        }
    }

    #[test]
    fn identity_edit_session_accepts_undo_and_redo_as_separate_requests() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let config = Config::default();
        let id = MeetingId::parse("m-0000a1").unwrap();
        let mut meeting = Meeting::new(id.clone(), Source::Import, broscribe_core::schema::now());
        meeting.processing.status = ProcessingStatus::Done;
        for number in [1, 2] {
            meeting
                .speakers
                .push(Speaker::new(SpeakerId::new(number).unwrap(), "t0"));
        }
        lib.write(|tx| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let mut undo = Vec::new();
        let mut redo = Vec::new();
        for (request, groups) in [
            (
                r#"{"action":"group","meeting":"m-0000a1","kept":"S1","members":["S2"]}"#,
                1,
            ),
            (r#"{"action":"undo"}"#, 0),
            (r#"{"action":"redo"}"#, 1),
        ] {
            session_command(
                &lib,
                &config,
                serde_json::from_str(request).unwrap(),
                &mut undo,
                &mut redo,
                CLI_UNDO_LIMIT,
                || Ok(()),
            )
            .unwrap();
            assert_eq!(lib.load_meeting(&id).unwrap().speaker_groups.len(), groups);
        }
    }
    #[test]
    fn parity_session_replays_meeting_and_action_edits() {
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let config = Config::default();
        let id = MeetingId::parse("m-0000a2").unwrap();
        let now = broscribe_core::schema::now();
        let mut meeting = Meeting::new(id.clone(), Source::Import, now);
        meeting.processing.status = ProcessingStatus::Done;
        meeting.title = Some("Synthetic former title".into());
        meeting.duration_s = 5.0;
        meeting
            .speakers
            .push(Speaker::new(SpeakerId::new(1).unwrap(), "t0"));
        let segment = broscribe_core::schema::Segment {
            original_text: None,
            id: 1,
            track: "t0".into(),
            speaker: Some(SpeakerId::new(1).unwrap()),
            start: 1.0,
            end: 2.0,
            text: "Synthetic line.".into(),
            words: Vec::new(),
            speech_overlap: Vec::new(),
        };
        let fingerprint = ops::segment_fingerprint(&segment);
        meeting.segments.push(segment);
        let enrichment = serde_json::json!({
            "provider":"synthetic", "created_at":now, "summary":"Synthetic summary",
            "actions": [{"id":"a-synthetic","text":"Synthetic task"}]
        });
        meeting.enrichment = Some(serde_json::from_value(enrichment).unwrap());
        let person = broscribe_core::schema::Person::new(
            broscribe_core::PersonId::parse("p-0000a2").unwrap(),
            "Synthetic Owner",
        );
        lib.write(|tx| {
            tx.save_person(&person)?;
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)
        })
        .unwrap();
        let mut undo = Vec::new();
        let mut redo = Vec::new();
        let mut apply = |request| {
            session_command(
                &lib,
                &config,
                serde_json::from_value(request).unwrap(),
                &mut undo,
                &mut redo,
                CLI_UNDO_LIMIT,
                || Ok(()),
            )
            .unwrap()
        };
        let changes = [
            json!({"action":"rename","meeting":id,"title":"Synthetic corrected title"}),
            json!({"action":"tags","meeting":id,"add":["synthetic-tag"]}),
            json!({"action":"attribute_lines","meeting":id,"fingerprints":[fingerprint],"person":person.id}),
            json!({"action":"action_status","meeting":id,"id":"a-synthetic","status":"done"}),
            json!({"action":"edit_action","meeting":id,"id":"a-synthetic","edit":{"owner":person.id,"due":"2026-12-31"}}),
            json!({"action":"speaker_review","meeting":id,"speaker":"S1","dismiss":true}),
        ];
        for change in &changes {
            apply(change.clone());
        }
        let expected = lib.load_meeting(&id).unwrap();
        assert_eq!(expected.title.as_deref(), Some("Synthetic corrected title"));
        assert_eq!(
            expected.enrichment.as_ref().unwrap().actions[0].status,
            broscribe_core::schema::ActionStatus::Done
        );
        for _ in &changes {
            apply(json!({"action":"undo"}));
        }
        let undone = lib.load_meeting(&id).unwrap();
        assert_eq!(undone.title, meeting.title);
        assert_eq!(undone.tags, meeting.tags);
        assert_eq!(undone.utterance_people, meeting.utterance_people);
        assert_eq!(
            undone.enrichment.unwrap().actions,
            meeting.enrichment.unwrap().actions
        );
        for _ in &changes {
            apply(json!({"action":"redo"}));
        }
        let redone = lib.load_meeting(&id).unwrap();
        assert_eq!(redone.title, expected.title);
        assert_eq!(redone.tags, expected.tags);
        assert_eq!(redone.utterance_people, expected.utterance_people);
        assert_eq!(
            redone.enrichment.as_ref().unwrap().actions,
            expected.enrichment.as_ref().unwrap().actions
        );
        assert!(ops::review_dismissed(&redone, SpeakerId::new(1).unwrap()));
    }

    #[test]
    fn parity_session_replays_unconfirm_sample_removal_and_kept_actions() {
        use broscribe_core::schema::{
            Assignment, Centroid, Person, Strength, Voiceprint, VoiceprintKind, VoiceprintSource,
            encode_vector,
        };

        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path()).unwrap();
        let config = Config::default();
        let model = config.profile.speaker_embedding.clone();
        let now = broscribe_core::schema::now();
        let person = Person::new(
            broscribe_core::PersonId::parse("p-0000b1").unwrap(),
            "Ana Synthetic",
        );
        let sid = SpeakerId::new(1).unwrap();
        let mid_outlier = MeetingId::parse("m-0000b1").unwrap();
        lib.write(|tx| tx.save_person(&person)).unwrap();
        for (mid_str, vec) in [
            ("m-0000b1", [0.0_f32, 1.0]),
            ("m-0000b2", [1.0_f32, 0.0]),
            ("m-0000b3", [1.0_f32, 0.0]),
            ("m-0000b4", [1.0_f32, 0.0]),
        ] {
            let mid = MeetingId::parse(mid_str).unwrap();
            let mut m = Meeting::new(mid.clone(), Source::Import, now);
            m.processing.status = ProcessingStatus::Done;
            m.duration_s = 12.0;
            let mut sp = Speaker::new(sid, "t0");
            sp.talk_s = 10.0;
            sp.centroid = Some(Centroid {
                model: model.clone(),
                dim: 2,
                vector_b64: encode_vector(&vec),
                n_turns: 1,
                ranges: Vec::new(),
            });
            m.speakers.push(sp);
            lib.write(|tx| {
                tx.create_meeting_dir(&m)?;
                tx.save_meeting(&m)
            })
            .unwrap();
            ops::with_index(&lib, |tx, index| {
                ops::name_speaker(tx, index, &mid, sid, person.id.as_str(), Vec::new(), &model)
            })
            .unwrap();
        }
        // Add a standalone outlier enrollment sample to exercise remove_sample -> undo -> redo.
        lib.write(|tx| {
            tx.upsert_voiceprints(
                &person.id,
                vec![Voiceprint {
                    id: "vp-session-enroll".into(),
                    model: model.clone(),
                    dim: 2,
                    vector_b64: encode_vector(&[0.0, 1.0]),
                    source: VoiceprintSource {
                        kind: VoiceprintKind::Enrollment,
                        meeting_id: None,
                        sha256: Some("ee".repeat(32)),
                        start: 0.0,
                        end: 4.0,
                        ranges: Vec::new(),
                        speaker_id: None,
                        speaker_track: None,
                        speaker_namespace: String::new(),
                        line: None,
                    },
                    device: None,
                    strength: Strength::Confirmed,
                    created_at: now,
                }],
            )
        })
        .unwrap();

        let mut undo = Vec::new();
        let mut redo = Vec::new();
        let mut apply = |request: serde_json::Value| {
            session_command(
                &lib,
                &config,
                serde_json::from_value(request).unwrap(),
                &mut undo,
                &mut redo,
                CLI_UNDO_LIMIT,
                || Ok(()),
            )
            .unwrap()
        };

        // 1. Keep sample -> reopen sample -> undo -> redo.
        let checks = ops::identity_checks(&lib, Some(&person.id), &config).unwrap();
        let outlier = checks
            .sample_outliers
            .iter()
            .find(|s| s.sample_id == "vp-session-enroll")
            .unwrap();
        apply(json!({
            "action": "keep_sample",
            "decision": outlier.decision(),
        }));
        assert_eq!(
            ops::identity_checks(&lib, Some(&person.id), &config)
                .unwrap()
                .kept_sample_outliers
                .len(),
            1
        );
        apply(json!({
            "action": "reopen_sample",
            "person": person.id,
            "sample_id": "vp-session-enroll",
        }));
        assert!(
            ops::identity_checks(&lib, Some(&person.id), &config)
                .unwrap()
                .kept_sample_outliers
                .is_empty()
        );
        apply(json!({"action": "undo"}));
        assert_eq!(
            ops::identity_checks(&lib, Some(&person.id), &config)
                .unwrap()
                .kept_sample_outliers
                .len(),
            1
        );
        apply(json!({"action": "redo"}));
        assert!(
            ops::identity_checks(&lib, Some(&person.id), &config)
                .unwrap()
                .kept_sample_outliers
                .is_empty()
        );

        // 2. Remove enrollment sample -> undo restores it -> redo removes it again.
        apply(json!({
            "action": "remove_sample",
            "person": person.id,
            "sample_id": "vp-session-enroll",
        }));
        assert!(
            !lib.load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.id == "vp-session-enroll")
        );
        apply(json!({"action": "undo"}));
        assert!(
            lib.load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.id == "vp-session-enroll")
        );
        apply(json!({"action": "redo"}));
        assert!(
            !lib.load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.id == "vp-session-enroll")
        );

        // 3. Unconfirm speaker -> undo restores confirmation and sample -> redo unconfirms again.
        let loaded = lib.load_meeting(&mid_outlier).unwrap();
        let fence = ops::SpeakerFence::of(&loaded);
        let rev = ops::speaker_revision(&loaded, loaded.speaker(sid).unwrap());
        apply(json!({
            "action": "unconfirm",
            "meeting": mid_outlier,
            "speaker": "S1",
            "person": person.id,
            "fence": fence,
            "revision": rev,
        }));
        assert_eq!(
            lib.load_meeting(&mid_outlier)
                .unwrap()
                .speaker(sid)
                .unwrap()
                .assignment,
            Assignment::None
        );
        apply(json!({"action": "undo"}));
        assert_eq!(
            lib.load_meeting(&mid_outlier)
                .unwrap()
                .speaker(sid)
                .unwrap()
                .assignment,
            Assignment::Confirmed
        );
        assert!(
            lib.load_voiceprints(&person.id)
                .unwrap()
                .embeddings
                .iter()
                .any(|e| e.source.meeting_id.as_ref() == Some(&mid_outlier))
        );
        apply(json!({"action": "redo"}));
        assert_eq!(
            lib.load_meeting(&mid_outlier)
                .unwrap()
                .speaker(sid)
                .unwrap()
                .assignment,
            Assignment::None
        );
    }

    #[test]
    fn identify_and_session_identify_apply_scoped_recording_retention() {
        use broscribe_core::config::Retention;
        use broscribe_core::ledger::{self, Kind, Owner};
        use broscribe_core::schema::{
            Centroid, Handling, Recording, RecordingState, Segment, sha256_hex,
        };

        for via_session in [false, true] {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            let deps = crate::Deps::fake(root);
            let paths =
                broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None)
                    .unwrap();
            let mut config = Config::default();
            config.retention = Retention::DeleteImmediately {
                wait_until_named: true,
            };
            config.save(&paths.data_dir).unwrap();

            let lib = Library::open(&paths.default_library_dir).unwrap();
            let model = config.profile.speaker_embedding.clone();
            let now = broscribe_core::schema::now();
            let centroid = Centroid::new(model.clone(), &[1.0, 0.0, 0.0, 0.0], 1);
            let mut audios = Vec::new();
            let mut ids = Vec::new();
            for suffix in ["c1", "c2"] {
                let id = MeetingId::parse(&format!("m-0000{suffix}")).unwrap();
                let mut m = Meeting::new(id.clone(), Source::Import, now);
                m.processing.status = ProcessingStatus::Done;
                m.duration_s = 12.0;
                let sid = SpeakerId::new(1).unwrap();
                let mut sp = Speaker::new(sid, "t0");
                sp.talk_s = 10.0;
                sp.centroid = Some(centroid.clone());
                m.speakers.push(sp);
                m.segments.push(Segment {
                    id: 1,
                    track: "t0".into(),
                    speaker: Some(sid),
                    start: 0.0,
                    end: 1.0,
                    text: "Synthetic voice sample.".into(),
                    original_text: None,
                    words: Vec::new(),
                    speech_overlap: Vec::new(),
                });
                let bytes = format!("synthetic-audio-{suffix}").into_bytes();
                let sha = sha256_hex(&bytes);
                m.recording = Some(Recording {
                    path: std::path::PathBuf::from("audio.m4a"),
                    handling: Handling::Copy,
                    original_path: None,
                    sha256: sha,
                    source_sha256: None,
                    bytes: bytes.len() as u64,
                    sources: Vec::new(),
                    state: RecordingState::Available,
                    retention_override: None,
                    delete_after: None,
                });
                let dir = lib
                    .write(|tx| {
                        let dir = tx.create_meeting_dir(&m)?;
                        let audio = dir.join("audio.m4a");
                        std::fs::write(&audio, &bytes).unwrap();
                        ledger::Store::library(tx.root()).record(
                            &Owner::Meeting(id.clone()),
                            &audio,
                            Kind::Recording,
                        )?;
                        tx.save_meeting(&m)?;
                        broscribe_core::index::Index::open(tx.root())?.upsert_meeting(tx, &m)?;
                        Ok(dir)
                    })
                    .unwrap();
                audios.push(dir.join("audio.m4a"));
                ids.push(id);
            }

            let review = snapshot(&lib, &config).unwrap();
            let group = review["identification"]
                .as_array()
                .unwrap()
                .first()
                .expect("two matching voices form a review group");
            let occurrences: Vec<ops::IdentityOccurrence> =
                serde_json::from_value(group["occurrences"].clone()).unwrap();
            assert_eq!(occurrences.len(), 2);
            let batch = ops::IdentifyBatch {
                person: "Synthetic Named".into(),
                occurrences,
            };

            let mut out = Vec::new();
            let mut err = Vec::new();
            Ctx::scoped(
                &deps,
                true,
                None,
                paths.clone(),
                None,
                &mut out,
                &mut err,
                |ctx| {
                    if via_session {
                        let mut history = EditHistory::default();
                        apply_session_command(
                            ctx,
                            &lib,
                            &config,
                            SessionCommand::Identify { spec: batch },
                            &mut history,
                            CLI_UNDO_LIMIT,
                        )
                        .unwrap();
                    } else {
                        identify(ctx, batch).unwrap();
                    }
                },
            );

            for (id, audio) in ids.iter().zip(&audios) {
                assert!(
                    !audio.exists(),
                    "via_session={via_session}: recording for {id} should be deleted by retention"
                );
                assert_eq!(
                    lib.load_meeting(id).unwrap().recording.unwrap().state,
                    RecordingState::Deleted,
                    "via_session={via_session}: {id}"
                );
            }
        }
    }
}
