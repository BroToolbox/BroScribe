//! Saved recording availability, playback clips and timeline annotations.

use std::collections::HashMap;
use std::io::{BufRead as _, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use broscribe_core::cleanup::CheckedExportDir;
use broscribe_core::library::TolerantMeetingLookup;
use broscribe_core::ops::{
    Clip, ClipFiles, ClipSource, ClipUnavailableReason, enqueue_playback_cache, locate_clip,
    locate_meeting_clip_at,
};
use broscribe_core::passages::PassageReport;
use broscribe_core::render::{PeopleLookup, format_hms};
use broscribe_core::schema::{Meeting, Recording, RecordingState, Voiceprint};
use broscribe_core::transcript::{self, TranscriptFilter};
use broscribe_core::{Error, Library, MeetingId, PersonId, Result, ops};
use broscribe_pipeline::audio::{
    Samples as _, TARGET_RATE, decode_ranges_16k, playback_clip_checked,
};
use broscribe_pipeline::worker::wav_16k_bytes;
use serde::Serialize;
use serde_json::json;

use crate::{Ctx, args::parse_clock};

const MAX_CLIP_SPEC_BYTES: u64 = 1 << 20;

fn recording_changed_error() -> Error {
    Error::Service {
        code: "recording_changed",
        message: "The recording changed since this clip was chosen.".into(),
    }
}

fn clip_audio(files: ClipFiles) -> Result<PathBuf> {
    match files {
        ClipFiles::Found { audio, .. } => Ok(audio),
        ClipFiles::Unavailable(ClipUnavailableReason::SampleRecordingReplaced) => {
            Err(recording_changed_error())
        }
        ClipFiles::Unavailable(_) => Err(Error::NotFound("source audio for this clip".into())),
    }
}

fn line_changed_error() -> Error {
    Error::Service {
        code: "line_changed",
        message: "The transcript line changed since this clip was chosen.".into(),
    }
}

fn read_clip_spec_stdin(ctx: &Ctx<'_>) -> Result<(crate::cli::MeetingClipSpec, Arc<AtomicBool>)> {
    let cancel = Arc::new(AtomicBool::new(false));
    if let Some(input) = ctx.request_input.as_deref() {
        let line = input.lines().next().unwrap_or(input);
        let spec: crate::cli::MeetingClipSpec = serde_json::from_str(line)
            .map_err(|e| Error::InvalidInput(format!("meeting clip input on stdin: {e}")))?;
        return Ok((spec, cancel));
    }
    if ctx.request_cancel.is_some() {
        return Err(Error::Internal("missing MCP input for meeting clip".into()));
    }
    let mut reader = std::io::BufReader::new(std::io::stdin());
    let mut line = String::new();
    let n = reader
        .by_ref()
        .take(MAX_CLIP_SPEC_BYTES + 1)
        .read_line(&mut line)
        .map_err(|e| Error::io("reading meeting clip input from stdin", e))?;
    if n as u64 > MAX_CLIP_SPEC_BYTES {
        return Err(Error::InvalidInput(
            "meeting clip input on stdin is too large".into(),
        ));
    }
    let spec: crate::cli::MeetingClipSpec = serde_json::from_str(line.trim())
        .map_err(|e| Error::InvalidInput(format!("meeting clip input on stdin: {e}")))?;
    if spec.cancel_on_stdin_eof {
        let flag = cancel.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            flag.store(true, Ordering::SeqCst);
        });
    }
    Ok((spec, cancel))
}

fn verify_checked_line(
    meeting: &Meeting,
    from: f64,
    to: f64,
    checks: &[crate::cli::ClipSegmentCheck],
) -> Result<()> {
    if checks.is_empty() {
        return Err(line_changed_error());
    }
    let ids: Vec<u32> = checks.iter().map(|c| c.id).collect();
    let Some(fps) = ops::unique_line_fingerprints(meeting, &ids) else {
        return Err(line_changed_error());
    };
    if fps.iter().zip(checks).any(|(fp, c)| *fp != c.fingerprint) {
        return Err(line_changed_error());
    }
    let people = PeopleLookup::default();
    let lines = transcript::merge_lines(&transcript::transcript(
        meeting,
        &people,
        &TranscriptFilter::default(),
    ));
    let Some(line) = lines.into_iter().find(|line| line.segment_ids == ids) else {
        return Err(line_changed_error());
    };
    if (line.start - from).abs() > 1e-6 || (line.end - to).abs() > 1e-6 {
        return Err(line_changed_error());
    }
    Ok(())
}

pub(super) fn check_recording(ctx: &mut Ctx<'_>, meeting: &str) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let id = super::meeting_id(meeting)?;
    let m = ops::reconcile_recording(&lib, &id)?;
    let path = ops::expected_recording_path(&lib, &m)?;
    let state = m.recording.map(|r| r.state);
    ctx.emit(
        json!({"meeting_id": id, "state": state, "path": path}),
        |out| {
            writeln!(
                out,
                "{id}: {}",
                state.map_or("no recording", |s| match s {
                    RecordingState::Available => "available",
                    RecordingState::Missing => "missing",
                    RecordingState::Deleted => "deleted",
                })
            )
        },
    )
}

fn available(recording: Option<&Recording>) -> Result<&Recording> {
    recording
        .filter(|r| r.state == RecordingState::Available)
        .ok_or_else(|| Error::NotFound("available meeting recording".into()))
}

pub(super) fn prepare_audio(ctx: &mut Ctx<'_>, meeting: &str) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let id = super::meeting_id(meeting)?;
    let m = ops::reconcile_recording(&lib, &id)?;
    let rec = available(m.recording.as_ref())?;
    let verified = ops::ready_playback_cache(&lib, &ctx.paths.cache_dir, &id, &rec.sha256)?;
    let ready = verified.is_some();
    let cache = match verified {
        Some(path) => path,
        None => ops::playback_cache_candidate(&ctx.paths.cache_dir, m.started_at, &rec.sha256, 1)?,
    };
    let job = if ready {
        None
    } else {
        let job = enqueue_playback_cache(&lib, &id, &rec.sha256)?;
        super::kick_agent(ctx)?;
        Some(job)
    };
    ctx.emit(
        json!({"meeting_id": id, "ready": ready, "job_id": job, "cache": cache}),
        |out| match job {
            Some(job) => writeln!(out, "Playback cache queued ({job})."),
            None => writeln!(out, "The playback copy is ready."),
        },
    )
}

pub(super) fn meeting_clip(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    from: &str,
    to: &str,
    out: Option<&Path>,
    spec_stdin: bool,
) -> Result<()> {
    let id = super::meeting_id(meeting)?;
    let lib = ctx.library_existing(&ctx.config()?)?;
    let (path, sha256, expect_segments, cancel) = if spec_stdin {
        let (spec, cancel) = read_clip_spec_stdin(ctx)?;
        (
            spec.out,
            spec.recording_sha256,
            spec.expect_segments,
            cancel,
        )
    } else {
        let out = out
            .ok_or_else(|| Error::InvalidInput("give a WAV file path".into()))?
            .to_path_buf();
        (out, None, None, Arc::new(AtomicBool::new(false)))
    };
    let clip = Clip {
        source: ClipSource::Meeting {
            meeting_id: id,
            sha256,
        },
        start_s: parse_clock(from)?,
        end_s: parse_clock(to)?,
    };
    let stop = ctx.stop_check(&cancel);
    write_clip(
        ctx,
        &lib,
        &clip,
        &path,
        spec_stdin,
        expect_segments.as_deref(),
        &stop,
    )
}

fn write_clip(
    ctx: &mut Ctx<'_>,
    lib: &Library,
    clip: &Clip,
    path: &Path,
    verify_owned: bool,
    expect_segments: Option<&[crate::cli::ClipSegmentCheck]>,
    stop: &Arc<dyn Fn() -> bool + Send + Sync>,
) -> Result<()> {
    let (from, to) = (clip.start_s, clip.end_s);
    if !from.is_finite() || !to.is_finite() || from < 0.0 || to <= from {
        return Err(Error::InvalidInput("clip requires 0 <= start < end".into()));
    }
    let (checked_dir, name) = if ctx.request_library.is_some() {
        super::export::mcp_export_destination(ctx.data_dir(), lib.root(), path, "wav")?
    } else {
        let name = path
            .file_name()
            .ok_or_else(|| Error::InvalidInput("give a WAV file path".into()))?
            .to_os_string();
        let parent = super::export::outside_profile_parent(ctx.data_dir(), lib.root(), path)?
            .ok_or_else(|| {
                let exists = path
                    .parent()
                    .map(|p| {
                        if p.as_os_str().is_empty() {
                            Path::new(".")
                        } else {
                            p
                        }
                    })
                    .and_then(|p| p.canonicalize().ok())
                    .is_some_and(|p| p.is_dir());
                if exists {
                    Error::Service {
                        code: "destination_inside_profile",
                        message: "Choose a folder outside the library and data folder.".into(),
                    }
                } else {
                    Error::InvalidInput("choose an existing destination folder".into())
                }
            })?;
        (CheckedExportDir::open(parent)?, name)
    };
    let destination = checked_dir.path().join(&name);
    let path_text = super::export::export_path_text(&destination)?.to_owned();
    if checked_dir.entry_exists(&name)? {
        return Err(Error::AlreadyExists(path_text));
    }
    let cache = &ctx.paths.cache_dir;
    let checked_clip = verify_owned
        || expect_segments.is_some()
        || matches!(
            &clip.source,
            ClipSource::Meeting {
                sha256: Some(_),
                ..
            }
        );
    let (files, meeting_state) = match &clip.source {
        ClipSource::Meeting { meeting_id, sha256 } => {
            let (dir, version, m) = if expect_segments.is_some() {
                lib.find_meeting_without_words_versioned(meeting_id)?
            } else if checked_clip {
                lib.find_meeting_without_segments_versioned(meeting_id)?
            } else {
                let (dir, m) = lib.find_meeting_without_segments(meeting_id)?;
                (dir, None, m)
            };
            if let Some(checks) = expect_segments {
                verify_checked_line(&m, from, to, checks)?;
            }
            let files = locate_meeting_clip_at(lib, cache, &dir, &m, sha256.as_deref())?;
            (
                files,
                Some((meeting_id.clone(), sha256.clone(), dir, version, m)),
            )
        }
        source => (locate_clip(lib, cache, source)?, None),
    };
    let audio = clip_audio(files)?;
    let check_stop = |ctx: &Ctx<'_>| -> Result<()> {
        if stop() {
            return Err(crate::mcp::cancelled());
        }
        ctx.check_request_cancelled()
    };
    check_stop(ctx)?;
    let start = (from * f64::from(TARGET_RATE)).round() as usize;
    let end = (to * f64::from(TARGET_RATE)).round() as usize;
    let samples = if let Some((_, _, _, _, m)) = &meeting_state {
        playback_clip_checked(
            lib,
            &ctx.deps.decoder,
            m,
            start..end,
            checked_clip,
            expect_segments.is_some(),
            stop.as_ref(),
        )
        .map_err(|e| {
            if ops::is_recording_changed(&e) {
                recording_changed_error()
            } else {
                e
            }
        })?
    } else {
        let kept = decode_ranges_16k(&ctx.deps.decoder, &audio, &[(from, to)])?;
        if end <= kept.total() {
            Some(kept.part(start..end)?.to_vec())
        } else {
            None
        }
    }
    .filter(|s| !s.is_empty())
    .ok_or_else(|| Error::InvalidInput("clip range falls outside the recording".into()))?;
    let bytes = wav_16k_bytes(&samples)?;
    check_stop(ctx)?;
    if checked_clip
        && let Some((meeting_id, sha256, dir, version, m)) = &meeting_state
        && (version.is_none() || lib.meeting_json_version(dir) != *version)
    {
        let (new_dir, new_m) = if expect_segments.is_some() {
            lib.find_meeting_without_words(meeting_id)?
        } else {
            lib.find_meeting_without_segments(meeting_id)?
        };
        if let Some(checks) = expect_segments {
            verify_checked_line(&new_m, from, to, checks)?;
        }
        let expected_sha = sha256
            .as_deref()
            .or_else(|| m.recording.as_ref().map(|r| r.sha256.as_str()));
        let files = locate_meeting_clip_at(lib, cache, &new_dir, &new_m, expected_sha)?;
        clip_audio(files)?;
    }
    check_stop(ctx)?;
    checked_dir.write_new_private_file(&name, &bytes)?;
    ctx.emit(
        json!({"path": path_text, "from_s": from, "to_s": to}),
        |out| writeln!(out, "Saved {path_text}"),
    )
}

/// The CLI projects provenance only. Voice embeddings never leave the library.
#[derive(Serialize)]
struct Sample<'a> {
    id: &'a str,
    model: &'a str,
    device: Option<&'a str>,
    kind: broscribe_core::schema::VoiceprintKind,
    strength: broscribe_core::schema::Strength,
    created_at: chrono::DateTime<chrono::FixedOffset>,
    meeting_id: Option<&'a MeetingId>,
    meeting_title: Option<String>,
    meeting_date: Option<chrono::DateTime<chrono::FixedOffset>>,
    from_s: f64,
    to_s: f64,
    duration_s: f64,
    audio_available: bool,
}

/// Meetings read for sample rows, by ID (`None`: unreadable).
type Meetings = HashMap<MeetingId, Option<(PathBuf, Meeting)>>;
type ClipAvailability = HashMap<(MeetingId, Option<String>), bool>;

fn sample_row<'a, 'lib>(
    lib: &'lib Library,
    cache: &Path,
    lookup: &mut Option<Option<TolerantMeetingLookup<'lib>>>,
    person: &PersonId,
    vp: &'a Voiceprint,
    meetings: &mut Meetings,
    availability: &mut ClipAvailability,
) -> Result<Sample<'a>> {
    let source = &vp.source;
    let found = source.meeting_id.as_ref().and_then(|id| {
        meetings
            .entry(id.clone())
            .or_insert_with(|| {
                let lookup = lookup
                    .get_or_insert_with(|| lib.meeting_lookup_tolerant().ok())
                    .as_ref()?;
                lookup.find_without_words(id).ok()
            })
            .as_ref()
    });
    let meeting = found.map(|(_, m)| m);
    // The stretch `people clip` exports ([`ops::clip_of_sample`]).
    let clip = ops::clip_of_sample_in_meeting(meeting, person, source);
    let audio_available = match &clip {
        Some(clip) => match &clip.source {
            ClipSource::Meeting { meeting_id, sha256 } => {
                let key = (meeting_id.clone(), sha256.clone());
                if let Some(&cached) = availability.get(&key) {
                    cached
                } else {
                    let files = match found {
                        Some((dir, m)) if &m.id == meeting_id => {
                            locate_meeting_clip_at(lib, cache, dir, m, sha256.as_deref())?
                        }
                        _ => locate_clip(lib, cache, &clip.source)?,
                    };
                    let ok = matches!(files, ClipFiles::Found { .. });
                    availability.insert(key, ok);
                    ok
                }
            }
            ClipSource::Enrollment { .. } => {
                matches!(
                    locate_clip(lib, cache, &clip.source)?,
                    ClipFiles::Found { .. }
                )
            }
        },
        None => false,
    };
    // The stretch `people clip` exports, not the stored span across turns.
    let (from_s, to_s) = clip.map_or((source.start, source.end), |c| (c.start_s, c.end_s));
    Ok(Sample {
        id: &vp.id,
        model: &vp.model,
        device: vp.device.as_deref(),
        kind: source.kind,
        strength: vp.strength,
        created_at: vp.created_at,
        meeting_id: source.meeting_id.as_ref(),
        meeting_title: meeting.and_then(|m| m.title.clone()),
        meeting_date: meeting.map(|m| m.started_at),
        from_s,
        to_s,
        duration_s: (to_s - from_s).max(0.0),
        audio_available,
    })
}

pub(super) fn samples(ctx: &mut Ctx<'_>, reference: &str) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let id = super::require_person_id(&lib, reference)?;
    let prints = lib.load_voiceprints(&id)?;
    let mut lookup = None;
    let mut meetings = Meetings::new();
    let mut availability = ClipAvailability::new();
    let rows = prints
        .embeddings
        .iter()
        .map(|vp| {
            sample_row(
                &lib,
                &ctx.paths.cache_dir,
                &mut lookup,
                &id,
                vp,
                &mut meetings,
                &mut availability,
            )
        })
        .collect::<Result<Vec<_>>>()?;
    ctx.emit_lazy(
        || json!({"person_id": id, "samples": rows}),
        |out| {
            if rows.is_empty() {
                writeln!(out, "No voice samples.")?;
            }
            for row in &rows {
                writeln!(
                    out,
                    "{}  {:?}  {:?}  {:.2}s  {}  {}",
                    row.id,
                    row.kind,
                    row.strength,
                    row.duration_s,
                    row.meeting_title.as_deref().unwrap_or(""),
                    if row.audio_available {
                        "Audio available"
                    } else {
                        "Audio no longer available"
                    }
                )?;
            }
            Ok(())
        },
    )
}

pub(super) fn person_clip(
    ctx: &mut Ctx<'_>,
    reference: &str,
    sample: &str,
    path: &Path,
) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let id = super::require_person_id(&lib, reference)?;
    let prints = lib.load_voiceprints(&id)?;
    let clip = prints
        .embeddings
        .iter()
        .find(|vp| vp.id == sample)
        .and_then(|vp| ops::clip_of_sample(&lib, &id, &vp.source))
        .ok_or_else(|| Error::NotFound("playable voice sample".into()))?;
    let cancel = Arc::new(AtomicBool::new(false));
    let stop = ctx.stop_check(&cancel);
    write_clip(ctx, &lib, &clip, path, false, None, &stop)
}

/// One bookmark or note, as the meeting view's timeline shows it.
#[derive(Serialize)]
struct Marker<'a> {
    kind: &'static str,
    at_s: f64,
    text: Option<&'a str>,
}

/// Bookmarks and notes in recording-time order, bookmarks first on a tie
/// (the order of the saved transcript's markers and the notes export).
fn markers(m: &broscribe_core::schema::Meeting) -> Vec<Marker<'_>> {
    let mut rows: Vec<_> = m
        .bookmarks
        .iter()
        .map(|b| Marker {
            kind: "bookmark",
            at_s: b.at_s,
            text: b.label.as_deref(),
        })
        .chain(m.notes.iter().map(|n| Marker {
            kind: "note",
            at_s: n.at_s,
            text: Some(n.text.as_str()),
        }))
        .collect();
    rows.sort_by(|a, b| a.at_s.total_cmp(&b.at_s));
    rows
}

/// To the millisecond, so that `meeting bookmark --at` finds the same one.
fn position(at_s: f64) -> String {
    let ms = (at_s * 1000.0).round();
    format!("{}.{:03}", format_hms(ms / 1000.0), ms % 1000.0)
}

pub(super) fn bookmark(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    at: &str,
    label: Option<&str>,
    remove: bool,
) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let id = super::meeting_id(meeting)?;
    let mark = ops::bookmark(parse_clock(at)?, label);
    let (mark, _, warnings) = ops::with_index(&lib, |tx, index| {
        ops::edit_bookmark(tx, index, &id, &mark, remove, None)
    })?;
    super::write::note_followups(ctx, "Bookmark", &warnings);
    ctx.emit(
        json!({ "meeting_id": id, "bookmark": mark, "removed": remove, "followup_warnings": warnings }),
        |out| writeln!(out, "Bookmarks saved."),
    )
}

fn stale_review() -> Error {
    Error::Service {
        code: "passage_review_changed",
        message: "The meeting or library changed. Open the listening suggestions again.".into(),
    }
}

fn check_review(ctx: &Ctx<'_>, lib: &Library, report: &PassageReport) -> Result<()> {
    let current = ctx.library_existing(&ctx.config()?)?;
    if current.root() != lib.root() {
        return Err(stale_review());
    }
    let saved = current.load_meeting(&report.meeting_id)?;
    if !report.matches(&saved)
        || report.audio_available != ops::recording_available(&current, &saved)
    {
        return Err(stale_review());
    }
    Ok(())
}

fn review_audio_error(error: Error) -> Error {
    if ops::is_recording_changed(&error) {
        recording_changed_error()
    } else {
        error
    }
}

// Never start the agent for a private comparison. The app also cancels its
// CLI child when a capture starts during a slow model load or recognition.
fn check_reading_idle(ctx: &Ctx<'_>) -> Result<()> {
    ctx.check_request_cancelled()?;
    if super::daemon::optional_call(ctx.data_dir(), broscribe_ipc::Call::RecordStatus)?
        .is_some_and(|state| !state["recording"].is_null())
    {
        return Err(Error::Service {
            code: "recording_active",
            message: "Wait until recording ends to compare this passage.".into(),
        });
    }
    Ok(())
}

pub(super) fn reread_passage(ctx: &mut Ctx<'_>, args: crate::cli::RereadArgs) -> Result<()> {
    use broscribe_core::config::normalize_language_tag;
    use broscribe_models::{Registry, Role};
    use broscribe_pipeline::passages::{self, ReadingRequest};

    let config = ctx.config()?;
    let lib = ctx.library_existing(&config)?;
    let saved = lib.load_meeting(&super::meeting_id(&args.meeting)?)?;
    let report = PassageReport::new(lib.root(), &saved, ops::recording_available(&lib, &saved))?;
    if report.revision != args.expect {
        return Err(stale_review());
    }
    // A reference can disappear between two model choices without a change
    // to meeting.json. The panel must also withdraw the previous reading.
    if !report.audio_available
        && saved
            .recording
            .as_ref()
            .is_some_and(|r| r.state == RecordingState::Available)
    {
        return Err(recording_changed_error());
    }
    let model = args.model.as_deref().unwrap_or(&config.profile.asr);
    let registry = Registry::load(ctx.data_dir())?;
    let entry = registry.require_as(model, Role::Asr)?;
    if !super::models::supports_this_platform(entry) {
        return Err(Error::Unsupported(
            "This speech model cannot run on this system.".into(),
        ));
    }
    // Activation is where the user can acknowledge an unverified licence.
    entry.check_license(model == config.profile.asr)?;
    let language = match args.lang.as_deref() {
        None => None,
        Some(s) if s.trim().eq_ignore_ascii_case("auto") => Some("auto".to_owned()),
        Some(s) => {
            let tag = normalize_language_tag(s)
                .ok_or_else(|| Error::InvalidInput("Expected a language tag or auto.".into()))?;
            if !entry.takes_language() || !entry.recognises_language(&tag) {
                return Err(Error::InvalidInput(
                    "This model cannot use the requested language hint. Try --lang auto.".into(),
                ));
            }
            Some(tag)
        }
    };
    check_reading_idle(ctx)?;
    let reading = passages::reread_passage(
        &lib,
        &ctx.deps.decoder,
        ctx.deps.models.as_ref(),
        &saved,
        &report,
        ReadingRequest {
            track: &args.track,
            range: (args.start, args.end),
            model,
            language: language.as_deref(),
            timing: args.timing,
        },
    )
    .map_err(review_audio_error)?;
    check_reading_idle(ctx)?;
    check_review(ctx, &lib, &report)?;
    ctx.emit(json!(reading), |out| {
        writeln!(
            out,
            "{} · {:.3}–{:.3} s · {}",
            reading.track, reading.start, reading.end, reading.model
        )?;
        if let Some(timing) = &reading.timing {
            writeln!(
                out,
                "Model load and recognition · {:.3} s · {:.3} s per second of audio",
                timing.elapsed_s, timing.rtf
            )?;
        }
        writeln!(out, "Saved lines touching the window\n{}", reading.original)?;
        writeln!(
            out,
            "Local reading with context (unsaved)\n{}",
            reading.text
        )
    })
}

pub(super) fn review_passages(
    ctx: &mut Ctx<'_>,
    meeting: &str,
    check_audio: bool,
    expect: Option<&str>,
) -> Result<()> {
    use broscribe_core::passages::{PassageReason, UncheckedReason};
    use broscribe_core::schema::ProcessingStatus;
    use broscribe_pipeline::passages;

    let lib = ctx.library_existing(&ctx.config()?)?;
    let id = super::meeting_id(meeting)?;
    let saved = lib.load_meeting(&id)?;
    let report = PassageReport::new(lib.root(), &saved, ops::recording_available(&lib, &saved))?;
    if expect.is_some_and(|r| r != report.revision) {
        return Err(stale_review());
    }

    let mut speech = None;
    if check_audio
        && report.audio_available
        && matches!(
            saved.processing.status,
            ProcessingStatus::Done | ProcessingStatus::Analyzed
        )
        && let Some(model) = saved
            .models
            .vad
            .as_deref()
            .filter(|id| !id.trim().is_empty())
    {
        ctx.check_request_cancelled()?;
        // Never substitute the current profile's detector for the one
        // recorded by the original analysis, or download a missing model.
        let mut vad = ctx.deps.models.load_vad(model)?;
        speech = Some(
            passages::check_audio(&lib, &ctx.deps.decoder, &saved, vad.as_mut())
                .map_err(review_audio_error)?,
        );
    }
    let report = passages::review_passages(report, &saved, speech.as_ref());
    ctx.check_request_cancelled()?;
    if check_audio {
        check_review(ctx, &lib, &report)?;
    }
    ctx.emit(json!(report), |out| {
        writeln!(out, "Meeting {id} · revision {}", report.revision)?;
        if !report.audio_available {
            writeln!(out, "Audio unavailable.")?;
        }
        if report.speech_checked {
            writeln!(
                out,
                "Speech checked on {}",
                report.checked_tracks.join(", ")
            )?;
        } else {
            writeln!(out, "Speech without text was not evaluated.")?;
        }
        for (track, reason) in &report.unchecked_tracks {
            let detail = match reason {
                UncheckedReason::NotRequested => "speech detection not requested",
                UncheckedReason::AudioUnavailable => "audio unavailable",
                UncheckedReason::MeetingNotReady => "meeting not ready",
                UncheckedReason::UnknownDetector => "original detector unknown",
                UncheckedReason::PossibleEcho => "possible system audio echo",
                UncheckedReason::IncompleteAudio => "incomplete audio",
            };
            writeln!(out, "{track} unchecked ({detail})")?;
        }
        for p in &report.passages {
            let reason = match p.reason {
                PassageReason::PossibleOmission => "Possible speech without text",
                PassageReason::Overlap => "Overlapping voices",
                PassageReason::ShortReply => "Short reply after a speaker change",
                PassageReason::PossibleSpeakerChange => "Check who gave this reply",
                PassageReason::Unavailable => "Recording interrupted",
            };
            write!(out, "{} {:.3}s", p.track, p.start)?;
            if p.end > p.start {
                write!(out, "–{:.3}s", p.end)?;
            }
            writeln!(out, "  {reason}")?;
        }
        Ok(())
    })
}

pub(super) fn timeline(ctx: &mut Ctx<'_>, meeting: &str) -> Result<()> {
    let lib = ctx.library_existing(&ctx.config()?)?;
    let id = super::meeting_id(meeting)?;
    let m = lib.load_meeting_without_words(&id)?;
    let rows = markers(&m);
    ctx.emit_lazy(
        || json!({"meeting_id": id, "bookmarks": m.bookmarks, "notes": m.notes, "timeline": rows}),
        |out| {
            if rows.is_empty() {
                writeln!(out, "No bookmarks or notes.")?;
            }
            for row in &rows {
                let kind = if row.kind == "note" {
                    "Note"
                } else {
                    "Bookmark"
                };
                match row.text.filter(|t| !t.trim().is_empty()) {
                    Some(text) => writeln!(out, "{} · {kind} · {text}", position(row.at_s))?,
                    None => writeln!(out, "{} · {kind}", position(row.at_s))?,
                }
            }
            Ok(())
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::schema::{Bookmark, Note};

    #[test]
    fn parity_timeline_lists_bookmarks_and_notes_in_recording_order() {
        let mut m = broscribe_core::schema::Meeting::new(
            MeetingId::parse("m-000001").unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        m.bookmarks.push(Bookmark {
            at_s: 6.0,
            label: None,
        });
        m.notes.push(Note {
            at_s: 2.0,
            text: "Synthetic note".into(),
        });
        m.notes.push(Note {
            at_s: 6.0,
            text: "Tied note".into(),
        });
        let rows = markers(&m);
        assert_eq!(rows.len(), 3);
        assert_eq!((rows[0].kind, rows[0].at_s), ("note", 2.0));
        assert_eq!((rows[1].kind, rows[1].text), ("bookmark", None));
        assert_eq!((rows[2].kind, rows[2].text), ("note", Some("Tied note")));
    }

    #[test]
    fn sample_listing_reports_the_stretch_person_clip_exports() {
        use broscribe_core::schema::{Strength, VoiceprintKind, VoiceprintSource};
        let dir = tempfile::tempdir().unwrap();
        let lib = Library::open(dir.path().join("library")).unwrap();
        let person = PersonId::parse("p-a1a1a1").unwrap();
        let vp = Voiceprint {
            id: "synthetic-sample".into(),
            model: "test-embedder".into(),
            dim: 0,
            vector_b64: String::new(),
            source: VoiceprintSource {
                kind: VoiceprintKind::Confirmation,
                meeting_id: Some(MeetingId::parse("m-000001").unwrap()),
                sha256: None,
                start: 10.0,
                end: 103.0,
                ranges: vec![[10.0, 12.0], [100.0, 103.0]],
                speaker_id: None,
                speaker_track: None,
                speaker_namespace: String::new(),
                line: None,
            },
            device: None,
            strength: Strength::Confirmed,
            created_at: broscribe_core::schema::now(),
        };
        let mut lookup = None;
        let row = sample_row(
            &lib,
            dir.path(),
            &mut lookup,
            &person,
            &vp,
            &mut Meetings::new(),
            &mut ClipAvailability::new(),
        )
        .unwrap();
        // `people clip` exports `clip_of_sample` of the sample with this ID.
        let clip = ops::clip_of_sample(&lib, &person, &vp.source).unwrap();
        assert_eq!((row.from_s, row.to_s), (clip.start_s, clip.end_s));
        assert_eq!(row.duration_s, clip.end_s - clip.start_s);
        assert_eq!((row.from_s, row.to_s, row.duration_s), (100.0, 103.0, 3.0));
    }

    #[test]
    fn cancel_during_revision_revalidation_leaves_destination_empty() {
        use broscribe_core::schema::{Handling, Recording, RecordingState};
        use broscribe_platform::fakes::FakePaths;
        use broscribe_platform::symphonia_decoder::SymphoniaDecoder;
        use broscribe_platform::{DecoderChain, MediaDecoder, MediaInfo, PcmSink};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct EditTitleAfterDecode {
            lib: Library,
            meeting_id: MeetingId,
        }

        impl MediaDecoder for EditTitleAfterDecode {
            fn name(&self) -> &str {
                "edit-title-after-decode"
            }
            fn probe(&self, path: &Path) -> Result<MediaInfo> {
                SymphoniaDecoder.probe(path)
            }
            fn decode(&self, path: &Path, sink: &mut dyn PcmSink) -> Result<MediaInfo> {
                let info = SymphoniaDecoder.decode(path, sink)?;
                let mut m = self.lib.load_meeting(&self.meeting_id)?;
                m.title = Some("Renamed mid-decode".into());
                self.lib.write(|tx| tx.save_meeting(&m))?;
                Ok(info)
            }
            fn decode_track(
                &self,
                path: &Path,
                index: usize,
                sink: &mut dyn PcmSink,
            ) -> Result<MediaInfo> {
                let info = SymphoniaDecoder.decode_track(path, index, sink)?;
                let mut m = self.lib.load_meeting(&self.meeting_id)?;
                m.title = Some("Renamed mid-decode".into());
                self.lib.write(|tx| tx.save_meeting(&m))?;
                Ok(info)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let lib = Library::open(tmp.path().join("library")).unwrap();
        let mut m = broscribe_core::schema::Meeting::new(
            MeetingId::parse("m-000099").unwrap(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        m.duration_s = 1.0;
        let dir = lib.write(|tx| tx.create_meeting_dir(&m)).unwrap();
        let wav_bytes = wav_16k_bytes(&vec![0.1f32; TARGET_RATE as usize]).unwrap();
        let audio_rel = "recording.wav";
        std::fs::write(dir.join(audio_rel), &wav_bytes).unwrap();
        let sha = broscribe_core::schema::sha256_hex(&wav_bytes);
        m.recording = Some(Recording {
            state: RecordingState::Available,
            handling: Handling::Copy,
            path: audio_rel.into(),
            original_path: None,
            bytes: wav_bytes.len() as u64,
            sha256: sha,
            source_sha256: None,
            sources: Vec::new(),
            retention_override: None,
            delete_after: None,
        });
        lib.write(|tx| tx.save_meeting(&m)).unwrap();
        let initial_ver = lib.meeting_json_version(&dir).unwrap();

        let out_dir = tmp.path().join("exports");
        std::fs::create_dir_all(&out_dir).unwrap();
        let out_path = out_dir.join("reval-cancelled.wav");

        let mut deps = crate::tests::deps();
        deps.paths = Box::new(FakePaths::new(tmp.path()));
        deps.decoder = DecoderChain::new(vec![Box::new(EditTitleAfterDecode {
            lib: Library::open(lib.root()).unwrap(),
            meeting_id: m.id.clone(),
        })]);
        let paths =
            broscribe_platform::paths::resolve_paths_from(deps.paths.as_ref(), |_| None).unwrap();
        std::fs::create_dir_all(&paths.data_dir).unwrap();

        // Allow the post-decode check (1st observation of the edited version),
        // then trip cancellation immediately after revision revalidation (2nd observation).
        let seen_after_edit = Arc::new(AtomicUsize::new(0));
        let lib_check = Library::open(lib.root()).unwrap();
        let dir_check = dir.clone();
        let seen_clone = Arc::clone(&seen_after_edit);
        let stop: Arc<dyn Fn() -> bool + Send + Sync> = Arc::new(move || {
            if lib_check.meeting_json_version(&dir_check) != Some(initial_ver) {
                return seen_clone.fetch_add(1, Ordering::SeqCst) >= 1;
            }
            false
        });
        let clip = Clip {
            source: ClipSource::Meeting {
                meeting_id: m.id.clone(),
                sha256: None,
            },
            start_s: 0.0,
            end_s: 0.5,
        };
        let (mut out_buf, mut err_buf) = (Vec::new(), Vec::new());
        let err = Ctx::scoped(
            &deps,
            true,
            None,
            paths,
            None,
            &mut out_buf,
            &mut err_buf,
            |ctx| write_clip(ctx, &lib, &clip, &out_path, true, None, &stop),
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                Error::Service {
                    code: "cancelled",
                    ..
                }
            ),
            "expected cancelled error, got {err:?}"
        );
        assert_eq!(seen_after_edit.load(Ordering::SeqCst), 2);
        assert!(
            std::fs::read_dir(&out_dir).unwrap().next().is_none(),
            "destination folder must stay empty when cancelled after revision revalidation"
        );
    }
}
