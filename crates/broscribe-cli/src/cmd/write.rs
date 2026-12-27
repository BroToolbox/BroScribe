//! Write commands: speakers, tags, forget, people edit and its undo, index
//! rebuild. Each takes the library lock once through [`ops::with_index`];
//! embeddings are computed before the lock.

use std::io::Write;
use std::path::{Path, PathBuf};

use broscribe_core::config::Config;
use broscribe_core::index::Index;
use broscribe_core::live_identity::{self, LiveReviewMeeting};
use broscribe_core::ops::{self, SpeakerState};
use broscribe_core::publication::TranscriptRevision;
use broscribe_core::render::{NameStyle, PeopleLookup, format_hms};
use broscribe_core::schema::{Assignment, GroupOrigin, RecordingState};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, SpeakerId};
use broscribe_integrations::{IntegrationError, IntegrationId};
use broscribe_pipeline::vectors::indexed_publications;
use serde_json::{Value, json};

use super::{meeting_id, speaker_id};
use crate::args::split_tag_changes;
use crate::cli::{ForgetArgs, KeepLine, PeopleEditArgs, SpeakersCmd};
use crate::{Ctx, to_value};

/// `people forget` / `people forget-voice`. Neither has an Undo.
pub(super) fn forget(ctx: &mut Ctx<'_>, args: ForgetArgs, voice_only: bool) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let person = &args.person;
    if args.dry_run || !args.yes {
        let value = forget_preview(&lib, ctx.data_dir(), person, voice_only)?;
        return ctx.emit(value.clone(), |out| {
            for (heading, key) in [("Goes", "goes"), ("Changes", "changes"), ("Stays", "stays")] {
                writeln!(out, "{heading}")?;
                for line in value[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    writeln!(out, "  {line}")?;
                }
            }
            Ok(())
        });
    }
    let (outcome, value) = commit_forget(
        ctx,
        &lib,
        &config,
        broscribe_integrations::ForgetSubject::Reference(person),
        voice_only,
        || Ok(()),
    )?;
    ctx.emit(value, |out| {
        if outcome.is_pending() {
            writeln!(out, "Still pending. Try again after restoring access to the queued hints.")?;
        } else if voice_only {
            writeln!(out, "Forgot the voice of {}.", outcome.person_id)?;
        } else {
            writeln!(out, "Forgot {}.", outcome.person_id)?;
        }
        writeln!(
            out,
            "voiceprints deleted: {}; meetings changed: {}; speakers changed: {}; queued hints removed: {}",
            if outcome.voiceprints_deleted { "yes" } else { "no" },
            outcome.meetings_changed.len(),
            outcome.speakers_changed,
            outcome.hints_removed
        )?;
        for reason in &outcome.hints_unscrubbed {
            writeln!(
                out,
                "Not scrubbed ({reason}): imports will not use it; fix access to it and run the \
                 forget again to remove it."
            )?;
        }
        if !outcome.left_in_place.is_empty() {
            let details = broscribe_core::cleanup::LeftItem::details(&outcome.left_in_place);
            writeln!(out, "Left in place:\n{details}")?;
        }
        Ok(())
    })
}

pub(super) fn commit_forget(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    config: &Config,
    subject: broscribe_integrations::ForgetSubject<'_>,
    voice_only: bool,
    check: impl FnOnce() -> Result<()>,
) -> Result<(ops::ForgetOutcome, Value)> {
    let (outcome, publications) = broscribe_integrations::with_forget(
        lib,
        ctx.data_dir(),
        subject,
        voice_only,
        check,
        |tx, index, outcome| {
            let publications = indexed_publications(tx, index, &outcome.meetings_changed)?;
            Ok((outcome, publications))
        },
    )?;
    let mut value = broscribe_integrations::forget_result(&outcome, voice_only)?;
    // Removed names and line corrections can merge windows: embed the new ones.
    if !outcome.meetings_changed.is_empty()
        && let Err(e) = super::refresh_vectors(ctx, lib, config, &publications)
    {
        ctx.note(format!("note: search vectors not updated: {e}"));
        value["vectors_error"] = json!(e.code());
    }
    // Forgetting invalidates what other speakers were matched against: core
    // requested a recheck for each model that knew the voice.
    let agent_notified = !outcome.learning.is_empty() && super::kick_recheck(ctx);
    value["agent_notified"] = json!(agent_notified);
    Ok((outcome, value))
}

pub(crate) fn forget_preview(
    lib: &Library,
    data_dir: &Path,
    person: &str,
    voice_only: bool,
) -> Result<Value> {
    let plan = broscribe_integrations::preview_forget(lib, data_dir, person, voice_only)?;
    let mut goes = vec![format!("{} voice sample(s)", plan.voice_samples)];
    if plan.kept_readings > 0 {
        goes.push(format!("{} kept voice reading(s)", plan.kept_readings));
    }
    let mut changes = Vec::new();
    let mut stays = vec!["Meetings, transcripts and recordings".to_owned()];
    if voice_only {
        goes.push("Stored voice data for speakers named as this person".to_owned());
        changes.push("BroScribe stops recognising this voice until it learns it again".to_owned());
        stays.push("The person, their notes and saved speaker names".to_owned());
    } else {
        goes.push("The person, their notes and any cached directory photos".to_owned());
        if plan.manual_actions > 0 {
            changes.push(format!(
                "{} manual action(s) will be kept without an owner",
                plan.manual_actions
            ));
        }
        if plan.named_meetings > 0 {
            changes.push(format!(
                "Their speakers become unnamed in {} meeting(s)",
                plan.named_meetings
            ));
        }
        changes.push(
            "Their name is removed from linked participant lists and line corrections".to_owned(),
        );
    }
    if !plan.left_in_place.is_empty() {
        stays.push(format!(
            "{} copied meeting folder(s) that may still hold this person's data",
            plan.left_in_place.len()
        ));
    }
    if plan.is_self {
        stays.push("The microphone track still marks your lines as Me".to_owned());
    }
    Ok(
        json!({ "dry_run": true, "voice_only": voice_only, "plan": plan, "goes": goes, "changes": changes, "stays": stays }),
    )
}

pub(super) fn tag(ctx: &mut Ctx<'_>, meeting: &str, changes: &[String]) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let (add, remove) = split_tag_changes(changes);
    let tags = ops::with_index(&lib, |tx, index| ops::tag(tx, index, &id, &add, &remove))?;
    ctx.emit(json!({ "meeting_id": id, "tags": tags }), |out| {
        if tags.is_empty() {
            writeln!(out, "{id}: no tags")
        } else {
            writeln!(out, "{id}: {}", tags.join(", "))
        }
    })
}

/// `transcript attribute --fingerprints-stdin` input: the segments as the
/// caller saw them, so the core's stale check applies to that view, and the
/// person (kept out of argv); `person` is omitted with `--clear`. `fence`
/// (optional) is the speakers as the caller saw them: the line is refused
/// once the meeting was reanalysed or its speakers regrouped.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FingerprintsStdin {
    fingerprints: Vec<FingerprintIn>,
    /// The meeting editor requests only this line's undo values.
    #[serde(default)]
    history: bool,
    #[serde(default)]
    person: Option<String>,
    #[serde(default)]
    fence: Option<ops::SpeakerFence>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FingerprintIn {
    track: String,
    start: f64,
    end: f64,
    text_sha256: String,
}

/// `transcript attribute <meeting> (--segment <id>… (--person <p> | --clear)
/// | --fingerprints-stdin [--clear])`: a line correction (design §6.4). With
/// `--segment`, the segments' fingerprints are taken under the library
/// lock; with `--fingerprints-stdin` they (and the person) are the caller's
/// (the app's view). Either way a transcript that changed meanwhile is
/// refused rather than misattributed. Speakers, voiceprints and the queue
/// stay as they are; search vectors of the changed windows are refreshed.
pub(super) fn attribute(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    segments: &[u32],
    fingerprints_stdin: bool,
    person: Option<String>,
    clear: bool,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let (given, person, fence, history) = if fingerprints_stdin {
        let input: FingerprintsStdin = ctx.input_json("transcript attribute")?;
        let person = match (input.person, clear) {
            (Some(_), true) => {
                return Err(Error::InvalidInput(
                    "give `person` on stdin or --clear, not both".into(),
                ));
            }
            (None, false) => {
                return Err(Error::InvalidInput(
                    "give `person` on stdin, or --clear".into(),
                ));
            }
            (person, _) => person,
        };
        let fingerprints: Vec<ops::SegmentFingerprint> = input
            .fingerprints
            .into_iter()
            .map(|f| ops::SegmentFingerprint {
                track: f.track,
                start: f.start,
                end: f.end,
                text_sha256: f.text_sha256,
            })
            .collect();
        (Some(fingerprints), person, input.fence, input.history)
    } else {
        (None, person.filter(|_| !clear), None, false)
    };
    let mut wanted = segments.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    let (updated, fingerprints, changed, publication, history) = ops::with_index_checked(
        &lib,
        || ctx.check_request_cancelled(),
        |tx, index| {
            let before = tx.load_meeting(&id)?;
            if let Some(fence) = &fence {
                ops::check_speaker_fence(&before, fence)?;
            }
            let fingerprints = match &given {
                Some(f) => f.clone(),
                None => wanted
                    .iter()
                    .map(|seg| {
                        before
                            .segments
                            .iter()
                            .find(|s| s.id == *seg)
                            .map(ops::segment_fingerprint)
                            .ok_or_else(|| {
                                Error::InvalidInput(format!(
                                    "segment {seg} is not in {id}; the transcript changed; reload"
                                ))
                            })
                    })
                    .collect::<Result<Vec<_>>>()?,
            };
            let updated = ops::set_utterance_people(
                tx,
                index,
                &id,
                &fingerprints,
                person.as_deref(),
                &config.profile.speaker_embedding,
            )?;
            let changed = updated != before;
            let publication = TranscriptRevision::capture(&updated)?;
            let history = history.then(|| {
                [&before, &updated].map(|meeting| {
                    meeting
                        .utterance_people
                        .iter()
                        .filter(|line| fingerprints.contains(&ops::SegmentFingerprint::from(*line)))
                        .cloned()
                        .collect::<Vec<_>>()
                })
            });
            Ok((updated, fingerprints, changed, publication, history))
        },
    )?;
    if changed {
        super::after_identity(ctx, &lib, &config, std::slice::from_ref(&publication));
    }
    let _ = super::kick_agent(ctx);
    // The segments the fingerprints name now (the same IDs for --segment).
    let ids: Vec<u32> = updated
        .segments
        .iter()
        .filter(|s| fingerprints.contains(&ops::segment_fingerprint(s)))
        .map(|s| s.id)
        .collect();
    let person_id = person.as_ref().and_then(|_| {
        let first = ids.first()?;
        ops::effective_attribution(&updated)
            .into_iter()
            .find(|a| a.segment_id == *first && a.line)?
            .person_id
    });
    // The JSON replies here and in `speakers reject` name nobody.
    let name = person_id.as_ref().filter(|_| !ctx.json).and_then(|p| {
        let people = lib.people_lookup_for_ids([p]).ok()?;
        people.display_name(p).map(str::to_owned)
    });
    let list = ids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let mut reply = json!({ "meeting_id": id, "segments": ids, "person_id": person_id });
    if let Some(history) = history {
        reply["history"] = to_value(&history)?;
    }
    ctx.emit(reply, |out| match (&person_id, &name) {
        (Some(p), name) => writeln!(
            out,
            "{id}: segment(s) {list} now attributed to {}",
            name.as_deref().unwrap_or(p.as_str())
        ),
        (None, _) => writeln!(
            out,
            "{id}: segment(s) {list} show their speaker's name again"
        ),
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct EditTranscriptSpecStdin {
    #[serde(default)]
    edits: Vec<ops::SegmentTextEdit>,
    #[serde(default)]
    restore: Vec<ops::SegmentFingerprint>,
    #[serde(default)]
    fence: Option<ops::SpeakerFence>,
}

pub(super) fn apply_transcript_text_spec(
    tx: &mut broscribe_core::WriteTx<'_>,
    index: &mut broscribe_core::index::Index,
    id: &broscribe_core::MeetingId,
    edits: &[ops::SegmentTextEdit],
    restore: &[ops::SegmentFingerprint],
    fence: Option<&ops::SpeakerFence>,
    model: Option<&str>,
) -> Result<ops::EditTextOutcome> {
    ops::apply_transcript_text_edits(tx, index, id, edits, restore, fence, model)
}

/// `transcript edit <meeting> (--segment <id> (--text-stdin | --restore) | --spec-stdin)`:
/// correct saved transcript text or restore original ASR text. Text never passes in argv.
pub(super) fn edit_transcript(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    segment: Option<u32>,
    text_stdin: bool,
    restore: bool,
    spec_stdin: bool,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let model = config.profile.speaker_embedding.clone();

    enum Request {
        Spec {
            edits: Vec<ops::SegmentTextEdit>,
            restore: Vec<ops::SegmentFingerprint>,
            fence: Option<ops::SpeakerFence>,
        },
        SegmentText(u32, String),
        SegmentRestore(u32),
    }

    let request = if spec_stdin {
        let spec: EditTranscriptSpecStdin = ctx.input_json("transcript edit")?;
        if spec.edits.is_empty() && spec.restore.is_empty() {
            return Err(Error::InvalidInput(
                "give at least one entry in `edits` or `restore`".into(),
            ));
        }
        Request::Spec {
            edits: spec.edits,
            restore: spec.restore,
            fence: spec.fence,
        }
    } else if text_stdin {
        let seg_id = segment
            .ok_or_else(|| Error::InvalidInput("give --segment with --text-stdin".into()))?;
        let bytes = ctx.input_bytes("transcript text", ops::MAX_SEGMENT_TEXT_BYTES as u64)?;
        if bytes.len() > ops::MAX_SEGMENT_TEXT_BYTES {
            return Err(Error::InvalidInput(format!(
                "Transcript text is too long (at most {} bytes).",
                ops::MAX_SEGMENT_TEXT_BYTES
            )));
        }
        let raw = String::from_utf8(bytes)
            .map_err(|_| Error::InvalidInput("Transcript text must be valid UTF-8.".into()))?;
        let text = ops::validate_transcript_text(&raw)?;
        Request::SegmentText(seg_id, text)
    } else if restore {
        let seg_id =
            segment.ok_or_else(|| Error::InvalidInput("give --segment with --restore".into()))?;
        Request::SegmentRestore(seg_id)
    } else {
        return Err(Error::InvalidInput(
            "give --text-stdin, --restore or --spec-stdin".into(),
        ));
    };

    let is_restore = match &request {
        Request::SegmentRestore(_) => true,
        Request::Spec { edits, restore, .. } => edits.is_empty() && !restore.is_empty(),
        Request::SegmentText(_, _) => false,
    };
    let (mut outcome, publication) = ops::with_index_checked(
        &lib,
        || ctx.check_request_cancelled(),
        |tx, index| {
            let outcome = match &request {
                Request::Spec {
                    edits,
                    restore,
                    fence,
                } => apply_transcript_text_spec(
                    tx,
                    index,
                    &id,
                    edits,
                    restore,
                    fence.as_ref(),
                    Some(&model),
                )?,
                Request::SegmentText(seg_id, text) => {
                    let before = tx.load_meeting(&id)?;
                    let seg = before
                        .segments
                        .iter()
                        .find(|s| s.id == *seg_id)
                        .ok_or_else(|| {
                            Error::InvalidInput(format!(
                                "segment {seg_id} is not in {id}; the transcript changed; reload"
                            ))
                        })?;
                    let edit = ops::SegmentTextEdit {
                        fingerprint: ops::segment_fingerprint(seg),
                        text: text.clone(),
                    };
                    ops::edit_transcript_text(tx, index, &id, &[edit], None, Some(&model))?
                }
                Request::SegmentRestore(seg_id) => {
                    let before = tx.load_meeting(&id)?;
                    let seg = before
                        .segments
                        .iter()
                        .find(|s| s.id == *seg_id)
                        .ok_or_else(|| {
                            Error::InvalidInput(format!(
                                "segment {seg_id} is not in {id}; the transcript changed; reload"
                            ))
                        })?;
                    let fp = ops::segment_fingerprint(seg);
                    ops::restore_transcript_text(tx, index, &id, &[fp], None, Some(&model))?
                }
            };
            let after = tx.load_meeting(&id)?;
            let publication = TranscriptRevision::capture(&after)?;
            Ok((outcome, publication))
        },
    )?;

    if outcome.changed {
        let warnings = &mut outcome.followup_warnings;
        transcript_followups(ctx, &lib, &config, &publication, "edit", warnings);
    }

    let list = outcome
        .segments
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let mut value = to_value(&outcome)?;
    value["restored"] = json!(is_restore);
    ctx.emit(value, |out| {
        if !outcome.changed {
            writeln!(out, "{id}: no transcript text changed")
        } else if is_restore {
            writeln!(out, "{id}: restored original text for segment(s) {list}")
        } else {
            writeln!(out, "{id}: updated transcript text for segment(s) {list}")
        }
    })
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceSpec {
    find: String,
    replace: String,
    whole_words: Option<bool>,
}

pub(super) fn replacement_value(id: &MeetingId, plan: &ops::TextReplacement) -> Value {
    let mut value = json!({ "meeting_id": id, "matches": plan.replaced, "skipped": plan.skipped });
    if !plan.followup_warnings.is_empty() {
        value["followup_warnings"] = json!(plan.followup_warnings);
    }
    value
}

/// What a replacement would correct, and the revision to apply it at.
pub(crate) fn replacement_preview(
    lib: &Library,
    id: &MeetingId,
    find: &str,
    replace: &str,
    whole_words: bool,
) -> Result<Value> {
    let meeting = lib.load_meeting(id)?;
    let plan = ops::plan_meeting_replacement(&meeting, find, replace, whole_words)?;
    let mut value = replacement_value(id, &plan);
    value["preview"] = json!(true);
    value["revision"] = json!(plan.revision(&meeting)?);
    Ok(value)
}

/// `transcript replace <meeting> --spec-stdin [--dry-run | --expect <revision>]`:
/// correct a word in the whole transcript. Neither text passes in argv.
pub(super) fn replace_transcript(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    dry_run: bool,
    expect: Option<&str>,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let spec: ReplaceSpec = ctx.input_json("transcript replace")?;
    let whole_words = spec.whole_words.unwrap_or(true);
    let value = if dry_run {
        replacement_preview(&lib, &id, &spec.find, &spec.replace, whole_words)?
    } else {
        let (mut plan, publication) = ops::with_index_checked(
            &lib,
            || ctx.check_request_cancelled(),
            |tx, index| {
                let plan = ops::replace_transcript_text(
                    tx,
                    index,
                    &id,
                    &spec.find,
                    &spec.replace,
                    whole_words,
                    expect,
                    Some(&config.profile.speaker_embedding),
                )?;
                let publication = TranscriptRevision::capture(&tx.load_meeting(&id)?)?;
                Ok((plan, publication))
            },
        )?;
        if plan.replaced > 0 {
            let warnings = &mut plan.followup_warnings;
            transcript_followups(ctx, &lib, &config, &publication, "replacement", warnings);
        }
        replacement_value(&id, &plan)
    };
    let (matches, skipped) = (value["matches"].clone(), value["skipped"].clone());
    let revision = value["revision"].as_str().map(str::to_owned);
    ctx.emit(value, |out| {
        if let Some(revision) = revision {
            writeln!(out, "{id}: {matches} matches to correct, {skipped} skipped")?;
            writeln!(out, "Revision: {revision}")
        } else {
            writeln!(out, "{id}: corrected {matches} matches, {skipped} skipped")
        }
    })
}

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LineSplitSpec {
    pub fingerprints: Vec<ops::SegmentFingerprint>,
    pub word_index: usize,
    #[serde(default)]
    pub split_at_s: Option<f64>,
    #[serde(default)]
    pub speaker_id: Option<SpeakerId>,
    #[serde(default)]
    pub fence: Option<ops::SpeakerFence>,
}

#[derive(Clone, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum SplitStdin {
    Line(LineSplitSpec),
    Spec(ops::SplitSegmentSpec),
}

pub(super) fn resolve_split_stdin(
    meeting: &broscribe_core::schema::Meeting,
    input: &SplitStdin,
) -> Result<ops::SplitSegmentSpec> {
    match input {
        SplitStdin::Spec(spec) => Ok(spec.clone()),
        SplitStdin::Line(line) => {
            if let Some(fence) = &line.fence {
                ops::check_speaker_fence(meeting, fence)?;
            }
            if line.fingerprints.is_empty() {
                return Err(Error::InvalidInput(
                    "give at least one segment fingerprint to split".into(),
                ));
            }
            let mut seg_ids = Vec::with_capacity(line.fingerprints.len());
            for fp in &line.fingerprints {
                let seg = meeting
                    .segments
                    .iter()
                    .find(|s| ops::segment_fingerprint(s) == *fp)
                    .ok_or_else(|| {
                        Error::InvalidInput(
                            "the transcript changed since these lines were read; reload".into(),
                        )
                    })?;
                seg_ids.push(seg.id);
            }
            let target = match line.speaker_id {
                Some(speaker_id) => ops::SplitSpeakerTarget::Speaker { speaker_id },
                None => ops::SplitSpeakerTarget::NewSpeaker,
            };
            let mut spec = ops::plan_line_split(meeting, &seg_ids, line.word_index, target)?;
            if let Some(t) = line.split_at_s {
                let Some(point) = spec.split_segment.as_mut() else {
                    return Err(Error::InvalidInput(
                        "split_at_s applies only when splitting inside a segment".into(),
                    ));
                };
                point.split_at_s = Some(t);
            }
            spec.fence = line.fence.clone();
            Ok(spec)
        }
    }
}

/// `transcript split <meeting> (--segment <id> --at-word <n> [--at-seconds <f>] [--trailing <id>…] [--speaker <S#>] | --spec-stdin)`:
/// split a merged turn at a word boundary into a new or existing speaker.
#[allow(clippy::too_many_arguments)]
pub(super) fn split_transcript(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    segment: Option<u32>,
    at_word: Option<usize>,
    at_seconds: Option<f64>,
    trailing: &[u32],
    speaker: Option<&str>,
    spec_stdin: bool,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let model = config.profile.speaker_embedding.clone();

    let given_spec: Option<SplitStdin> = if spec_stdin {
        Some(ctx.input_json("transcript split")?)
    } else {
        None
    };
    let target_speaker = match speaker {
        Some(raw) => ops::SplitSpeakerTarget::Speaker {
            speaker_id: speaker_id(raw)?,
        },
        None => ops::SplitSpeakerTarget::NewSpeaker,
    };

    let (mut outcome, publication) = ops::with_index_checked(
        &lib,
        || ctx.check_request_cancelled(),
        |tx, index| {
            let spec = match &given_spec {
                Some(spec) => {
                    let before = tx.load_meeting(&id)?;
                    resolve_split_stdin(&before, spec)?
                }
                None => {
                    let seg_id = segment.ok_or_else(|| {
                        Error::InvalidInput("give --segment and --at-word, or --spec-stdin".into())
                    })?;
                    let word_index = at_word.ok_or_else(|| {
                        Error::InvalidInput("give --at-word with --segment".into())
                    })?;
                    let before = tx.load_meeting(&id)?;
                    let seg = before
                        .segments
                        .iter()
                        .find(|s| s.id == seg_id)
                        .ok_or_else(|| {
                            Error::InvalidInput(format!(
                                "segment {seg_id} is not in {id}; the transcript changed; reload"
                            ))
                        })?;
                    let mut trailing_fps = Vec::with_capacity(trailing.len());
                    for &tid in trailing {
                        let tseg = before
                            .segments
                            .iter()
                            .find(|s| s.id == tid)
                            .ok_or_else(|| {
                                Error::InvalidInput(format!(
                                    "trailing segment {tid} is not in {id}; the transcript changed; reload"
                                ))
                            })?;
                        trailing_fps.push(ops::segment_fingerprint(tseg));
                    }
                    ops::SplitSegmentSpec {
                        split_segment: Some(ops::SegmentSplitPoint {
                            fingerprint: ops::segment_fingerprint(seg),
                            word_index,
                            split_at_s: at_seconds,
                        }),
                        trailing_fingerprints: trailing_fps,
                        target: target_speaker.clone(),
                        fence: None,
                    }
                }
            };
            let outcome = ops::split_transcript_line(tx, index, &id, &spec, &model)?;
            let after = tx.load_meeting(&id)?;
            let publication = TranscriptRevision::capture(&after)?;
            Ok((outcome, publication))
        },
    )?;

    transcript_followups(
        ctx,
        &lib,
        &config,
        &publication,
        "split",
        &mut outcome.followup_warnings,
    );
    let needs_worker = outcome.reembed_queued
        || outcome.voiceprints_withdrawn > 0
        || outcome.followup_warnings.contains(&"voice_refresh_pending");
    let agent_notified = needs_worker && matches!(super::kick_agent(ctx), Ok(true));
    let mut value = to_value(&outcome)?;
    value["agent_notified"] = json!(agent_notified);
    let right_ids = outcome
        .right_segment_ids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    ctx.emit(value, |out| {
        writeln!(
            out,
            "{id}: split at {} -> {} (segment(s) {right_ids})",
            format_hms(outcome.split_at_s),
            outcome.new_speaker
        )
    })
}

fn transcript_followups(
    ctx: &mut Ctx<'_>,
    lib: &broscribe_core::Library,
    config: &broscribe_core::config::Config,
    publication: &TranscriptRevision,
    action: &str,
    warnings: &mut Vec<&'static str>,
) {
    if !super::after_identity(ctx, lib, config, std::slice::from_ref(publication)) {
        warnings.push("search_refresh_failed");
    }
    note_followups(ctx, &format!("Transcript {action}"), warnings);
}

/// Says that `edit` was saved, once for each follow-up that failed.
pub(super) fn note_followups(ctx: &mut Ctx<'_>, edit: &str, warnings: &[&'static str]) {
    for warning in warnings {
        let detail = match *warning {
            "voice_refresh_pending" => {
                "Voice confirmation will retry during recording maintenance."
            }
            "search_refresh_failed" => "Search may be out of date.",
            "meeting_save_incomplete" => {
                "The meeting was updated, but the save did not finish. Check the library before closing."
            }
            _ => "The library index could not be refreshed.",
        };
        ctx.note(format!("{edit} saved. {detail}"));
    }
}

/// `transcript merge --spec-stdin`: the core spec, or one line moved `from`
/// into the speaker of the adjacent line `into`.
#[derive(Clone, serde::Deserialize)]
#[serde(untagged)]
pub(super) enum MergeStdin {
    Spec(ops::MergeLinesSpec),
    Into(IntoLine),
}

#[derive(Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct IntoLine {
    pub into: Vec<ops::SegmentFingerprint>,
    pub from: Vec<ops::SegmentFingerprint>,
    #[serde(default)]
    pub into_person: Option<PersonId>,
    #[serde(default)]
    pub from_person: Option<PersonId>,
    #[serde(default)]
    pub speaker_revisions: std::collections::BTreeMap<SpeakerId, String>,
    #[serde(default)]
    pub fence: Option<ops::SpeakerFence>,
}

impl MergeStdin {
    pub(super) fn into_spec(
        self,
        meeting: &broscribe_core::schema::Meeting,
    ) -> ops::MergeLinesSpec {
        match self {
            Self::Spec(spec) => spec,
            Self::Into(line) => ops::MergeLinesSpec::joining_in(
                meeting,
                line.into,
                line.from,
                line.into_person,
                line.from_person,
                line.speaker_revisions,
                line.fence,
            ),
        }
    }
}

/// `transcript merge <meeting> (--segment <id> [--keep first|second] | --spec-stdin)`:
/// merge a displayed line with the one after it, reassigning the moved line's
/// segments to the kept line's speaker and line correction.
pub(super) fn merge_transcript(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    segment: Option<u32>,
    keep: KeepLine,
    spec_stdin: bool,
) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let id = meeting_id(meeting)?;
    let model = config.profile.speaker_embedding.clone();
    let keep = match keep {
        KeepLine::First => ops::MergeKeep::First,
        KeepLine::Second => ops::MergeKeep::Second,
    };
    let given_stdin: Option<MergeStdin> = if spec_stdin {
        Some(ctx.input_json::<MergeStdin>("transcript merge")?)
    } else {
        None
    };
    let mut outcome = ops::with_index_checked(
        &lib,
        || ctx.check_request_cancelled(),
        |tx, index| {
            let meeting = tx.load_meeting(&id)?;
            let spec = match &given_stdin {
                Some(given) => given.clone().into_spec(&meeting),
                None => {
                    let segment = segment.ok_or_else(|| {
                        Error::InvalidInput("give --segment, or --spec-stdin".into())
                    })?;
                    ops::plan_line_merge(&meeting, &[segment], keep)?
                }
            };
            ops::merge_transcript_lines(tx, index, &id, &spec, &model, &config.live)
        },
    )?;

    transcript_followups(
        ctx,
        &lib,
        &config,
        &outcome.publication,
        "merge",
        &mut outcome.followup_warnings,
    );
    let needs_worker = outcome.reembed_queued
        || outcome.voiceprints_withdrawn > 0
        || outcome.learning_requested
        || outcome.followup_warnings.contains(&"voice_refresh_pending");
    let agent_notified = needs_worker && matches!(super::kick_agent(ctx), Ok(true));
    let mut value = to_value(&outcome)?;
    value["agent_notified"] = json!(agent_notified);
    ctx.emit(value, |out| {
        writeln!(
            out,
            "{id}: merged lines into {} (segment(s) {})",
            outcome.speaker,
            outcome
                .moved_segment_ids
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    })
}

/// `--expect-generation INTEGRATION:N`.
fn expected_generation(
    text: &str,
) -> Result<(
    IntegrationId,
    Option<broscribe_core::calendar::AccountRef>,
    u64,
)> {
    let invalid = || {
        Error::InvalidInput(format!(
            "--expect-generation must be INTEGRATION:N, got {text:?}"
        ))
    };
    let (id, generation) = text.rsplit_once(':').ok_or_else(invalid)?;
    let (provider, account) = id
        .trim()
        .split_once('/')
        .map_or((id.trim(), None), |(p, a)| (p, Some(a)));
    let id = IntegrationId::parse(provider).map_err(super::integrations::core)?;
    let account = account
        .map(|account| super::integrations::qualified_account(&format!("{provider}/{account}")))
        .transpose()?;
    let generation = generation.trim().parse().map_err(|_| invalid())?;
    Ok((id, account, generation))
}

/// `people edit`: name, aliases (+/-), e-mails (+/-) and notes of a person,
/// or with `--spec-stdin` one [`ops::PersonEditSpec`] (the app's path, with
/// the `expected` revision it read). [`ops::edit_person`] validates, fences
/// every addressed field by its revision (`stale_person`), records the
/// Undo entry and re-renders what a rename changes. With
/// `--expect-generation` the commit runs under that account's lock, only
/// while it is still signed in at that generation.
pub(super) fn edit_person(ctx: &mut Ctx<'_>, a: PeopleEditArgs) -> Result<()> {
    let expected = a
        .expect_generation
        .as_deref()
        .map(expected_generation)
        .transpose()?;
    let spec = if a.spec_stdin {
        ctx.input_json::<ops::PersonEditSpec>("people edit")?
    } else {
        let (add_aliases, remove_aliases) = split_tag_changes(&a.aliases);
        let (add_emails, remove_emails) = split_tag_changes(&a.emails);
        ops::PersonEditSpec {
            name: a.name,
            add_aliases,
            remove_aliases,
            add_emails,
            remove_emails,
            company: a.company,
            role: a.role,
            notes: a
                .notes_file
                .as_deref()
                .map(|p| std::fs::read_to_string(p).map_err(|e| Error::io_at(p, e)))
                .transpose()?,
            ..ops::PersonEditSpec::default()
        }
    };
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let commit = || {
        ops::with_index_checked(
            &lib,
            || ctx.check_request_cancelled(),
            |tx, index| {
                let id = super::require_person_id(tx.library(), &a.person)?;
                ops::edit_person(tx, index, &id, &spec)
            },
        )
    };
    let outcome = match expected {
        None => commit()?,
        Some((id, account, generation)) => {
            let service = super::integrations::service(ctx)?;
            match account {
                Some(account) => {
                    service.commit_for_account_generation(&account, generation, || {
                        commit().map_err(IntegrationError::Core)
                    })
                }
                None => service.commit_for_generation(id, generation, || {
                    commit().map_err(IntegrationError::Core)
                }),
            }
            .map_err(super::integrations::core)?
        }
    };
    emit_person_edit(ctx, &outcome, false)
}

/// `people undo-edit <person> --undo-id <id>`: [`ops::undo_person_edit`]
/// restores exactly the fields that edit changed, while none changed
/// since (`stale_person`); an unknown, used or expired entry is
/// `undo_unavailable`, a forgotten person `not_found` (forgetting has no
/// Undo and nothing is recreated).
pub(super) fn undo_edit(ctx: &mut Ctx<'_>, person: &str, undo_id: &str) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let outcome = ops::with_index_checked(
        &lib,
        || ctx.check_request_cancelled(),
        |tx, index| {
            let id = super::require_person_id(tx.library(), person)?;
            ops::undo_person_edit(tx, index, &id, undo_id)
        },
    )?;
    emit_person_edit(ctx, &outcome, true)
}

fn emit_person_edit(ctx: &mut Ctx<'_>, outcome: &ops::PersonEditOutcome, undo: bool) -> Result<()> {
    let person = &outcome.person;
    ctx.emit(to_value(outcome)?, |out| {
        let name = NameStyle::Plain.apply(&person.name);
        if !outcome.changed {
            return writeln!(out, "Nothing changed for {name} ({}).", person.id);
        }
        let verb = if undo { "Undid the edit of" } else { "Updated" };
        let fields: Vec<&str> = outcome.fields.iter().map(|f| f.as_str()).collect();
        writeln!(out, "{verb} {name} ({}): {}.", person.id, fields.join(", "))?;
        if !person.aliases.is_empty() {
            let aliases: Vec<String> = person
                .aliases
                .iter()
                .map(|a| NameStyle::Plain.apply(a))
                .collect();
            writeln!(out, "aliases: {}", aliases.join(", "))?;
        }
        if !person.emails.is_empty() {
            writeln!(out, "e-mails: {}", person.emails.join(", "))?;
        }
        if let Some(undo_id) = &outcome.undo_id {
            writeln!(
                out,
                "Undo with: people undo-edit {} --undo-id {undo_id}",
                person.id
            )?;
        }
        Ok(())
    })
}

const REBUILD_STOP_NOTICE: &str = "Stopping search indexing before the next batch: \
    the rebuilt index and completed batches are kept. Press Ctrl-C again to quit at once.";

pub(super) fn rebuild(ctx: &mut Ctx<'_>, dry_run: bool, expect_search: Option<&str>) -> Result<()> {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    if dry_run {
        let mut preview = super::search_preview(ctx, &config)?;
        preview["dry_run"] = json!(true);
        let provider = preview["remote_search_provider"]
            .as_str()
            .map(str::to_owned);
        return ctx.emit(preview, |out| {
            if let Some(name) = &provider {
                writeln!(
                    out,
                    "Missing search vectors may send transcript excerpts to {name}."
                )?;
            }
            writeln!(out, "Dry run: no index rebuilt.")
        });
    }
    let cancel = match &ctx.request_cancel {
        Some(cancel) => Arc::clone(cancel),
        None => {
            let cancel = Arc::new(AtomicBool::new(false));
            super::enrich::watch_interrupts(
                Arc::clone(&cancel),
                REBUILD_STOP_NOTICE,
                ctx.background_notes(),
            );
            cancel
        }
    };
    let mut model_error = None;
    let system = broscribe_platform_native::NativePlatform::system_info();
    let outcome = broscribe_pipeline::vectors::rebuild_index_checked(
        &lib,
        Some(cancel.as_ref()),
        |path| system.free_disk_bytes(path),
        || {
            ctx.check_request_cancelled()?;
            if cancel.load(Ordering::SeqCst) {
                return Err(Error::Service {
                    code: "interrupted",
                    message: "search indexing was interrupted before rebuilding the index".into(),
                });
            }
            let config = ctx.config()?;
            let bound =
                broscribe_pipeline::vectors::admit_search(&config, ctx.data_dir(), expect_search)?;
            let model = ctx
                .text_model(&config)
                .map_err(|error| model_error = Some(error))
                .ok();
            Ok((model, bound))
        },
    )?;
    if let Some(error) = model_error {
        ctx.note(format!("note: no search vectors: {error}"));
    }
    let report = &outcome.index;
    for s in &report.skipped {
        ctx.note(format!("skipped {}: {}", s.path.display(), s.error));
    }
    if let Some(e) = &outcome.vectors_error {
        ctx.note(format!("note: search vectors not updated: {e}"));
    }
    let mut value = to_value(report)?;
    value["vectors"] = to_value(&outcome.vectors)?;
    value["vectors_error"] = json!(outcome.vectors_error);
    ctx.emit(value, |out| {
        writeln!(
            out,
            "Indexed {} meetings, {} people, {} utterances ({} files skipped).",
            report.meetings,
            report.people,
            report.utterances,
            report.skipped.len()
        )?;
        if let Some(v) = &outcome.vectors {
            writeln!(
                out,
                "Search vectors ({}): {} embedded of {} pending.",
                v.model, v.embedded, v.pending
            )?;
        }
        Ok(())
    })
}

fn name_of(people: &PeopleLookup, id: Option<&broscribe_core::PersonId>) -> String {
    match id {
        Some(id) => people
            .display_name(id)
            .map(str::to_owned)
            .unwrap_or_else(|| id.to_string()),
        None => "nobody".to_owned(),
    }
}

fn state_str(people: &PeopleLookup, s: &SpeakerState) -> String {
    let who = name_of(people, s.person_id.as_ref());
    match s.assignment {
        Assignment::Confirmed => format!("{who} (confirmed)"),
        Assignment::Auto => format!("{who} (auto)"),
        Assignment::Suggested => format!("suggested {who}"),
        Assignment::None => "unnamed".to_owned(),
    }
}

#[derive(serde::Serialize)]
pub(crate) struct ReviewListing {
    pub speakers: Vec<ops::ReviewEntry>,
    pub without_transcript: Vec<ops::ReviewEntry>,
    pub too_short: Vec<ops::ReviewEntry>,
    pub dismissed: usize,
}

pub(crate) fn review_listing(
    lib: &Library,
    config: &broscribe_core::config::Config,
    limit: Option<usize>,
    short_only: bool,
) -> Result<ReviewListing> {
    let mut files = ops::ReviewFiles::new(lib);
    let mut listing = ReviewListing {
        speakers: Vec::new(),
        without_transcript: Vec::new(),
        too_short: Vec::new(),
        dismissed: ops::dismissed_speakers_count_using(lib, &mut files)?,
    };
    for entry in ops::configured_review_entries_using(lib, config, &mut files)? {
        if entry.too_short {
            if !short_only || listing.too_short.len() < limit.unwrap_or(usize::MAX) {
                listing.too_short.push(entry);
            }
        } else if !short_only {
            if entry.without_transcript {
                listing.without_transcript.push(entry);
            } else if listing.speakers.len() < limit.unwrap_or(usize::MAX) {
                listing.speakers.push(entry);
            }
        }
    }
    Ok(listing)
}

fn write_review_entry(out: &mut dyn Write, entry: &ops::ReviewEntry) -> std::io::Result<()> {
    let item = &entry.item;
    let state = match (&item.person_name, &item.suggested_name) {
        (Some(name), _) if item.assignment == Assignment::Auto => format!("auto: {name}"),
        (_, Some(name)) => match item.suggested_score {
            Some(score) => format!("suggested: {name} ({score:.2})"),
            None => format!("suggested: {name}"),
        },
        _ => "unnamed".to_owned(),
    };
    writeln!(
        out,
        "{} {}  {}  {}  talk {}  {state}",
        item.meeting_id,
        item.speaker_id,
        item.started_at.format("%Y-%m-%d"),
        item.meeting_title.as_deref().unwrap_or("(untitled)"),
        format_hms(item.talk_s)
    )?;
    for text in &entry.sample_text {
        writeln!(out, "    \"{text}\"")?;
    }
    if let Some(n) = entry.live_suggestion_lines {
        writeln!(
            out,
            "    Named while recording on {n} {}",
            if n == 1 { "line" } else { "lines" }
        )?;
    }
    if let Some(note) = &entry.identity_conflict {
        writeln!(out, "    {note}")?;
    }
    Ok(())
}

/// What `setup --from <meeting>` prepares outside the lock: the fence that refuses
/// the write if the speakers were regrouped meanwhile, the kept speaker a
/// merged member stands for, and samples of that one's clean turns. Without
/// the voice model or this meeting's audio there are none, and ops uses the
/// centroid.
pub(super) fn sample_speaker(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    model: &str,
    meeting: &MeetingId,
    speaker: SpeakerId,
) -> Result<(ops::SpeakerFence, SpeakerId, Vec<ops::ConfirmationSample>)> {
    let current = lib.load_meeting_without_words(meeting)?;
    if current.speaker(speaker).is_none() {
        return Err(Error::NotFound(format!(
            "speaker {speaker} in meeting {meeting}"
        )));
    }
    let kept = ops::effective_speaker(&current, speaker);
    let samples = ctx.deps.models.load_embedder(model).and_then(|embedder| {
        let decoder = &ctx.deps.decoder;
        broscribe_pipeline::confirmation_samples(lib, decoder, embedder.as_ref(), meeting, kept)
    });
    let samples = match samples {
        Ok(samples) => samples,
        Err(e) if matches!(e, Error::ModelMissing(_)) || ops::is_recording_changed(&e) => {
            ctx.note(format!("note: {e}; using the speaker's stored centroid"));
            Vec::new()
        }
        Err(e) => return Err(e),
    };
    Ok((ops::SpeakerFence::of(&current), kept, samples))
}

pub(super) fn speakers(ctx: &mut Ctx<'_>, action: SpeakersCmd) -> Result<()> {
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let cli = ctx.cli_hint(Some(&config));
    let model = config.profile.speaker_embedding.clone();
    let thresholds = config.thresholds(&model);
    match action {
        SpeakersCmd::Review {
            limit,
            dismissed: true,
            ..
        } => {
            ctx.try_review_index_upgrade(&lib)?;
            let mut rows = ops::dismissed_speakers_using(&lib, &mut ops::ReviewFiles::new(&lib))?;
            let total = rows.len();
            rows.truncate(limit.unwrap_or(usize::MAX));
            ctx.emit(
                json!({ "speakers": to_value(&rows)?, "dismissed": total }),
                |out| {
                    if rows.is_empty() {
                        writeln!(out, "No speakers dismissed from review.")?;
                    }
                    for r in &rows {
                        writeln!(
                            out,
                            "{} {}  {}  {}  talk {}  dismissed {}",
                            r.meeting_id,
                            r.speaker_id,
                            r.started_at.format("%Y-%m-%d"),
                            r.meeting_title.as_deref().unwrap_or("(untitled)"),
                            format_hms(r.talk_s),
                            r.dismissed_at.format("%Y-%m-%d %H:%M")
                        )?;
                        for t in &r.sample_text {
                            writeln!(out, "    \"{t}\"")?;
                        }
                    }
                    if rows.len() < total {
                        writeln!(out, "… {} more", total - rows.len())?;
                    }
                    if !rows.is_empty() {
                        writeln!(out, "Restore with: speakers restore <meeting> <speaker>")?;
                    }
                    Ok(())
                },
            )
        }
        SpeakersCmd::Review {
            limit, too_short, ..
        } => {
            ctx.try_review_index_upgrade(&lib)?;
            let listing = review_listing(&lib, &config, limit, too_short)?;
            let value = to_value(&listing)?;
            ctx.emit(value, |out| {
                if listing.speakers.is_empty() && listing.too_short.is_empty() && listing.without_transcript.is_empty() {
                    if !too_short && limit != Some(0) && listing.dismissed > 0 {
                        return writeln!(out, "Nothing to review · {} dismissed (list with --dismissed).", listing.dismissed);
                    }
                    let message = if too_short {
                        "No short voices to review."
                    } else if limit == Some(0) {
                        "No primary naming rows in this result."
                    } else {
                        "Nothing to review."
                    };
                    writeln!(out, "{message}")?;
                }
                for entry in &listing.speakers {
                    write_review_entry(out, entry)?;
                }
                if !listing.without_transcript.is_empty() {
                    let duration: f64 = listing.without_transcript.iter().map(|e| e.item.talk_s).sum();
                    writeln!(out, "Without transcript — unresolved: {} clusters, {} diarized (may contain missed speech).", listing.without_transcript.len(), format_hms(duration))?;
                    for entry in &listing.without_transcript {
                        let item = &entry.item;
                        writeln!(out, "{} {}  talk {}  no canonical transcript; identity unresolved",
                            item.meeting_id, item.speaker_id, format_hms(item.talk_s))?;
                    }
                }
                if !listing.too_short.is_empty() {
                    writeln!(out, "Too short to tell:")?;
                    for entry in &listing.too_short {
                        write_review_entry(out, entry)?;
                    }
                }
                if listing.dismissed > 0 {
                    writeln!(out, "{} dismissed (list with --dismissed).", listing.dismissed)?;
                }
                Ok(())
            })
        }
        SpeakersCmd::DismissShort {
            dry_run,
            yes: _,
            fence_stdin,
        } => {
            if dry_run {
                ctx.try_review_index_upgrade(&lib)?;
                let preview = ops::preview_short_reviews(&lib, &config)?;
                ctx.emit(to_value(&preview)?, |out| {
                    writeln!(
                        out,
                        "Would dismiss {} {} in {} {} ({} occurrences).",
                        preview.voices,
                        if preview.voices == 1 {
                            "voice"
                        } else {
                            "voices"
                        },
                        preview.meetings,
                        if preview.meetings == 1 {
                            "meeting"
                        } else {
                            "meetings"
                        },
                        preview.targets.len()
                    )?;
                    writeln!(
                        out,
                        "{} recordings would lose their last naming hold.",
                        preview.recordings.len()
                    )?;
                    for recording in &preview.recordings {
                        writeln!(
                            out,
                            "{} could be deleted by retention after {} seconds from dismissal.",
                            recording.meeting_id, recording.eligible_after_s
                        )?;
                    }
                    if !preview.recordings.is_empty() {
                        writeln!(out, "Restoring a voice cannot bring deleted audio back.")?;
                    }
                    Ok(())
                })
            } else {
                if !fence_stdin {
                    return Err(Error::InvalidInput(format!(
                        "Run `{cli} --json speakers dismiss-short --dry-run`, review the output, then pass it on stdin to `{cli} speakers dismiss-short --yes --fence-stdin`."
                    )));
                }
                let preview =
                    ctx.input_json::<ops::ShortReviewPreview>("speakers dismiss-short")?;
                let outcome = lib.write_checked(
                    || ctx.check_request_cancelled(),
                    |tx| {
                        let config =
                            broscribe_core::config::Config::load_effective(ctx.data_dir())?.0;
                        ops::dismiss_short_reviews(tx, &config, &preview)
                            .map(|(outcome, _)| outcome)
                    },
                )?;
                ctx.emit(to_value(&outcome)?, |out| {
                    writeln!(out, "Dismissed {} occurrences.", outcome.changed.len())?;
                    for skipped in &outcome.skipped {
                        writeln!(out, "Skipped {} {} ({}).", skipped.target.meeting_id, skipped.target.speaker_id, skipped.reason)?;
                    }
                    if let Some(error) = outcome.error {
                        writeln!(out, "Dismissal stopped ({error}). {} occurrences could not be verified as applied. Review again before retrying.", outcome.incomplete.len())?;
                    }
                    Ok(())
                })
            }
        }
        SpeakersCmd::Evidence { meeting, speaker } => {
            let mid = meeting_id(&meeting)?;
            let sid = speaker_id(&speaker)?;
            let (dir, m) = lib.find_meeting_without_words(&mid)?;
            if m.speaker(sid).is_none() {
                return Err(Error::NotFound(format!("speaker {sid} in meeting {mid}")));
            }
            let shown = ops::effective_speaker(&m, sid);
            let activity = broscribe_readers::evidence::EvidenceReader::new(&lib)
                .for_meeting(&dir, &m)?
                .remove(&shown);
            ctx.emit(
                json!({
                    "meeting_id": mid,
                    "speaker_id": shown,
                    "redirected_from": (shown != sid).then_some(sid),
                    "activity": activity,
                }),
                |out| {
                    let Some(evidence) = activity else {
                        return writeln!(out, "{mid} {shown}: no meeting-app evidence available.");
                    };
                    writeln!(
                        out,
                        "{mid} {shown}: {:.2}s of matching speech (lag adjustment {:.2}s).",
                        evidence.overlap_s, evidence.applied_lag_s
                    )?;
                    use broscribe_readers::{ActivityMethod, ActivitySignal};
                    for (signal, methods) in evidence.cues {
                        let label = match signal {
                            ActivitySignal::Speaking => "Speaking indicator",
                            ActivitySignal::Active => "Speaker highlight",
                            ActivitySignal::Present => "Visible participant",
                        };
                        writeln!(
                            out,
                            "{label}: {}",
                            methods
                                .iter()
                                .map(|m| match m {
                                    ActivityMethod::Accessibility => "accessibility",
                                    ActivityMethod::OcrName => "name read by OCR",
                                    ActivityMethod::VisualIndicator => "visual indicator",
                                    ActivityMethod::Unknown => "unknown method",
                                })
                                .collect::<Vec<_>>()
                                .join(", ")
                        )?;
                    }
                    for [start, end] in evidence.ranges {
                        writeln!(out, "{start:.3}–{end:.3} s")?;
                    }
                    Ok(())
                },
            )
        }
        SpeakersCmd::Samples { meeting, speaker } => {
            let mid = meeting_id(&meeting)?;
            let sid = speaker_id(&speaker)?;
            let m = lib.load_meeting_without_words(&mid)?;
            if m.speaker(sid).is_none() {
                return Err(Error::NotFound(format!("speaker {sid} in meeting {mid}")));
            }
            let shown = ops::effective_speaker(&m, sid);
            let clips = ops::sample_clips(&m, shown);
            ctx.emit(
                json!({
                    "meeting_id": mid,
                    "speaker_id": shown,
                    "redirected_from": (shown != sid).then_some(sid),
                    "max_sample_s": ops::MAX_SAMPLE_S,
                    "samples": to_value(&clips)?,
                }),
                |out| {
                    if clips.is_empty() {
                        writeln!(out, "{mid} {shown}: no lines to play.")?;
                    }
                    for (i, c) in clips.iter().enumerate() {
                        writeln!(
                            out,
                            "{}. {}–{}  \"{}\"",
                            i + 1,
                            format_hms(c.start),
                            format_hms(c.end),
                            c.text
                        )?;
                    }
                    Ok(())
                },
            )
        }
        SpeakersCmd::Dismiss {
            meeting,
            speaker,
            fence_stdin,
        } => dismissal(ctx, &lib, &meeting, &speaker, fence_stdin, true),
        SpeakersCmd::Restore {
            meeting,
            speaker,
            fence_stdin,
        } => dismissal(ctx, &lib, &meeting, &speaker, fence_stdin, false),
        SpeakersCmd::Matches {
            meeting,
            speaker,
            limit,
        } => super::read::speaker_matches(ctx, &lib, &config, &meeting, &speaker, Some(limit)),
        SpeakersCmd::Duplicates { meeting } => {
            super::read::duplicates(ctx, &lib, &config, &meeting)
        }
        SpeakersCmd::Name {
            meeting,
            speaker,
            person,
            expect,
        } => {
            let mid = meeting_id(&meeting)?;
            let sid = speaker_id(&speaker)?;
            // Core saves the naming and queues the voice samples and the
            // speaker recheck (this meeting first) in the same write; both
            // run in the queue, never here.
            let outcome = ops::with_index(&lib, |tx, index| {
                if let Some(expected) = &expect {
                    let current = tx.load_meeting_without_segments(&mid)?;
                    ops::check_speaker_revision(&current, sid, expected)?;
                }
                ops::name_and_queue(tx, index, &mid, sid, &person, &model)
            })?;
            if let Some(target) = &outcome.retention {
                super::retain_publications(ctx, &lib, std::slice::from_ref(target.revision()));
            }
            let agent_notified = super::kick_recheck(ctx);
            let people = lib.people_lookup_for_ids([&outcome.person_id])?;
            let mut value = to_value(&outcome)?;
            value["meeting_id"] = json!(mid);
            value["person_name"] = json!(people.display_name(&outcome.person_id));
            value["agent_notified"] = json!(agent_notified);
            ctx.emit(value, |out| {
                let created = if outcome.created { " (new person)" } else { "" };
                writeln!(
                    out,
                    "Named {mid} {} as {} ({}){created}.",
                    outcome.speaker_id,
                    name_of(&people, Some(&outcome.person_id)),
                    outcome.person_id
                )?;
                write_redirect(out, outcome.redirected_from, outcome.speaker_id)?;
                if !outcome.members_renamed.is_empty() {
                    writeln!(
                        out,
                        "Merged speakers named with it: {}.",
                        list(&outcome.members_renamed)
                    )?;
                }
                write_separations(out, &outcome.separated)?;
                if let Some(job) = &outcome.confirm_job_id {
                    writeln!(
                        out,
                        "Voice samples from the recording are pending: the agent or \
                         `{cli} queue work` adds them (`{cli} queue status` shows job {job})."
                    )?;
                } else if outcome.samples_pending {
                    writeln!(
                        out,
                        "Voice samples from the recording are pending: recording maintenance \
                         queues them."
                    )?;
                } else if !outcome.voiceprint_added {
                    writeln!(out, "No voiceprint added: no usable speech.")?;
                }
                write_followups(out, &outcome.followup_warnings)?;
                writeln!(
                    out,
                    "Checking other speakers: this meeting first, then the rest of the \
                     library (`{cli} identity status` shows the result)."
                )
            })
        }
        SpeakersCmd::Reject {
            meeting,
            speaker,
            person,
        } => {
            let mid = meeting_id(&meeting)?;
            let sid = speaker_id(&speaker)?;
            let outcome = ops::with_index(&lib, |tx, index| {
                ops::reject_suggestion(
                    tx,
                    index,
                    &mid,
                    sid,
                    person.as_deref(),
                    &model,
                    thresholds.as_ref(),
                )
            })?;
            if let Some(target) = &outcome.retention {
                let publications = std::slice::from_ref(target.revision());
                if outcome.separated.is_empty() {
                    super::retain_publications(ctx, &lib, publications);
                } else {
                    super::after_identity(ctx, &lib, &config, publications);
                }
            }
            let _ = super::kick_agent(ctx);
            let shown = std::iter::once(&outcome.rejected).chain(&outcome.after.person_id);
            let people = lib.people_lookup_for_ids(shown.filter(|_| !ctx.json))?;
            let mut value = to_value(&outcome)?;
            value["meeting_id"] = json!(mid);
            ctx.emit(value, |out| {
                writeln!(
                    out,
                    "Rejected {} for {mid} {}; now {}.",
                    name_of(&people, Some(&outcome.rejected)),
                    outcome.speaker_id,
                    state_str(&people, &outcome.after)
                )?;
                write_redirect(out, outcome.redirected_from, outcome.speaker_id)?;
                write_separations(out, &outcome.separated)
            })
        }
        SpeakersCmd::Unconfirm {
            meeting,
            speaker,
            person,
            fence_stdin,
        } => {
            let mid = meeting_id(&meeting)?;
            let sid = speaker_id(&speaker)?;
            let fence = read_fence(ctx, fence_stdin, "speakers unconfirm")?;
            let outcome = ops::with_index(&lib, |tx, index| {
                ops::unconfirm_speaker_checked(
                    tx,
                    index,
                    &mid,
                    sid,
                    person.as_deref(),
                    fence.as_ref(),
                    None,
                    &model,
                    thresholds.as_ref(),
                )
            })?;
            if let Some(target) = &outcome.retention {
                let publications = std::slice::from_ref(target.revision());
                if outcome.separated.is_empty() {
                    super::retain_publications(ctx, &lib, publications);
                } else {
                    super::after_identity(ctx, &lib, &config, publications);
                }
            }
            let agent_notified = super::kick_recheck(ctx);
            let people = lib.people_lookup_for_ids(
                std::iter::once(&outcome.previous_person_id).chain(&outcome.after.person_id),
            )?;
            let mut value = to_value(&outcome)?;
            value["meeting_id"] = json!(mid);
            value["previous_person_name"] = json!(people.display_name(&outcome.previous_person_id));
            value["agent_notified"] = json!(agent_notified);
            ctx.emit(value, |out| {
                writeln!(
                    out,
                    "Unconfirmed {} for {mid} {}; now {}.",
                    name_of(&people, Some(&outcome.previous_person_id)),
                    outcome.speaker_id,
                    state_str(&people, &outcome.after)
                )?;
                write_redirect(out, outcome.redirected_from, outcome.speaker_id)?;
                write_separations(out, &outcome.separated)
            })
        }
        SpeakersCmd::Merge {
            targets,
            auto: true,
            all,
            ..
        } => merge_auto(ctx, &lib, &config, &targets, all),
        SpeakersCmd::Merge {
            targets,
            fence_stdin,
            ..
        } => {
            let [meeting, kept, members @ ..] = targets.as_slice() else {
                return Err(merge_usage());
            };
            if members.is_empty() {
                return Err(merge_usage());
            }
            let mid = meeting_id(meeting)?;
            let kept = speaker_id(kept)?;
            let members = members
                .iter()
                .map(|s| speaker_id(s))
                .collect::<Result<Vec<_>>>()?;
            let fence = read_fence(ctx, fence_stdin, "speakers merge")?;
            let model = config.profile.speaker_embedding.clone();
            let thresholds = config.thresholds(&model);
            let (outcome, publication) = ops::with_index(&lib, |tx, index| {
                let fence = fence_or_current(tx, &mid, fence)?;
                let outcome = ops::group_speakers(
                    tx,
                    index,
                    &mid,
                    kept,
                    &members,
                    GroupOrigin::User,
                    &fence,
                    &model,
                    thresholds.as_ref(),
                )?;
                Ok((
                    outcome,
                    TranscriptRevision::capture(&tx.load_meeting(&mid)?)?,
                ))
            })?;
            if outcome.changed {
                let _ = super::kick_agent(ctx);
                super::after_identity(ctx, &lib, &config, std::slice::from_ref(&publication));
            }
            let g = &outcome.group;
            let mut value = to_value(&outcome)?;
            if outcome.kept_swapped {
                value["message"] = json!(kept_swap_message(outcome.requested_kept, g.kept));
            }
            ctx.emit(value, |out| {
                if outcome.changed {
                    writeln!(
                        out,
                        "Merged {mid} {} into {} as {}.",
                        list(&g.members),
                        g.kept,
                        g.id
                    )?;
                } else {
                    writeln!(out, "{mid}: already merged as {}.", g.id)?;
                }
                if outcome.kept_swapped {
                    writeln!(out, "{}", kept_swap_message(outcome.requested_kept, g.kept))?;
                }
                writeln!(out, "Undo with: speakers unmerge {mid} {}", g.id)
            })
        }
        SpeakersCmd::Unmerge {
            meeting,
            group,
            fence_stdin,
        } => {
            let mid = meeting_id(&meeting)?;
            let fence = read_fence(ctx, fence_stdin, "speakers unmerge")?;
            let (outcome, publication) = ops::with_index(&lib, |tx, index| {
                let fence = fence_or_current(tx, &mid, fence)?;
                let outcome = ops::ungroup_speakers(tx, index, &mid, &group, &fence)?;
                Ok((
                    outcome,
                    TranscriptRevision::capture(&tx.load_meeting(&mid)?)?,
                ))
            })?;
            if outcome.learning_requested {
                super::kick_recheck(ctx);
            }
            super::after_identity(ctx, &lib, &config, std::slice::from_ref(&publication));
            let speakers: Vec<SpeakerId> = outcome.group.speakers().collect();
            let message = format!(
                "{} show separately again; they won't be merged automatically again.",
                list(&speakers)
            );
            let mut value = to_value(&outcome)?;
            value["message"] = json!(message);
            ctx.emit(value, |out| {
                writeln!(out, "Unmerged {mid} {}: {message}", outcome.group.id)
            })
        }
        SpeakersCmd::NotSame {
            meeting,
            a,
            b,
            fence_stdin,
        } => {
            let mid = meeting_id(&meeting)?;
            let (a, b) = (speaker_id(&a)?, speaker_id(&b)?);
            let fence = read_fence(ctx, fence_stdin, "speakers not-same")?;
            let outcome = ops::with_index(&lib, |tx, index| {
                let fence = fence_or_current(tx, &mid, fence)?;
                ops::mark_not_same(tx, index, &mid, a, b, &fence)
            })?;
            let [x, y] = outcome.pair;
            let message =
                format!("{x} and {y} won't be merged automatically or suggested as duplicates.");
            let mut value = to_value(&outcome)?;
            value["message"] = json!(message);
            ctx.emit(value, |out| {
                if outcome.added {
                    writeln!(out, "{mid}: {message}")
                } else {
                    writeln!(out, "{mid}: {x} and {y} were already marked as different.")
                }
            })
        }
        SpeakersCmd::LiveReview { meeting } => live_review(ctx, &lib, meeting.as_deref()),
        SpeakersCmd::UndoLiveName { meeting, speaker } => {
            let mid = meeting_id(&meeting)?;
            let sid = speaker_id(&speaker)?;
            let (undone, publication, queued) =
                ops::with_index(&lib, |tx, index| undo_recording_name(tx, index, &mid, sid))?;
            super::after_identity(ctx, &lib, &config, std::slice::from_ref(&publication));
            if queued.learning_requested {
                super::kick_recheck(ctx);
            } else if queued.vectors_requested {
                let _ = super::kick_agent(ctx);
            }
            ctx.emit(
                json!({"meeting_id": mid, "speaker_id": sid, "undone": undone}),
                |out| {
                    writeln!(out, "Undid the name given while recording.")?;
                    Ok(())
                },
            )
        }
        SpeakersCmd::LiveDismiss {
            meeting,
            decision,
            review_key,
        } => {
            let mid = meeting_id(&meeting)?;
            let outcome = ops::with_index_checked(
                &lib,
                || ctx.check_request_cancelled(),
                |tx, index| ops::dismiss_live_review(tx, index, &mid, decision, &review_key),
            )?;
            ctx.emit(to_value(&outcome)?, |out| {
                if outcome.changed {
                    writeln!(
                        out,
                        "{mid}: live decision {decision} left as transcribed; nothing was named, \
                         corrected or learned."
                    )?;
                } else {
                    writeln!(out, "{mid}: live decision {decision} was already settled.")?;
                }
                writeln!(
                    out,
                    "{} live decision(s) of {mid} await review.",
                    outcome.remaining
                )
            })
        }
    }
}

/// Undoes the name and returns it with the transcript this write publishes,
/// which Search and retention follow up on.
pub(crate) fn undo_recording_name(
    tx: &mut broscribe_core::WriteTx<'_>,
    index: &mut Index,
    meeting: &MeetingId,
    speaker: SpeakerId,
) -> Result<(
    live_identity::LiveSpeakerNaming,
    TranscriptRevision,
    ops::UndoLivePromotionOutcome,
)> {
    let current = tx.library().load_meeting_without_words(meeting)?;
    let naming = live_identity::speaker_namings(&current)
        .into_iter()
        .find(|naming| naming.speaker_id == speaker)
        .ok_or_else(|| {
            Error::InvalidInput("This speaker has no name to undo from the recording.".into())
        })?;
    let queued = ops::undo_live_promotion(tx, index, meeting, &naming)?;
    let publication = TranscriptRevision::capture(&tx.load_meeting(meeting)?)?;
    Ok((naming, publication, queued))
}

/// `speakers live-review [--meeting]`: live decisions awaiting review
/// (partial, conflicting or unmapped) as the app's review queue lists them
/// ([`live_identity::live_reviews`]; one meeting's
/// [`live_identity::live_review_items`] with `--meeting`). Read only:
/// correct a line with `transcript attribute`, or dismiss an item with
/// `speakers live-dismiss` and its `review_key`.
fn live_review(
    ctx: &mut Ctx<'_>,
    lib: &broscribe_core::Library,
    meeting: Option<&str>,
) -> Result<()> {
    let (meetings, promotions) = match meeting {
        None => ops::live_reviews_and_namings_indexed(lib)?,
        Some(meeting) => {
            let m = lib.load_meeting_without_words(&meeting_id(meeting)?)?;
            let items = live_identity::live_review_items(&m);
            let promotions = live_identity::speaker_namings(&m)
                .into_iter()
                .map(|naming| live_identity::RecordedSpeakerNaming {
                    meeting_id: m.id.clone(),
                    naming,
                })
                .collect();
            let meetings = if items.is_empty() {
                Vec::new()
            } else {
                vec![LiveReviewMeeting {
                    recording_sha256: m
                        .recording
                        .as_ref()
                        .filter(|r| r.state == RecordingState::Available)
                        .map(|r| r.sha256.clone()),
                    meeting_id: m.id,
                    title: m.title,
                    started_at: m.started_at,
                    items,
                }]
            };
            (meetings, promotions)
        }
    };
    let people = if ctx.json {
        None
    } else {
        Some(lib.people_lookup()?)
    };
    ctx.emit_try_lazy(
        || Ok(json!({ "meetings": to_value(&meetings)?, "speaker_promotions": promotions })),
        |out| {
            let people = people.as_ref().expect("loaded for human output");
            if meetings.is_empty() {
                writeln!(out, "No live decisions await review.")?;
            }
            for m in &meetings {
                writeln!(
                    out,
                    "{}  {}  {}",
                    m.meeting_id,
                    m.started_at.format("%Y-%m-%d %H:%M"),
                    m.title.as_deref().unwrap_or("(untitled)")
                )?;
                for i in &m.items {
                    let outcome = serde_json::to_value(i.outcome)
                        .ok()
                        .and_then(|v| v.as_str().map(str::to_owned))
                        .unwrap_or_default();
                    let time = if i.mapped {
                        String::new()
                    } else {
                        " (recording time; not on the transcript)".to_owned()
                    };
                    writeln!(
                        out,
                        "  decision {}  {outcome}  {}  {}–{}{time}  {} line(s)  key {}",
                        i.decision,
                        NameStyle::Plain.apply(&name_of(people, i.person_id.as_ref())),
                        format_hms(i.from_s),
                        format_hms(i.to_s),
                        i.lines.len(),
                        i.review_key
                    )?;
                }
            }
            for entry in &promotions {
                let naming = &entry.naming;
                writeln!(
                    out,
                    "{} {} was named {} from {} lines named while recording.",
                    entry.meeting_id,
                    naming.speaker_id,
                    NameStyle::Plain.apply(&name_of(people, Some(&naming.promotion.person_id))),
                    naming.promotion.line_count
                )?;
            }
            Ok(())
        },
    )
}

/// `speakers dismiss` / `speakers restore` ("Can't tell" and its undo):
/// fenced like a merge, never applying retention (the daemon's pass does,
/// after the grace).
fn dismissal(
    ctx: &mut Ctx<'_>,
    lib: &broscribe_core::Library,
    meeting: &str,
    speaker: &str,
    fence_stdin: bool,
    dismiss: bool,
) -> Result<()> {
    let mid = meeting_id(meeting)?;
    let sid = speaker_id(speaker)?;
    let command = if dismiss {
        "speakers dismiss"
    } else {
        "speakers restore"
    };
    let fence = read_fence(ctx, fence_stdin, command)?;
    let outcome = ops::with_index(lib, |tx, index| {
        let fence = fence_or_current(tx, &mid, fence)?;
        if dismiss {
            ops::dismiss_review(tx, index, &mid, sid, &fence)
        } else {
            ops::restore_review(tx, index, &mid, sid, &fence)
        }
    })?;
    ctx.emit(to_value(&outcome)?, |out| {
        let s = outcome.speaker_id;
        match (dismiss, outcome.changed) {
            (true, true) => writeln!(
                out,
                "Dismissed {mid} {s} from review (can't tell). Undo with: speakers restore {mid} {s}"
            )?,
            (true, false) => writeln!(out, "{mid} {s} was already dismissed from review.")?,
            (false, true) => writeln!(out, "Restored {mid} {s} to review.")?,
            (false, false) => writeln!(out, "{mid} {s} was not dismissed from review.")?,
        }
        write_redirect(out, outcome.redirected_from, s)
    })
}

/// `identity re-resolve [--dry-run]`: plans (and, unless a dry run,
/// applies in the same library write) re-resolution with the current
/// thresholds; prints counts per meeting and in total.
pub(super) fn re_resolve(
    ctx: &mut Ctx<'_>,
    dry_run: bool,
    expect_search: Option<&str>,
    expect_preview: Option<&str>,
) -> Result<()> {
    use broscribe_core::confirmation;
    use broscribe_pipeline::{
        reresolve::{self, ReresolveAdmission, ReresolveCounts},
        retention::PublicationConfirmation,
        vectors,
    };
    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let preview = |config: &Config| {
        let model = &config.profile.speaker_embedding;
        let thresholds = config.thresholds(model);
        let planned = reresolve::preview(
            &lib,
            model,
            thresholds.as_ref(),
            &config.live,
            config.readers.speaker_activity_mode(),
        )?;
        let plans = &planned.meetings;
        let recovery = &planned.recovery;
        let touched: Vec<_> = plans
            .iter()
            .filter(|plan| plan.approval.is_some())
            .map(|plan| plan.meeting_id.clone())
            .collect();
        let follow_up = super::after_identity_preview(ctx, &lib, config, &touched)?;
        let mut report = json!({
            "dry_run": true,
            "model": model,
            "meetings": plans,
            "total": ReresolveCounts::total(plans),
            "after_save": follow_up,
        });
        if let Some(recovery) = recovery {
            report["resume_publication"] = json!(recovery.meeting_id);
        }
        let approvals: Vec<_> = plans.iter().map(|plan| &plan.approval).collect();
        let preview = super::maintenance_preview(&lib, "recheck", report, &(approvals, recovery))?;
        Ok::<_, Error>((planned, preview))
    };
    let mut retention_result = None;
    let (plans, config, preview_value) = if dry_run {
        let (plans, preview) = preview(&config)?;
        (plans.meetings, config, Some(super::preview_value(preview)))
    } else {
        let mut retention = None;
        let (plans, config, search) = reresolve::re_resolve_confirmed(&lib, || {
            ctx.check_request_cancelled()?;
            let config = ctx.config()?;
            let (search, preview) = if let Some(expected) = expect_preview {
                let (plans, shown) = preview(&config)?;
                let current = confirmation::admit(Some(expected), || Ok(shown))?;
                let search = current.label["after_save"]["search_confirmation"]
                    .as_str()
                    .ok_or_else(confirmation::changed)?;
                if expect_search.is_some_and(|expected| expected != search) {
                    return Err(confirmation::changed());
                }
                let token = current.label["after_save"]["retention"]["preview_confirmation"]
                    .as_str()
                    .ok_or_else(confirmation::changed)?;
                retention = Some(PublicationConfirmation {
                    scope: plans
                        .meetings
                        .iter()
                        .filter(|plan| plan.approval.is_some())
                        .map(|plan| plan.meeting_id.clone())
                        .collect(),
                    token: token.to_owned(),
                });
                (search.to_owned(), Some(plans))
            } else {
                (
                    vectors::admit_search(&config, ctx.data_dir(), expect_search)?,
                    None,
                )
            };
            Ok(ReresolveAdmission {
                config,
                search,
                preview,
            })
        })?;
        let search_publications: Vec<_> = plans
            .iter()
            .filter_map(|plan| plan.search_publication.clone())
            .collect();
        if let Err(error) = vectors::refresh_publications_bound(
            &lib,
            &search_publications,
            &config,
            &search,
            ctx.data_dir(),
            ctx.deps.secrets.as_ref(),
            &ctx.deps.execution,
        ) {
            ctx.note(format!("note: search vectors not updated: {error}"));
        }
        let retained: Vec<_> = plans
            .iter()
            .filter_map(|plan| plan.retention_publication.clone())
            .collect();
        retention_result =
            super::retain_confirmed_publications(ctx, &lib, &retained, retention.as_ref());
        (plans, config, None)
    };
    let model = &config.profile.speaker_embedding;
    let total = ReresolveCounts::total(&plans);
    let mut value = preview_value.unwrap_or_else(|| {
        json!({
            "dry_run": false,
            "model": model,
            "meetings": plans,
            "total": total,
        })
    });
    if let Some(result) = retention_result {
        value["retention"] = result;
    }
    let recovery_id = value["resume_publication"].as_str().map(str::to_owned);
    let meeting_count = plans
        .iter()
        .filter(|p| p.counts.skipped_busy == 0 && p.counts.skipped_preview_changed == 0)
        .count();
    ctx.emit(value, |out| {
        let counts = |c: &ReresolveCounts| {
            format!(
                "auto-named {}, demoted {}, suggested {}, cleared {}, skipped busy {}, preview changed {}",
                c.auto_named, c.demoted, c.suggested, c.cleared, c.skipped_busy, c.skipped_preview_changed
            )
        };
        for p in &plans {
            writeln!(out, "{}  {}", p.meeting_id, counts(&p.counts))?;
        }
        let verb = if dry_run { "Would change" } else { "Changed" };
        writeln!(
            out,
            "{verb} {meeting_count} meeting(s): {}",
            counts(&total)
        )?;
        if dry_run {
            if let Some(id) = recovery_id {
                writeln!(out, "Would finish the interrupted recheck for {id}.")?;
            }
            writeln!(out, "Dry run: nothing written.")?;
        }
        Ok(())
    })
}

fn merge_usage() -> Error {
    Error::InvalidInput(
        "usage: speakers merge <meeting> <kept> <member>…, or speakers merge --auto \
         (--all | <meeting>…)"
            .into(),
    )
}

/// The fence a grouping write must still match: the caller's (stdin, the
/// app's view) or, from a terminal, the meeting as it is under the lock.
fn read_fence(
    ctx: &Ctx<'_>,
    fence_stdin: bool,
    command: &str,
) -> Result<Option<ops::SpeakerFence>> {
    fence_stdin.then(|| ctx.input_json(command)).transpose()
}

fn fence_or_current(
    tx: &broscribe_core::WriteTx<'_>,
    meeting: &MeetingId,
    given: Option<ops::SpeakerFence>,
) -> Result<ops::SpeakerFence> {
    match given {
        Some(fence) => Ok(fence),
        None => Ok(ops::SpeakerFence::of(
            &tx.library().load_meeting_without_segments(meeting)?,
        )),
    }
}

fn kept_swap_message(requested: SpeakerId, kept: SpeakerId) -> String {
    format!(
        "{kept} is kept instead of {requested}: a merge keeps the confirmed (or \
         caption-proven) speaker with the most talk time, else the one with the most talk time."
    )
}

fn list(ids: &[SpeakerId]) -> String {
    ids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

fn write_redirect(
    out: &mut dyn Write,
    redirected_from: Option<SpeakerId>,
    kept: SpeakerId,
) -> std::io::Result<()> {
    match redirected_from {
        Some(member) => writeln!(
            out,
            "{member} is merged into {kept}: the change applies to {kept}'s group."
        ),
        None => Ok(()),
    }
}

fn write_separations(out: &mut dyn Write, separated: &[ops::Separation]) -> std::io::Result<()> {
    for s in separated {
        writeln!(out, "{}", s.message)?;
    }
    Ok(())
}

/// What a saved name still lacks.
pub(super) fn write_followups(out: &mut dyn Write, warnings: &[&str]) -> std::io::Result<()> {
    if !warnings.is_empty() {
        writeln!(
            out,
            "The name is saved, but not all work after it finished ({}).",
            warnings.join(", ")
        )?;
    }
    Ok(())
}

/// `speakers merge --auto (--all | <meeting>…)`: automatic grouping of
/// existing meetings in bounded batch write turns (design §6.4), yielding the
/// library lock between turns so waiting writers are never starved. Meetings
/// not done or busy are skipped; a second run adds nothing.
fn merge_auto(
    ctx: &mut Ctx<'_>,
    lib: &broscribe_core::Library,
    config: &broscribe_core::config::Config,
    targets: &[String],
    all: bool,
) -> Result<()> {
    let ids: Vec<std::result::Result<(Option<PathBuf>, MeetingId), String>> =
        match (all, targets.is_empty()) {
            (true, true) => lib
                .meeting_homes(Library::load_meeting_without_segments_at)?
                .map(|home| {
                    home.map(|(dir, m)| (Some(dir), m.id))
                        .map_err(|e| e.to_string())
                })
                .collect(),
            (false, false) => targets
                .iter()
                .map(|t| meeting_id(t).map(|id| Ok((None, id))))
                .collect::<Result<_>>()?,
            _ => return Err(merge_usage()),
        };
    let model = config.profile.speaker_embedding.clone();
    let thresholds = config.thresholds(&model);
    if thresholds.and_then(|t| t.auto_merge).is_none() {
        ctx.note(format!(
            "note: no auto_merge threshold is set for {model}; nothing is merged automatically"
        ));
    }
    let mut outcomes: Vec<Value> = Vec::new();
    let mut publications = Vec::new();
    const AUTO_GROUP_BATCH: usize = 32;
    let mut pending_batch: Vec<(Option<PathBuf>, MeetingId)> = Vec::new();
    let flush_batch = |batch: &mut Vec<(Option<PathBuf>, MeetingId)>,
                       outcomes: &mut Vec<Value>,
                       publications: &mut Vec<broscribe_core::publication::TranscriptRevision>|
     -> Result<()> {
        while !batch.is_empty() {
            let turn = if all {
                lib.write_batch_turn(|tx| {
                    ops::auto_group_meetings_batch(tx, batch, &model, thresholds.as_ref(), true)
                })
            } else {
                lib.write(|tx| {
                    ops::auto_group_meetings_batch(tx, batch, &model, thresholds.as_ref(), false)
                })
            };
            let batch_turn = match turn {
                Ok(batch_turn) => batch_turn,
                Err(error) if all => {
                    // Preserve `--all` continuation semantics when batch lock
                    // admission or queue snapshot fails so subsequent batches
                    // still run and earlier committed publications get follow-up.
                    let msg = error.to_string();
                    for (_, meeting_id) in batch.drain(..) {
                        outcomes.push(json!({ "meeting_id": meeting_id, "skipped": msg }));
                    }
                    return Ok(());
                }
                Err(error) => return Err(error),
            };
            let processed = batch_turn.items.len();
            batch.drain(..processed);
            for item in batch_turn.items {
                match item {
                    ops::AutoGroupBatchItem::Ok(outcome, publication) => {
                        if let Some(publication) = publication {
                            publications.push(publication);
                        }
                        outcomes.push(to_value(&outcome)?);
                    }
                    ops::AutoGroupBatchItem::CommittedWithError {
                        outcome,
                        revision,
                        error,
                    } => {
                        publications.push(revision);
                        let mut entry = to_value(&outcome)?;
                        entry["follow_up_error"] = json!(error.to_string());
                        outcomes.push(entry);
                    }
                    ops::AutoGroupBatchItem::SkippedError { meeting_id, error } => {
                        outcomes.push(
                            json!({ "meeting_id": meeting_id, "skipped": error.to_string() }),
                        );
                    }
                }
            }
            if let Some(publication) = batch_turn.fatal_committed {
                publications.push(publication);
            }
            if let Some(error) = batch_turn.fatal {
                return Err(error);
            }
            if processed == 0 {
                break;
            }
        }
        Ok(())
    };
    let mut run_error = None;
    for entry in ids {
        match entry {
            Ok(pair) => {
                pending_batch.push(pair);
                if pending_batch.len() >= AUTO_GROUP_BATCH
                    && let Err(e) =
                        flush_batch(&mut pending_batch, &mut outcomes, &mut publications)
                {
                    run_error = Some(e);
                    break;
                }
            }
            // Only with --all: an unreadable meeting folder is reported, not fatal.
            Err(e) => {
                if let Err(err) = flush_batch(&mut pending_batch, &mut outcomes, &mut publications)
                {
                    run_error = Some(err);
                    break;
                }
                outcomes.push(json!({ "path_error": e }));
            }
        }
    }
    if run_error.is_none()
        && let Err(e) = flush_batch(&mut pending_batch, &mut outcomes, &mut publications)
    {
        run_error = Some(e);
    }
    // Always run search-vector & retention follow-up for any meetings already
    // committed before an error stopped a later batch.
    if !publications.is_empty() {
        super::after_identity(ctx, lib, config, &publications);
    }
    if let Some(e) = run_error {
        return Err(e);
    }
    let groups_added: u64 = outcomes
        .iter()
        .filter_map(|o| o["groups_added"].as_u64())
        .sum();
    ctx.emit(
        json!({ "meetings": outcomes, "groups_added": groups_added }),
        |out| {
            for o in &outcomes {
                if let Some(e) = o["path_error"].as_str() {
                    writeln!(out, "skipped {e}")?;
                } else if let Some(why) = o["skipped"].as_str() {
                    writeln!(
                        out,
                        "{}  skipped: {why}",
                        o["meeting_id"].as_str().unwrap_or("?")
                    )?;
                } else if let Some(why) = o["follow_up_error"].as_str() {
                    writeln!(
                        out,
                        "{}  {} group(s) added; speakers {} -> {} (follow-up error: {why})",
                        o["meeting_id"].as_str().unwrap_or("?"),
                        o["groups_added"],
                        o["speakers_before"],
                        o["speakers_after"]
                    )?;
                } else {
                    writeln!(
                        out,
                        "{}  {} group(s) added; speakers {} -> {}",
                        o["meeting_id"].as_str().unwrap_or("?"),
                        o["groups_added"],
                        o["speakers_before"],
                        o["speakers_after"]
                    )?;
                }
            }
            writeln!(out, "{groups_added} group(s) added.")
        },
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use broscribe_core::Library;
    use broscribe_core::schema::Person;
    use serde_json::Value;

    use super::super::retention::tests::run;

    fn person(root: &Path, name: &str) -> String {
        let lib = Library::open(root.join("library")).unwrap();
        let p = Person::new(lib.new_person_id(), name);
        lib.write(|tx| tx.save_person(&p)).unwrap();
        p.id.to_string()
    }

    #[test]
    fn a_blocked_photo_keeps_forget_pending() {
        let tmp = tempfile::tempdir().unwrap();
        let id = person(tmp.path(), "Alex Example");
        let photo = broscribe_integrations::account_dir(
            &tmp.path().join("data"),
            broscribe_integrations::IntegrationId::Google,
        )
        .join("photos")
        .join(format!("{id}.img"));
        std::fs::create_dir_all(&photo).unwrap();

        let (code, value) = run(tmp.path(), &["people", "forget", &id, "--yes"]);
        assert_eq!(code, 1, "{value}");
        assert_eq!(value["error"]["code"], "cleanup_pending", "{value}");
        let (code, shown) = run(tmp.path(), &["people", "show", &id]);
        assert_eq!(code, 0, "{shown}");
    }

    #[test]
    fn an_edit_is_undone_once_by_its_undo_id() {
        let tmp = tempfile::tempdir().unwrap();
        let id = person(tmp.path(), "Alex Example");
        let (code, edited) = run(
            tmp.path(),
            &[
                "people",
                "edit",
                &id,
                "--name",
                "Alex Renamed",
                "--alias",
                "+Al",
            ],
        );
        assert_eq!(code, 0, "{edited}");
        assert_eq!(edited["changed"], true);
        assert_eq!(edited["person"]["name"], "Alex Renamed");
        assert_eq!(edited["fields"], serde_json::json!(["name", "aliases"]));
        assert!(edited["revision"]["revision"].is_string());
        let undo_id = edited["undo_id"].as_str().unwrap().to_owned();

        let (code, undone) = run(
            tmp.path(),
            &["people", "undo-edit", &id, "--undo-id", &undo_id],
        );
        assert_eq!(code, 0, "{undone}");
        assert_eq!(undone["person"]["name"], "Alex Example");
        assert_eq!(undone["person"]["aliases"], serde_json::json!([]));
        assert_eq!(undone["undo_id"], Value::Null);

        let (code, again) = run(
            tmp.path(),
            &["people", "undo-edit", &id, "--undo-id", &undo_id],
        );
        assert_ne!(code, 0);
        assert_eq!(again["error"]["code"], "undo_unavailable");
    }

    #[test]
    fn speakers_merge_auto_all_batches_continue_past_errors_and_preserve_follow_up() {
        use broscribe_core::config::Config;
        use broscribe_core::index::Index;
        use broscribe_core::schema::{
            Centroid, Meeting, ProcessingStatus, Segment, Source, Speaker,
        };
        use broscribe_core::{MeetingId, SpeakerId};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let mut config = Config::default();
        let model = config.profile.speaker_embedding.clone();
        config.identity.entry(model.clone()).or_default().auto_merge = Some(0.8);
        config.save(&tmp.path().join("data")).unwrap();

        let make_meeting = |idx: u32, groupable: bool| {
            let id = MeetingId::parse(&format!("m-{idx:06x}")).unwrap();
            let mut m = Meeting::new(id, Source::Import, broscribe_core::schema::now());
            m.processing.status = ProcessingStatus::Done;
            m.title = Some(format!("Batch meeting {idx}"));
            let s1 = SpeakerId::new(1).unwrap();
            let s2 = SpeakerId::new(2).unwrap();
            let mut spk1 = Speaker::new(s1, "t0");
            spk1.talk_s = 10.0;
            spk1.centroid = Some(Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 3));
            m.speakers.push(spk1);
            if groupable {
                let mut spk2 = Speaker::new(s2, "t0");
                spk2.talk_s = 10.0;
                spk2.centroid = Some(Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 3));
                m.speakers.push(spk2);
            }
            m.segments.push(Segment {
                id: 0,
                track: "t0".into(),
                speaker: Some(s1),
                start: 0.0,
                end: 2.0,
                text: "hello".into(),
                original_text: None,
                words: Vec::new(),
                speech_overlap: Vec::new(),
            });
            m
        };

        // 35 meetings span two 32-meeting batches: m-000001..m-000005 are
        // groupable (exercising the 4-write turn budget in batch 1) and
        // m-000023 is groupable in batch 2 after a corrupt folder in between.
        let mut all_meetings = Vec::new();
        for idx in 1..=35u32 {
            let groupable = idx <= 5 || idx == 35;
            all_meetings.push(make_meeting(idx, groupable));
        }
        lib.write(|tx| {
            let mut index = Index::open(tx.root())?;
            for m in &all_meetings {
                tx.create_meeting_dir(m)?;
                tx.save_meeting(m)?;
                index.upsert_meeting(tx, m)?;
            }
            Ok(())
        })
        .unwrap();

        // Corrupt one meeting in batch 1's directory enumeration so `--all`
        // emits a path_error and still flushes both surrounding batches.
        let corrupt_dir = lib.meeting_dir(&all_meetings[32].id).unwrap();
        std::fs::write(corrupt_dir.join("meeting.json"), b"{not json").unwrap();

        let (code, value) = run(tmp.path(), &["speakers", "merge", "--auto", "--all"]);
        assert_eq!(code, 0, "{value}");
        assert_eq!(value["groups_added"], 6, "{value}");
        let rows = value["meetings"].as_array().unwrap();
        assert_eq!(rows.len(), 35, "{value}");
        assert!(rows.iter().any(|row| row["path_error"].is_string()));
        for idx in [0usize, 1, 2, 3, 4, 34] {
            let loaded = lib.load_meeting(&all_meetings[idx].id).unwrap();
            assert_eq!(loaded.speaker_groups.len(), 1, "idx {idx}");
        }

        // Targeted mode without `--all` stops on an error after committing an
        // earlier meeting, returning non-zero while keeping the committed merge.
        let m_extra = make_meeting(99, true);
        lib.write(|tx| {
            let mut index = Index::open(tx.root())?;
            tx.create_meeting_dir(&m_extra)?;
            tx.save_meeting(&m_extra)?;
            index.upsert_meeting(tx, &m_extra)
        })
        .unwrap();
        let (code, err) = run(
            tmp.path(),
            &[
                "speakers",
                "merge",
                "--auto",
                m_extra.id.as_str(),
                "m-ffffff",
            ],
        );
        assert_ne!(code, 0, "{err}");
        assert_eq!(err["error"]["code"], "not_found", "{err}");
        assert_eq!(
            lib.load_meeting(&m_extra.id).unwrap().speaker_groups.len(),
            1
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    fn speakers_merge_auto_runs_after_identity_on_assignment_only_repair_and_partial_fatal() {
        use broscribe_core::config::{Config, Retention};
        use broscribe_core::index::Index;
        use broscribe_core::schema::{
            Assignment, Centroid, GroupOrigin, Handling, Meeting, ProcessingStatus, Recording,
            RecordingState, Segment, Source, Speaker, SpeakerGroup, sha256_hex,
        };
        use broscribe_core::{MeetingId, PersonId, SpeakerId};

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let mut config = Config::default();
        let model = config.profile.speaker_embedding.clone();
        config.identity.entry(model.clone()).or_default().auto_merge = Some(0.8);
        // Immediate retention deletes owned recordings ONLY for meetings whose
        // `TranscriptRevision` reaches `after_identity` -> `retain_publications`.
        config.retention = Retention::DeleteImmediately {
            wait_until_named: false,
        };
        config.save(&tmp.path().join("data")).unwrap();

        let ana = Person::new(PersonId::parse("p-a1a1a1").unwrap(), "Ana Example");
        let audio_bytes = b"synthetic owned recording payload";
        let audio_sha = sha256_hex(audio_bytes);

        let attach_recording = |dir: &Path, m: &mut Meeting| {
            m.recording = Some(Recording {
                state: RecordingState::Available,
                handling: Handling::Copy,
                path: std::path::PathBuf::from("audio.wav"),
                original_path: None,
                sha256: audio_sha.clone(),
                bytes: audio_bytes.len() as u64,
                source_sha256: None,
                sources: Vec::new(),
                retention_override: None,
                delete_after: None,
            });
            let file = dir.join("audio.wav");
            std::fs::write(&file, audio_bytes).unwrap();
            broscribe_core::ledger::Store::library(lib.root())
                .record(
                    &broscribe_core::ledger::Owner::Meeting(m.id.clone()),
                    &file,
                    broscribe_core::ledger::Kind::Recording,
                )
                .unwrap();
        };

        // 1) Assignment-only repair: existing group `(S1, S2)` where S1 has an
        // Auto assignment to Ana that member S2 rejected. Neither `groups_added`
        // nor `speakers_after` changes, yet `after_identity` must still run!
        let repair_id = MeetingId::parse("m-00a101").unwrap();
        let mut m_repair = Meeting::new(
            repair_id.clone(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        m_repair.processing.status = ProcessingStatus::Done;
        let s1 = SpeakerId::new(1).unwrap();
        let s2 = SpeakerId::new(2).unwrap();
        let mut spk1 = Speaker::new(s1, "t0");
        spk1.talk_s = 10.0;
        spk1.person_id = Some(ana.id.clone());
        spk1.assignment = Assignment::Auto;
        spk1.centroid = Some(Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 3));
        let mut spk2 = Speaker::new(s2, "t0");
        spk2.talk_s = 10.0;
        spk2.rejected_person_ids.push(ana.id.clone());
        spk2.centroid = Some(Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 3));
        m_repair.speakers = vec![spk1, spk2];
        m_repair.speaker_groups.push(SpeakerGroup {
            id: "G1".into(),
            kept: s1,
            members: vec![s2],
            origin: GroupOrigin::Auto { score: 0.95 },
            at: m_repair.created_at,
        });
        m_repair.segments.push(Segment {
            id: 0,
            track: "t0".into(),
            speaker: Some(s1),
            start: 0.0,
            end: 2.0,
            text: "hello".into(),
            original_text: None,
            words: Vec::new(),
            speech_overlap: Vec::new(),
        });

        // 2) Targeted partial fatal: m_partial groups cleanly before `m-ffffff`
        // fails with `not_found`; `after_identity` must still run for m_partial.
        let partial_id = MeetingId::parse("m-00a102").unwrap();
        let mut m_partial = Meeting::new(
            partial_id.clone(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        m_partial.processing.status = ProcessingStatus::Done;
        let mut ps1 = Speaker::new(s1, "t0");
        ps1.talk_s = 10.0;
        ps1.centroid = Some(Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 3));
        let mut ps2 = Speaker::new(s2, "t0");
        ps2.talk_s = 10.0;
        ps2.centroid = Some(Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 3));
        m_partial.speakers = vec![ps1, ps2];
        m_partial.segments.push(Segment {
            id: 0,
            track: "t0".into(),
            speaker: Some(s1),
            start: 0.0,
            end: 2.0,
            text: "world".into(),
            original_text: None,
            words: Vec::new(),
            speech_overlap: Vec::new(),
        });

        let (repair_dir, partial_dir) = lib
            .write(|tx| {
                tx.save_person(&ana)?;
                let d1 = tx.create_meeting_dir(&m_repair)?;
                let d2 = tx.create_meeting_dir(&m_partial)?;
                Ok((d1, d2))
            })
            .unwrap();
        attach_recording(&repair_dir, &mut m_repair);
        attach_recording(&partial_dir, &mut m_partial);
        lib.write(|tx| {
            let mut index = Index::open(tx.root())?;
            tx.save_meeting(&m_repair)?;
            index.upsert_meeting(tx, &m_repair)?;
            tx.save_meeting(&m_partial)?;
            index.upsert_meeting(tx, &m_partial)
        })
        .unwrap();

        let repair_audio = lib.meeting_dir(&repair_id).unwrap().join("audio.wav");
        let partial_audio = lib.meeting_dir(&partial_id).unwrap().join("audio.wav");
        assert!(repair_audio.exists());
        assert!(partial_audio.exists());

        // Run assignment-only repair via `--auto --all`? Run targeted on m_repair
        // first so m_partial stays untouched for step 2.
        let (code, value) = run(
            tmp.path(),
            &["speakers", "merge", "--auto", repair_id.as_str()],
        );
        assert_eq!(code, 0, "{value}");
        assert_eq!(value["groups_added"], 0, "{value}");
        assert_eq!(
            lib.load_meeting(&repair_id)
                .unwrap()
                .speaker(s1)
                .unwrap()
                .person_id,
            None
        );
        assert!(
            !repair_audio.exists(),
            "assignment-only repair publication must trigger after_identity retention"
        );

        // Run targeted batch where m_partial commits before m-ffffff fails.
        let (code, err) = run(
            tmp.path(),
            &[
                "speakers",
                "merge",
                "--auto",
                partial_id.as_str(),
                "m-ffffff",
            ],
        );
        assert_ne!(code, 0, "{err}");
        assert_eq!(err["error"]["code"], "not_found", "{err}");
        assert!(
            !partial_audio.exists(),
            "committed meeting before targeted fatal error must still receive after_identity follow-up"
        );

        // 3) Under `--all`, a post-save follow-up failure (e.g. rendered
        // `meeting.md` dir sync error after canonical `meeting.json` rename)
        // once auto-grouping adds a group (`groups_added == 1`) and repairs a
        // rejected assignment must report the committed outcome with
        // `follow_up_error` (never `skipped`), preserve `groups_added` in both
        // the row and aggregate total, and still trigger `after_identity`.
        let late_id = MeetingId::parse("m-00a103").unwrap();
        let mut m_late = Meeting::new(
            late_id.clone(),
            Source::Import,
            broscribe_core::schema::now(),
        );
        m_late.processing.status = ProcessingStatus::Done;
        let mut ls1 = Speaker::new(s1, "t0");
        ls1.talk_s = 10.0;
        ls1.person_id = Some(ana.id.clone());
        ls1.assignment = Assignment::Auto;
        ls1.centroid = Some(Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 3));
        let mut ls2 = Speaker::new(s2, "t0");
        ls2.talk_s = 10.0;
        ls2.rejected_person_ids.push(ana.id.clone());
        ls2.centroid = Some(Centroid::new(&model, &[1.0, 0.0, 0.0, 0.0], 3));
        m_late.speakers = vec![ls1, ls2];
        m_late.segments.push(Segment {
            id: 0,
            track: "t0".into(),
            speaker: Some(s1),
            start: 0.0,
            end: 2.0,
            text: "late".into(),
            original_text: None,
            words: Vec::new(),
            speech_overlap: Vec::new(),
        });
        let late_dir = lib
            .write(|tx| {
                let d = tx.create_meeting_dir(&m_late)?;
                let weak = broscribe_core::schema::Voiceprint {
                    id: "vp-weak-late".into(),
                    model: model.clone(),
                    dim: 4,
                    vector_b64: broscribe_core::schema::encode_vector(&[1.0, 0.0, 0.0, 0.0]),
                    source: broscribe_core::schema::VoiceprintSource {
                        kind: broscribe_core::schema::VoiceprintKind::Auto,
                        meeting_id: Some(late_id.clone()),
                        sha256: None,
                        start: 0.0,
                        end: 2.0,
                        ranges: Vec::new(),
                        speaker_id: Some(s1),
                        speaker_track: Some("t0".into()),
                        speaker_namespace: String::new(),
                        line: None,
                    },
                    device: None,
                    strength: broscribe_core::schema::Strength::Weak,
                    created_at: broscribe_core::schema::now(),
                };
                tx.upsert_voiceprints(&ana.id, vec![weak])?;
                Ok(d)
            })
            .unwrap();
        attach_recording(&late_dir, &mut m_late);
        lib.write(|tx| {
            let mut index = Index::open(tx.root())?;
            tx.save_meeting(&m_late)?;
            index.upsert_meeting(tx, &m_late)
        })
        .unwrap();
        let late_audio = late_dir.join("audio.wav");
        assert!(late_audio.exists());

        broscribe_core::fsutil::fail_next_dir_sync_for(Some(broscribe_core::paths::MEETING_MD));
        let (code, value) = run(tmp.path(), &["speakers", "merge", "--auto", "--all"]);
        assert_eq!(code, 0, "{value}");
        assert_eq!(
            value["groups_added"], 1,
            "aggregate groups_added must include CommittedWithError: {value}"
        );
        let late_row = value["meetings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["meeting_id"] == late_id.as_str())
            .expect("late meeting row");
        assert_eq!(late_row["groups_added"], 1, "{late_row}");
        assert!(
            late_row["follow_up_error"].is_string(),
            "committed late failure must report follow_up_error: {late_row}"
        );
        assert!(
            late_row.get("skipped").is_none() || late_row["skipped"].is_null(),
            "committed meeting must not be reported as skipped: {late_row}"
        );
        assert!(
            !late_audio.exists(),
            "committed late failure under --all must still receive after_identity retention"
        );
    }
}
