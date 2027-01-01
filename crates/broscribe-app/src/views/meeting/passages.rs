//! An opt-in, read-only review of the saved transcript. Only the explicit
//! audio check runs the detector. Checked passages live in this view alone.
use super::*;
use crate::model_catalog::{ModelRow, ModelsList, ROLE_ASR};
use crate::views::settings::args;
use crate::views::speaker_review::playback_status_line;
use broscribe_core::passages::{
    Passage, PassageReading, PassageReason, PassageReport, PassageSource, UncheckedReason,
    can_reread,
};
use gpui::component::{IconName, Selectable as _};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

#[derive(Default)]
pub(super) struct Review {
    pub(super) dialog: Option<gpui::component::dialog::DialogId>,
    capture_observer: Option<gpui::Subscription>,
    pending: Option<Pending>,
    report: Option<Arc<PassageReport>>,
    voices: Vec<Vec<VoiceSample>>,
    comparison: Option<(usize, Comparison)>,
    reading_focus: Vec<gpui::FocusHandle>,
    checked: Vec<(Passage, Assessment)>,
    pub(super) root: PathBuf,
    requested_audio: bool,
    failure: Option<Key>,
    audio_changed: bool,
    // A successful reread verifies only its own track, never a different
    // track or an unidentified mismatch from the full speech check.
    retry_track: Option<String>,
}

struct Comparison {
    // Keep at most the last two distinct successful models on this card.
    readings: Vec<PassageReading>,
    model: String,
    status: ReadingStatus,
}

enum ReadingStatus {
    Pending,
    Idle,
    Failed,
    Interrupted,
}

impl Comparison {
    fn accept(&mut self, r: PassageReading) {
        self.readings.retain(|prev| {
            prev.model != r.model
                && prev.revision == r.revision
                && prev.track == r.track
                && prev.start == r.start
                && prev.end == r.end
                && prev.original == r.original
        });
        if self.readings.len() == 2 {
            self.readings.remove(0);
        }
        self.readings.push(r);
        self.status = ReadingStatus::Idle;
    }
}

enum Request<'a> {
    Saved,
    Check(&'a Arc<PassageReport>),
    Reread(&'a Arc<PassageReport>, usize, &'a str),
}

enum Reply {
    Report(PassageReport, Vec<Vec<VoiceSample>>),
    Reading(PassageReading),
}

impl Review {
    fn may_compare(&self, track: &str) -> bool {
        !self.audio_changed || self.retry_track.as_deref() == Some(track)
    }

    fn reading(&self, ix: usize) -> bool {
        self.comparison
            .as_ref()
            .is_some_and(|(index, c)| *index == ix && matches!(c.status, ReadingStatus::Pending))
    }

    fn cancel_reading(&mut self, status: ReadingStatus) {
        if let (Some(pending), Some((_, c))) = (&self.pending, &mut self.comparison)
            && matches!(c.status, ReadingStatus::Pending)
        {
            // Hold the slot until the CLI and its process tree have exited.
            pending.0.store(true, Ordering::Release);
            c.status = status;
        }
    }

    // A delayed press must never use the same ordinal in a newer report.
    fn current(&self, shown: &Arc<PassageReport>) -> bool {
        self.report.as_ref().is_some_and(|r| Arc::ptr_eq(r, shown))
    }

    pub(super) fn active(&self) -> bool {
        self.dialog.is_some() || !self.checked.is_empty()
    }
}

struct Pending(Arc<AtomicBool>);

impl Drop for Pending {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

fn reason(reason: PassageReason) -> Key {
    match reason {
        PassageReason::PossibleOmission => Key::MeetingPassagesOmission,
        PassageReason::Overlap => Key::MeetingPassagesOverlap,
        PassageReason::ShortReply => Key::MeetingPassagesShort,
        PassageReason::PossibleSpeakerChange => Key::MeetingPassagesSameSpeaker,
        PassageReason::Unavailable => Key::MeetingPassagesGap,
    }
}

fn reading_models<'a>(
    models: &'a ModelsList,
    active: &'a str,
) -> impl Iterator<Item = &'a ModelRow> {
    models.rows.iter().filter(move |r| {
        r.installed()
            && r.platform_supported
            && (r.license_verified || r.id == active)
            && r.has_role(ROLE_ASR)
    })
}

pub(super) fn track<'a>(meeting: &Meeting, id: &'a str, cx: &App) -> &'a str {
    use broscribe_core::schema::TrackRole;
    match meeting.tracks.iter().find(|t| t.id == id).map(|t| t.role) {
        Some(TrackRole::Mic) => i18n::t(Key::PanelJournalTrackMic, cx),
        Some(TrackRole::System) => i18n::t(Key::PanelJournalTrackSystem, cx),
        _ if meeting.tracks.len() <= 1 => i18n::t(Key::PanelJournalTrackAudio, cx),
        _ => id,
    }
}

#[derive(Clone, Copy)]
struct VoiceSample {
    speaker: SpeakerId,
    start: f64,
    end: f64,
}

/// Nearby speakers are listening references, never proposed identities.
/// Build the index once off the UI thread, only for an open review.
fn voice_samples(meeting: &Meeting, report: &PassageReport) -> Vec<Vec<VoiceSample>> {
    let mut index = None;
    report
        .passages
        .iter()
        .take(5)
        .map(|p| {
            let mut samples = Vec::new();
            if !report.audio_available
                || !matches!(
                    p.reason,
                    PassageReason::Overlap
                        | PassageReason::ShortReply
                        | PassageReason::PossibleSpeakerChange
                )
            {
                return samples;
            }
            let clips = index.get_or_insert_with(|| ops::MeetingSampleClips::new(meeting));
            for speaker in clips.nearby_speakers(&p.track, p.start, p.end, 2.) {
                if let Some((start, end)) = clips.comparison_sample(speaker, (p.start, p.end)) {
                    samples.push(VoiceSample {
                        speaker,
                        start,
                        end,
                    });
                    if samples.len() == 2 {
                        break;
                    }
                }
            }
            samples
        })
        .collect()
}

/// The existing line picker changes the entire displayed line. Don't offer
/// that shortcut for a fragment of a merged turn or for ambiguous IDs.
fn correction_line(data: &MeetingData, p: &Passage) -> Option<usize> {
    let [id] = p.segment_ids.as_slice() else {
        return None;
    };
    let s = data.meeting.segments.get(*data.segment_indices.get(id)?)?;
    if data.meeting.processing.status != ProcessingStatus::Done
        || data.duplicate_segment_ids.contains(id)
        || s.track != p.track
        || !match p.reason {
            PassageReason::Overlap => !s.speech_overlap.is_empty(),
            PassageReason::ShortReply | PassageReason::PossibleSpeakerChange => {
                // At the clean-sample threshold a line correction could teach a voice.
                s.start == p.start && s.end == p.end && s.end - s.start < ops::MIN_CLEAN_S
            }
            _ => false,
        }
    {
        return None;
    }
    let at = data.lines.partition_point(|line| line.start < s.start);
    data.lines[at..]
        .iter()
        .take_while(|line| line.start == s.start)
        .position(|line| line.segment_ids == p.segment_ids)
        .map(|offset| at + offset)
}

/// Distinguish profiles that would otherwise read as the same person.
pub(super) fn review_label(
    data: &MeetingData,
    locale: Locale,
    person: Option<&PersonId>,
    label: String,
) -> String {
    if let Some(id) = person
        && let Some(name) = person_name_in(locale, &data.people, id)
        && data.people.iter().any(|other| {
            &other.id != id && person_name_in(locale, &data.people, &other.id) == Some(name)
        })
    {
        return i18n::fmt_in(
            locale,
            Key::ReviewProfile,
            &[("name", &label), ("id", id.short_hex())],
        );
    }
    label
}

fn context(data: &MeetingData, passage: &Passage, locale: Locale) -> String {
    // One displayed line may contain minutes of speech. Find the adjacent
    // segments within the merged turn, even for an omission without an ID.
    let at = data
        .lines
        .partition_point(|line| line.start < passage.start);
    let segment = |id: &u32| {
        data.segment_indices
            .get(id)
            .map(|&i| &data.meeting.segments[i])
    };
    data.lines[at.saturating_sub(1)..]
        .iter()
        .flat_map(|line| {
            let i = line
                .segment_ids
                .partition_point(|id| segment(id).is_some_and(|s| s.start < passage.start));
            line.segment_ids[i.saturating_sub(1)..]
                .iter()
                .filter_map(segment)
                .map(move |s| (line, s))
        })
        .take(3)
        .map(|(line, s)| {
            let label = review_label(
                data,
                locale,
                line.person_id.as_ref(),
                saved_transcript::qualified_label_in(locale, data, line),
            );
            let text = s.text.trim();
            if text.chars().nth(100).is_none() {
                return format!("{}  {label} · {text}", format_clock(s.start));
            }
            if !s.words.is_empty() && s.start < passage.start && passage.start < s.end {
                let i = s.words.partition_point(|w| w.start < passage.start);
                let words = &s.words[i.saturating_sub(8)..(i + 8).min(s.words.len())];
                let excerpt = words
                    .iter()
                    .map(|w| w.text.trim())
                    .collect::<Vec<_>>()
                    .join(" ");
                format!("{}  {label} · …{excerpt}…", format_clock(words[0].start))
            } else if s.end <= passage.start {
                let (from, _) = text.char_indices().rev().nth(99).unwrap();
                format!("{}  {label} · …{}", format_clock(s.end), &text[from..])
            } else {
                format!(
                    "{}  {label} · {}…",
                    format_clock(s.start),
                    text.chars().take(100).collect::<String>()
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

impl MeetingView {
    pub(super) fn present_passages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_open()
            || window.has_active_dialog(cx)
            || self.translation.active()
            || !self
                .data
                .as_ref()
                .is_some_and(|d| d.meeting.import_kind.is_meeting())
        {
            return;
        }
        let view = cx.weak_entity();
        self.passages.dialog = Some(window.open_dialog(cx, move |dialog, window, cx| {
            let body = view
                .update(cx, |this, cx| this.passages_body(cx))
                .unwrap_or_else(|_| div());
            let closed = view.clone();
            dialog
                .bg(cx.theme().popover)
                .width(window.rem_size() * 36.)
                .p_6()
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .close_button(false)
                .on_ok(|_, _, _| false)
                .on_close(move |_, _, cx| {
                    let _ = closed.update(cx, |this, cx| this.finish_passages(cx));
                })
                .title(kit::dialog_title_with_close(kit::dialog_heading(
                    "passages-heading",
                    i18n::t(Key::MeetingPassagesTitle, cx),
                )))
                .scroll_body("passages-body", body)
        }));
        if let Some(daemon) = self.state.read(cx).daemon().cloned() {
            let mut recording = self.recording(cx);
            self.passages.capture_observer = Some(cx.observe(&daemon, move |view, _, cx| {
                let active = view.recording(cx);
                if active != recording {
                    recording = active;
                    if active {
                        view.passages.cancel_reading(ReadingStatus::Interrupted);
                    }
                    cx.notify();
                }
            }));
        }
        self.load_passages(Request::Saved, cx);
    }

    fn finish_passages(&mut self, cx: &mut Context<Self>) {
        self.passages.dialog = None;
        self.passages.capture_observer = None;
        self.passages.pending = None;
        self.passages.report = None;
        self.passages.voices.clear();
        self.passages.comparison = None;
        self.stop_passage_audio(cx);
        cx.notify();
    }

    fn stop_passage_audio(&mut self, cx: &mut Context<Self>) {
        if self
            .samples
            .active()
            .is_some_and(|key| key.starts_with("passage-"))
        {
            self.stop_sample(cx);
        }
    }

    pub(super) fn clear_passages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(dialog) = self.passages.dialog {
            window.close_dialog_by_id(dialog, cx);
            self.finish_passages(cx);
        }
        self.passages.checked.clear();
    }

    // A fresh read needs no model. Analysis is separate, pinned to what the person saw.
    fn load_passages(&mut self, request: Request<'_>, cx: &mut Context<Self>) {
        let Some(data) = self.data.as_ref() else {
            return;
        };
        if self.passages.dialog.is_none() || self.passages.pending.is_some() {
            return;
        }
        let meeting = data.meeting.clone();
        let cli = self.state.read(cx).cli().clone();
        let root = self.state.read(cx).library().root().to_owned();
        let mut reading = None;
        let id = self.meeting_id.as_str();
        let (args, failed) = match request {
            Request::Saved => (
                args(["meeting", "review-passages", id]),
                Key::MeetingPassagesFailed,
            ),
            Request::Check(shown) if self.passages.current(shown) => (
                args([
                    "meeting",
                    "review-passages",
                    id,
                    "--check-audio",
                    "--expect",
                    &shown.revision,
                ]),
                Key::MeetingPassagesCheckFailed,
            ),
            Request::Reread(shown, ix, model) if self.passages.current(shown) => {
                let p = &shown.passages[ix];
                if self.recording(cx)
                    || !self.passages.may_compare(&p.track)
                    || !shown.audio_available
                    || !matches!(data.audio, AudioSource::Available { .. })
                    || root != self.passages.root
                    || !can_reread(&meeting, p)
                {
                    return;
                }
                reading = Some((shown.clone(), ix, model.to_owned()));
                (
                    args([
                        "meeting",
                        "reread-passage",
                        id,
                        "--track",
                        &p.track,
                        "--start",
                        &p.start.to_string(),
                        "--end",
                        &p.end.to_string(),
                        "--expect",
                        &shown.revision,
                        "--model",
                        model,
                        "--timing",
                    ]),
                    Key::MeetingPassagesRereadFailed,
                )
            }
            _ => return,
        };
        self.stop_passage_audio(cx);
        self.passages.root = root.clone();
        self.passages.failure = None;
        self.passages.comparison = reading.as_ref().map(|(_, ix, model)| {
            let readings = self
                .passages
                .comparison
                .take()
                .filter(|(index, _)| index == ix)
                .map(|(_, c)| c.readings)
                .unwrap_or_default();
            (
                *ix,
                Comparison {
                    readings,
                    model: model.clone(),
                    status: ReadingStatus::Pending,
                },
            )
        });
        if reading.is_none() {
            self.passages.requested_audio = matches!(request, Request::Check(_));
            self.passages.report = None;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.passages.pending = Some(Pending(cancel.clone()));
        let flag = cancel.clone();
        let request = cx.background_spawn(async move {
            let json = cli
                .run_blocking_cancellable(&args, ChildKind::Command, flag)
                .map_err(|e| match e.code.as_str() {
                    "recording_changed" => Key::MeetingPassagesRecordingChanged,
                    "passage_review_changed" => Key::MeetingPassagesChanged,
                    "recording_active" => Key::MeetingPassagesInterrupted,
                    _ => failed,
                })?;
            if let Some((shown, ix, model)) = reading {
                let r: PassageReading = serde_json::from_value(json).map_err(|_| failed)?;
                let p = &shown.passages[ix];
                // The decoder rounds both edges to sample boundaries.
                let frame = 1. / 16_000.;
                return (r.revision == shown.revision
                    && r.track == p.track
                    && r.model == model
                    && r.start <= p.start + frame
                    && r.end + frame >= p.end)
                    .then_some(Reply::Reading(r))
                    .ok_or(Key::MeetingPassagesChanged);
            }
            let report: PassageReport = serde_json::from_value(json).map_err(|_| failed)?;
            (report.library_key == broscribe_core::ledger::library_key(&root)
                && report.matches(&meeting))
            .then(|| {
                let voices = voice_samples(&meeting, &report);
                Reply::Report(report, voices)
            })
            .ok_or(Key::MeetingPassagesChanged)
        });
        cx.spawn(async move |this, cx| {
            let report = request.await;
            let _ = this.update(cx, |this, cx| {
                if !this
                    .passages
                    .pending
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(&p.0, &cancel))
                {
                    return;
                }
                let cancelled = cancel.load(Ordering::Acquire);
                this.passages.pending = None;
                if cancelled {
                    cx.notify();
                    return;
                }
                if this.state.read(cx).library().root() == this.passages.root {
                    match report {
                        Ok(Reply::Reading(r)) => {
                            this.passages.audio_changed = false;
                            this.passages.retry_track = None;
                            if let Some((_, comparison)) = &mut this.passages.comparison {
                                comparison.accept(r);
                            }
                        }
                        Ok(Reply::Report(r, voices)) => {
                            this.passages.voices = voices;
                            // Reading the saved metadata alone cannot clear a known mismatch.
                            if r.speech_checked {
                                this.passages.audio_changed = false;
                                this.passages.retry_track = None;
                            }
                            if r.audio_available && !r.passages.is_empty() {
                                let catalog = this.state.read(cx).model_catalog().clone();
                                catalog.update(cx, |catalog, cx| {
                                    if catalog.error().is_some() && !catalog.loading() {
                                        catalog.refresh(cx);
                                    } else {
                                        catalog.ensure_loaded(cx);
                                    }
                                });
                            }
                            this.passages.reading_focus = r
                                .passages
                                .iter()
                                .take(5)
                                .map(|_| cx.focus_handle())
                                .collect();
                            this.passages.report = Some(Arc::new(r));
                        }
                        Err(
                            error @ (Key::MeetingPassagesRereadFailed
                            | Key::MeetingPassagesInterrupted),
                        ) => {
                            if let Some((_, comparison)) = &mut this.passages.comparison {
                                comparison.status = if error == Key::MeetingPassagesInterrupted {
                                    ReadingStatus::Interrupted
                                } else {
                                    ReadingStatus::Failed
                                };
                            }
                        }
                        Err(error) => {
                            this.stop_passage_audio(cx);
                            if error == Key::MeetingPassagesRecordingChanged {
                                this.passages.audio_changed = true;
                                this.stop_owned_playback(cx);
                                if let Some((ix, _)) = this.passages.comparison.take()
                                    && let Some(shown) = &this.passages.report
                                {
                                    this.passages.retry_track =
                                        Some(shown.passages[ix].track.clone());
                                    cx.notify();
                                    return;
                                }
                                this.passages.retry_track = None;
                            }
                            this.passages.report = None;
                            this.passages.comparison = None;
                            this.passages.failure = Some(error);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn passages_body(&self, cx: &Context<Self>) -> Div {
        let body = kit::stack()
            .w_full()
            .min_w_0()
            .flex_none()
            .gap(kit::SPACE_3);
        let status = |id: &'static str, kind, key| kit::status_line(id, kind, i18n::t(key, cx), cx);
        if self.passages.pending.is_some() && self.passages.report.is_none() {
            return body.child(status(
                "passages-pending",
                StatusKind::Pending,
                Key::CommonLoading,
            ));
        }
        let (Some(data), Some(report)) = (&self.data, &self.passages.report) else {
            let error = self.passages.failure.unwrap_or(Key::MeetingPassagesFailed);
            let retry = match error {
                Key::MeetingPassagesChanged => Key::MeetingPassagesReload,
                _ if self.passages.requested_audio => Key::MeetingPassagesSaved,
                _ => Key::CommonTryAgain,
            };
            return body
                .child(status("passages-failed", StatusKind::Failed, error))
                .child(button(
                    "passages-retry",
                    i18n::t(retry, cx),
                    true,
                    cx,
                    move |this, window, cx| {
                        if error == Key::MeetingPassagesChanged {
                            this.clear_passages(window, cx);
                            this.reload(window, cx);
                        } else {
                            this.load_passages(Request::Saved, cx);
                        }
                    },
                ));
        };
        let available =
            report.audio_available && matches!(data.audio, AudioSource::Available { .. });
        let mut body = body.child(
            text_line(
                "passages-help",
                Role::Note,
                i18n::t(Key::MeetingPassagesHelp, cx),
            )
            .w_full(),
        );
        let speech = if report.speech_checked {
            let tracks = report
                .checked_tracks
                .iter()
                .map(|id| track(&data.meeting, id, cx))
                .collect::<Vec<_>>()
                .join(", ");
            i18n::fmt(
                Key::MeetingPassagesCheckedTracks,
                &[("tracks", &tracks)],
                cx,
            )
        } else {
            i18n::t(Key::MeetingPassagesUnchecked, cx).to_owned()
        };
        body = body.child(text_line("passages-coverage", Role::Note, speech).w_full());
        for (ix, (id, why)) in report.unchecked_tracks.iter().enumerate() {
            let reason = match why {
                UncheckedReason::PossibleEcho => Key::MeetingPassagesEcho,
                UncheckedReason::IncompleteAudio => Key::MeetingPassagesIncomplete,
                UncheckedReason::MeetingNotReady => Key::MeetingPassagesNotReady,
                _ => continue,
            };
            let label = format!("{} · {}", track(&data.meeting, id, cx), i18n::t(reason, cx));
            body = body.child(text_line(("passages-skipped", ix), Role::Note, label).w_full());
        }
        if self.passages.audio_changed {
            body = body.child(status(
                "passages-replaced",
                StatusKind::Failed,
                if self.passages.retry_track.is_some() {
                    Key::MeetingPassagesRetryReading
                } else {
                    Key::MeetingPassagesRecordingChanged
                },
            ));
        }
        if !available {
            body = body.child(status(
                "passages-no-audio",
                StatusKind::Info,
                Key::ReviewNoAudio,
            ));
        } else if matches!(
            data.meeting.processing.status,
            ProcessingStatus::Done | ProcessingStatus::Analyzed
        ) && !report.speech_checked
        {
            if data
                .meeting
                .models
                .vad
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
            {
                body = body.child(status(
                    "passages-no-detector",
                    StatusKind::Info,
                    Key::MeetingPassagesNoDetector,
                ));
            } else if self.passages.requested_audio && report.unchecked_tracks.is_empty() {
                body = body.child(status(
                    "passages-no-tracks",
                    StatusKind::Info,
                    Key::MeetingPassagesCheckFailed,
                ));
            } else if !self.passages.requested_audio {
                let shown = report.clone();
                body = body.child(
                    button(
                        "passages-check-audio",
                        i18n::t(Key::MeetingPassagesCheckAudio, cx),
                        self.passages.pending.is_none(),
                        cx,
                        move |this, _, cx| this.load_passages(Request::Check(&shown), cx),
                    )
                    .small(),
                );
            }
        }
        if report.passages.is_empty() {
            return body.child(status(
                "passages-empty",
                StatusKind::Info,
                Key::MeetingPassagesEmpty,
            ));
        }
        for (ix, (id, counts)) in report.counts.iter().enumerate() {
            let counts = counts
                .iter()
                .map(|(r, n)| format!("{} ×{n}", i18n::t(reason(*r), cx)))
                .collect::<Vec<_>>()
                .join(" · ");
            body = body.child(
                text_line(
                    ("passages-counts", ix),
                    Role::Label,
                    format!("{} · {counts}", track(&data.meeting, id, cx)),
                )
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
                .w_full(),
            );
        }
        body.children(
            (0..report.passages.len().min(5))
                .map(|ix| self.passage_card(ix, data, report, available, cx)),
        )
    }

    fn passage_card(
        &self,
        ix: usize,
        data: &MeetingData,
        report: &Arc<PassageReport>,
        available: bool,
        cx: &Context<Self>,
    ) -> Div {
        let p = &report.passages[ix];
        let label = if p.source == PassageSource::DevicePause {
            Key::MeetingPassagesPause
        } else {
            reason(p.reason)
        };
        let mut time = format_clock(p.start);
        if format_clock(p.end) != time {
            time.push_str(&format!("–{}", format_clock(p.end)));
        }
        let title = format!(
            "{time} · {} · {}",
            track(&data.meeting, &p.track, cx),
            i18n::t(label, cx)
        );
        let key = format!("passage-{ix}");
        let playing = self.samples.is_playing(&key) || self.samples.is_pending(&key);
        let listen = if playing {
            Key::ReviewStop
        } else {
            Key::MeetingPassagesPlay
        };
        let control = |action: Action, label: Key| {
            let shown = report.clone();
            let text = i18n::t(label, cx);
            button(
                SharedString::from(format!("{}-{ix}", action.id())),
                text,
                true,
                cx,
                move |this, window, cx| {
                    if this.passages.current(&shown) {
                        this.passage_action(action, ix, &shown.passages[ix], window, cx);
                    }
                },
            )
            .small()
            .accessibility_label(format!("{text} · {title}"))
        };
        let assessment = |value, label| {
            let selected = self
                .passages
                .checked
                .iter()
                .any(|(item, choice)| item == p && *choice == value);
            control(Action::Mark(value), label)
                .ghost()
                .selected(selected)
                .when(selected, |b| b.icon(IconName::Check))
        };
        let mut actions = div().flex().flex_wrap().w_full().gap(kit::SPACE_2).when(
            available
                && !self.passages.audio_changed
                && (p.start - 2.).max(0.) < (p.end + 2.).min(self.duration()),
            |a| a.child(control(Action::Play, listen)),
        );
        if available && !self.passages.audio_changed {
            for (slot, &sample) in self.passages.voices[ix].iter().enumerate() {
                let sample_key = format!("passage-voice-{ix}-{slot}");
                let playing =
                    self.samples.is_playing(&sample_key) || self.samples.is_pending(&sample_key);
                let locale = i18n::locale(cx);
                let voice = review_label(
                    data,
                    locale,
                    data.meeting
                        .speaker(sample.speaker)
                        .and_then(|s| s.named_person()),
                    speaker_label_in(locale, &data.meeting, sample.speaker, &data.people),
                );
                let label = if playing {
                    i18n::fmt(Key::ReviewStopHelp, &[("speaker", &voice)], cx)
                } else {
                    i18n::fmt(Key::MeetingVoicePlayNamed, &[("voice", &voice)], cx)
                };
                let shown = report.clone();
                let status = playback_status_line(
                    ("passage-voice-status", ix * 2 + slot),
                    &sample_key,
                    &self.samples,
                    cx,
                );
                actions = actions
                    .child(
                        button(
                            SharedString::from(sample_key.clone()),
                            format!("{label} · {}", format_clock(sample.start)),
                            true,
                            cx,
                            move |this, _, cx| {
                                if this.passages.current(&shown) && !this.passages.audio_changed {
                                    this.toggle_line_preview(
                                        sample_key.clone(),
                                        sample.start,
                                        sample.end,
                                        cx,
                                    );
                                }
                            },
                        )
                        .ghost()
                        .small(),
                    )
                    .children(status);
            }
        }
        let actions = actions
            .when(
                available && self.passages.may_compare(&p.track) && can_reread(&data.meeting, p),
                |a| {
                    let focus = &self.passages.reading_focus[ix];
                    if self.passages.reading(ix) {
                        a.child(
                            control(Action::CancelReading, Key::CommonCancel).track_focus(focus),
                        )
                    } else {
                        a.child(self.reread_menu(report, ix, &title, cx).opener(focus))
                    }
                },
            )
            .when(!data.lines.is_empty(), |a| {
                a.child(control(Action::Show, Key::MeetingVoiceShowTranscript).ghost())
            })
            .when(correction_line(data, p).is_some(), |a| {
                a.child(control(Action::NameLine, Key::MeetingLineNameOnly))
            })
            .child(assessment(Assessment::Correct, Key::MeetingPassagesCorrect))
            .child(assessment(
                Assessment::NeedsEdit,
                Key::MeetingPassagesNeedsEdit,
            ));
        let nearby = context(data, p, i18n::locale(cx));
        kit::stack()
            .w_full()
            .min_w_0()
            .border_t_1()
            .border_color(cx.theme().border)
            .pt(kit::SPACE_3)
            .child(
                text_line(("passage-heading", ix), Role::Label, title)
                    .font_weight(FontWeight::SEMIBOLD)
                    .w_full(),
            )
            .when(!nearby.is_empty(), |card| {
                card.child(text_line(("passage-nearby", ix), Role::Label, nearby).w_full())
            })
            .child(actions)
            .when_some(
                self.passages
                    .comparison
                    .as_ref()
                    .filter(|(index, _)| *index == ix),
                |card, (_, result)| {
                    let catalog = self.state.read(cx).model_catalog().read(cx);
                    card.child(comparison_view(result, catalog.list(), cx))
                },
            )
            .children(playback_status_line(
                ("passage-status", ix),
                &key,
                &self.samples,
                cx,
            ))
    }

    fn reread_menu(
        &self,
        report: &Arc<PassageReport>,
        ix: usize,
        title: &str,
        cx: &Context<Self>,
    ) -> kit::MenuButton {
        let view = cx.weak_entity();
        let state = self.state.clone();
        let shown = report.clone();
        let app = state.read(cx);
        let catalog = app.model_catalog().read(cx);
        let another = self.passages.comparison.as_ref().is_some_and(|(index, c)| {
            *index == ix
                && c.readings.last().is_some_and(|last| {
                    reading_models(catalog.list(), &app.config().profile.asr)
                        .any(|row| row.id != last.model)
                })
        });
        let label = i18n::t(
            if another {
                Key::MeetingPassagesAnother
            } else {
                Key::MeetingPassagesReread
            },
            cx,
        );
        let name = format!("{label} · {title}");
        let trigger = Button::new(("passage-reread", ix))
            .label(label)
            .small()
            .dropdown_caret(true)
            .accessibility_label(name.clone());
        let loading = catalog.loading();
        let recording = self.recording(cx);
        let reason = if recording {
            Key::MeetingPassagesRecordingBusy
        } else if loading {
            Key::CommonLoading
        } else {
            Key::MeetingPassagesRereading
        };
        let trigger = kit::disable_with_reason(
            trigger,
            recording || loading || self.passages.pending.is_some(),
            i18n::t(reason, cx),
            cx,
        );
        trigger.opens_menu(name, move |menu, _, cx| {
            let state = state.read(cx);
            let catalog = state.model_catalog().read(cx);
            let mut menu = menu.width(rems(21.));
            for row in reading_models(catalog.list(), &state.config().profile.asr) {
                let model = row.id.clone();
                let label = catalog.list().model_name_or_id(&model);
                let label = if model == state.config().profile.asr {
                    i18n::fmt(Key::MeetingPassagesActiveModel, &[("model", &label)], cx)
                } else {
                    label
                };
                let shown = shown.clone();
                let view = view.clone();
                menu = menu.item(kit::MenuItem::new(label).on_click(move |_, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.load_passages(Request::Reread(&shown, ix, &model), cx)
                    });
                }));
            }
            if catalog.error().is_some() {
                let catalog = state.model_catalog().clone();
                menu = menu.item(
                    kit::MenuItem::new(i18n::t(Key::CommonTryAgain, cx)).on_click(move |_, cx| {
                        catalog.update(cx, |catalog, cx| catalog.refresh(cx));
                    }),
                );
            } else if menu.is_empty() {
                menu = menu.item(
                    kit::MenuItem::new(i18n::t(Key::MeetingPassagesNoModel, cx)).disabled(true),
                );
            }
            menu
        })
    }

    fn passage_action(
        &mut self,
        action: Action,
        ix: usize,
        p: &Passage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            Action::CancelReading => {
                if self.passages.reading(ix) {
                    self.passages.cancel_reading(ReadingStatus::Idle);
                    cx.notify();
                }
            }
            Action::Play if self.passages.audio_changed => (),
            Action::Play => self.toggle_line_preview(
                format!("passage-{ix}"),
                (p.start - 2.).max(0.),
                (p.end + 2.).min(self.duration()),
                cx,
            ),
            Action::NameLine => {
                if let Some(dialog) = self.passages.dialog
                    && let Some(line) = self.data.as_ref().and_then(|d| correction_line(d, p))
                {
                    window.close_dialog_by_id(dialog, cx);
                    self.finish_passages(cx);
                    self.open_line_naming(line, None, window, cx);
                }
            }
            Action::Show => {
                if let Some(dialog) = self.passages.dialog {
                    window.close_dialog_by_id(dialog, cx);
                    self.finish_passages(cx);
                    // A detector can point at an empty segment, which the
                    // transcript omits. In that case jump to its time.
                    let visible = p.segment_ids.iter().copied().find(|id| {
                        self.data.as_ref().is_some_and(|data| {
                            data.lines.iter().any(|line| line.segment_ids.contains(id))
                        })
                    });
                    if let Some(segment) = visible {
                        self.set_tab(MeetingTab::Transcript, cx);
                        self.reveal_transcript_segment(segment, true, window, cx);
                    } else {
                        self.scrub = None;
                        self.transcript_cursor = None;
                        self.playback.finished = false;
                        if !self.passages.audio_changed {
                            self.seek(p.start, window, cx);
                        }
                        self.open_transcript_time(p.start, None, window, cx);
                    }
                }
            }
            Action::Mark(value) => {
                let previous = self
                    .passages
                    .checked
                    .iter()
                    .position(|(item, _)| item == p)
                    .map(|i| self.passages.checked.remove(i).1);
                if previous != Some(value) {
                    self.passages.checked.push((p.clone(), value));
                }
                cx.notify();
            }
        }
    }
}

fn comparison_view(result: &Comparison, models: &ModelsList, cx: &App) -> Div {
    let mut panel = kit::stack().w_full().min_w_0().gap(kit::SPACE_2);
    let status = match result.status {
        ReadingStatus::Pending => Some((StatusKind::Pending, Key::MeetingPassagesRereading)),
        ReadingStatus::Failed => Some((StatusKind::Failed, Key::MeetingPassagesRereadFailed)),
        ReadingStatus::Interrupted => Some((StatusKind::Info, Key::MeetingPassagesInterrupted)),
        ReadingStatus::Idle => None,
    };
    if let Some((kind, key)) = status {
        let model = models.model_name_or_id(&result.model);
        panel = panel.child(kit::status_line(
            "passage-reading",
            kind,
            format!("{model} · {}", i18n::t(key, cx)),
            cx,
        ));
    }
    let Some(first) = result.readings.first() else {
        return panel;
    };
    let words = |text: &str| {
        if text.trim().is_empty() {
            i18n::t(Key::MeetingPassagesNoText, cx).to_owned()
        } else {
            text.to_owned()
        }
    };
    panel = panel
        .child(
            text_line(
                "passage-original-heading",
                Role::Note,
                i18n::t(Key::MeetingPassagesOriginal, cx),
            )
            .w_full(),
        )
        .child(text_line("passage-original", Role::Label, words(&first.original)).w_full());
    for (ix, r) in result.readings.iter().enumerate() {
        let heading = i18n::fmt(
            Key::MeetingPassagesComparison,
            &[
                ("model", &models.model_name_or_id(&r.model)),
                ("from", &format_clock(r.start)),
                ("to", &format_clock(r.end)),
            ],
            cx,
        );
        panel = panel
            .child(
                text_line(("passage-reading-heading", ix), Role::Status, heading)
                    .font_weight(FontWeight::SEMIBOLD)
                    .w_full(),
            )
            .child(text_line(("passage-reading-text", ix), Role::Label, words(&r.text)).w_full());
        if let Some(timing) = &r.timing {
            let number = |value: f64| voice_score_number_in(i18n::locale(cx), value);
            let detail = i18n::fmt(
                Key::MeetingPassagesTiming,
                &[
                    ("elapsed", &number(timing.elapsed_s)),
                    ("ratio", &number(timing.rtf)),
                ],
                cx,
            );
            panel = panel.child(
                text_line(("passage-reading-time", ix), Role::Note, detail)
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground)
                    .w_full(),
            );
        }
    }
    panel
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Assessment {
    Correct,
    NeedsEdit,
}

#[derive(Clone, Copy)]
enum Action {
    CancelReading,
    Play,
    Show,
    NameLine,
    Mark(Assessment),
}

impl Action {
    fn id(self) -> &'static str {
        match self {
            Self::CancelReading => "passage-cancel-reading",
            Self::Play => "passage-play",
            Self::Show => "passage-show",
            Self::NameLine => "passage-name",
            Self::Mark(Assessment::Correct) => "passage-correct",
            Self::Mark(Assessment::NeedsEdit) => "passage-edit",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        click_meeting_control, menu_commands, open_edited_rooted, press_key, reference_audio, reply,
    };
    use super::*;
    use crate::ui::a11y_tree::draw_and_read;

    #[gpui::test]
    fn compare_nearby_voices_and_open_only_the_disputed_line(cx: &mut gpui::TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("test.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (view, visual, app, lib, _, dir) = open_edited_rooted(cx, |m, s| {
            reference_audio(&path, m, s);
            m.speakers[0].assignment = Assignment::Confirmed;
            m.speakers[0].person_id = Some(s.ana.clone());
            m.speakers[0].clean_speech = vec![[5., 8.]];
            m.speakers[2].clean_speech = vec![[9., 12.]];
            m.segments[1].start = 8.25;
            m.segments[1].end = 8.75;
            m.segments[1].speaker = None;
            m.segments[1].speech_overlap = vec![[8.25, 8.75]];
            m.segments[2].start = 9.;
            m.segments[2].end = 12.;
        });
        app.update(visual, |app, _| {
            app.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.,
            )))
        });
        let m = view.read_with(visual, |v, _| v.data().unwrap().meeting.clone());
        let mut report = PassageReport::new(lib.root(), &m, true).unwrap();
        report.passages.push(Passage {
            track: "t0".into(),
            start: 8.25,
            end: 8.75,
            segment_ids: vec![2],
            reason: PassageReason::Overlap,
            source: PassageSource::SavedOverlap,
        });
        reply(dir.path(), json!(report));
        click_meeting_control(visual, "review-passages");
        let tree = visual.update(draw_and_read);
        let nearby = tree.read(tree.find("passage-nearby-0")).1;
        assert!(nearby.contains("Ana") && nearby.contains("Overlapping speech"));
        for (id, position_s) in [("passage-voice-0-0", 5.), ("passage-voice-0-1", 9.)] {
            click_meeting_control(visual, id);
            assert_eq!(
                app.update(visual, |app, _| app.player_mut().unwrap().poll()),
                PlayerState::Playing { position_s }
            );
        }
        click_meeting_control(visual, "passage-name-0");
        view.read_with(visual, |v, _| {
            assert!(v.samples.active().is_none());
            assert_eq!(v.naming_scope(), Some(NamingScope::ThisLine));
            assert_eq!(v.transcript_cursor, Some(1));
            assert_eq!(v.data().unwrap().meeting, m);
        });
    }

    #[gpui::test]
    fn short_reply_shortcut_never_names_a_larger_turn(cx: &mut gpui::TestAppContext) {
        let (view, visual, _, lib, _, dir) = open_edited_rooted(cx, |m, _| {
            m.segments[0].start = 7.5;
            m.segments[1].start = 8.25;
            m.segments[1].end = 8.75;
            m.segments[2].speaker = m.segments[1].speaker;
        });
        let m = view.read_with(visual, |v, _| v.data().unwrap().meeting.clone());
        let mut report = PassageReport::new(lib.root(), &m, false).unwrap();
        report.passages.push(Passage {
            track: "t0".into(),
            start: 7.5,
            end: 8.,
            segment_ids: vec![1],
            reason: PassageReason::ShortReply,
            source: PassageSource::SpeakerChange,
        });
        report.passages.push(Passage {
            track: "t0".into(),
            start: 8.25,
            end: 8.75,
            segment_ids: vec![2],
            reason: PassageReason::ShortReply,
            source: PassageSource::SpeakerChange,
        });
        // A reply inside a single segment cannot rename the entire line either.
        report.passages.push(Passage {
            track: "t0".into(),
            start: 7.8,
            end: 8.,
            segment_ids: vec![1],
            reason: PassageReason::PossibleSpeakerChange,
            source: PassageSource::ReplyCue,
        });
        reply(dir.path(), json!(report));
        click_meeting_control(visual, "review-passages");
        let tree = visual.update(draw_and_read);
        assert!(tree.all("passage-name-1").is_empty());
        assert!(!tree.all("passage-show-1").is_empty());
        assert!(tree.all("passage-name-2").is_empty());
        assert!(
            tree.read(tree.find("passage-heading-2"))
                .1
                .contains("Check who gave this reply")
        );
        click_meeting_control(visual, "passage-name-0");
        view.update(visual, |v, cx| {
            v.set_naming_scope(NamingScope::SpeakerLines, cx);
            assert_eq!(v.naming_scope(), Some(NamingScope::ThisLine));
            assert_eq!(v.naming.as_ref().unwrap().speaker(), None);
        });
    }

    #[gpui::test]
    fn compare_one_track_with_two_installed_models_only_while_open(cx: &mut gpui::TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("test.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (view, visual, app, lib, _, dir) =
            open_edited_rooted(cx, |m, s| reference_audio(&path, m, s));
        let active = app.read_with(visual, |s, _| s.config().profile.asr.clone());
        app.update(visual, |s, cx| {
            let list = crate::model_catalog::parse_models_list(&json!({"models": [
                {"id": active, "display_name":"Current", "roles":["asr"], "state":"installed"},
                {"id":"missing", "roles":["asr"], "state":"missing"},
                {"id":"detector", "roles":["vad"], "state":"installed"},
                {"id":"unverified", "roles":["asr"], "state":"installed"},
                {"id":"other", "display_name":"Alternative", "roles":["asr"], "state":"installed", "license_verified":true}
            ]}));
            s.model_catalog()
                .update(cx, |catalog, cx| catalog.set_list_for_tests(list, cx));
        });
        let m = view.read_with(visual, |v, _| v.data().unwrap().meeting.clone());
        let mut report = PassageReport::new(lib.root(), &m, true).unwrap();
        report.passages.push(Passage {
            track: "t0".into(),
            start: 8.5,
            end: 9.5,
            segment_ids: vec![],
            reason: PassageReason::PossibleOmission,
            source: PassageSource::LocalVad,
        });
        reply(dir.path(), json!(report));
        click_meeting_control(visual, "review-passages");
        click_meeting_control(visual, "passage-reread-0");
        assert_eq!(menu_commands(visual), ["Current · Active", "Alternative"]);
        press_key(visual, "escape");
        visual.run_until_parked();
        assert!(menu_commands(visual).is_empty());
        // The user can start listening while a slow comparison is pending.
        // A replaced file stops the sample. Only the same track can retry.
        reply(
            dir.path(),
            json!({"error":{"code":"recording_changed","message":"Replaced"}}),
        );
        view.update_in(visual, |v, window, cx| {
            let shown = v.passages.report.clone().unwrap();
            v.load_passages(Request::Reread(&shown, 0, "other"), cx);
            v.passage_action(Action::Play, 0, &shown.passages[0], window, cx);
            assert!(v.samples.active().is_some());
        });
        visual.run_until_parked();
        view.read_with(visual, |v, _| {
            assert!(v.samples.active().is_none() && v.passages.audio_changed);
            assert!(!v.passages.may_compare("other-track"));
        });
        click_meeting_control(visual, "passage-reread-0");
        reply(
            dir.path(),
            json!({
                "revision":report.revision, "track":"t0", "start":6.5, "end":11.5,
                "model":"other", "original":"line 1\nline 2", "text":"a short answer",
                "timing":{"elapsed_s":1.25, "rtf":0.25}
            }),
        );
        press_key(visual, "end");
        press_key(visual, "enter");
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(!tree.all("passage-play-0").is_empty());
        assert!(
            tree.read(tree.find("passage-reading-heading-0"))
                .1
                .contains("Alternative")
        );
        assert_eq!(
            tree.read(tree.find("passage-reading-text-0")).1,
            "a short answer"
        );
        assert!(
            tree.read(tree.find("passage-reread-0"))
                .1
                .contains("Try another model")
        );
        // A failed attempt can be retried without losing the comparison.
        reply(
            dir.path(),
            json!({"error":{"code":"model_missing","message":"Unavailable"}}),
        );
        click_meeting_control(visual, "passage-reread-0");
        press_key(visual, "home");
        press_key(visual, "enter");
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(
            tree.read(tree.find("passage-reading"))
                .1
                .contains("Current")
        );
        assert_eq!(
            tree.read(tree.find("passage-reading-text-0")).1,
            "a short answer"
        );
        reply(
            dir.path(),
            json!({
                "revision":report.revision, "track":"t0", "start":6.5, "end":11.5,
                "model":active, "original":"line 1\nline 2", "text":"a different answer",
                "timing":{"elapsed_s":2.5, "rtf":0.5}
            }),
        );
        click_meeting_control(visual, "passage-reread-0");
        press_key(visual, "home");
        press_key(visual, "enter");
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(tree.all("passage-original").len(), 1);
        assert!(
            tree.read(tree.find("passage-reading-time-0"))
                .1
                .contains("0.25")
        );
        assert!(
            tree.read(tree.find("passage-reading-time-1"))
                .1
                .contains("0.50")
        );
        assert_eq!(
            tree.read(tree.find("passage-reading-text-1")).1,
            "a different answer"
        );
        let args = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert!(args.contains(&format!(
            "meeting reread-passage {} --track t0 --start 8.5 --end 9.5 --expect {} --model other --timing",
            m.id, report.revision
        )));
        assert!(!args.contains("line 1") && !args.contains("a short answer"));
        reply(
            dir.path(),
            json!({"error":{"code":"passage_review_changed","message":"Edited"}}),
        );
        click_meeting_control(visual, "passage-reread-0");
        press_key(visual, "home");
        press_key(visual, "enter");
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert!(!tree.all("passages-failed").is_empty());
        assert!(tree.all("passage-original").is_empty());
        press_key(visual, "escape");
        visual.run_until_parked();
        view.read_with(visual, |v, _| {
            assert!(v.passages.comparison.is_none());
            assert_eq!(v.data().unwrap().meeting, m);
        });
        app.read_with(visual, |s, _| assert_eq!(s.config().profile.asr, active));
    }

    #[gpui::test]
    fn cancel_or_start_recording_while_a_model_is_loading(cx: &mut gpui::TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("test.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (view, visual, app, lib, _, dir) =
            open_edited_rooted(cx, |m, s| reference_audio(&path, m, s));
        let daemon = visual.update(|_, cx| {
            crate::daemon::DaemonClient::detached(
                crate::test_support::FakeTransport::no_calls(),
                cx,
            )
        });
        app.update(visual, |s, cx| s.attach_daemon(daemon.clone(), cx));
        let m = view.read_with(visual, |v, _| v.data().unwrap().meeting.clone());
        let mut report = PassageReport::new(lib.root(), &m, true).unwrap();
        report.passages.push(Passage {
            track: "t0".into(),
            start: 8.5,
            end: 9.5,
            segment_ids: vec![],
            reason: PassageReason::PossibleOmission,
            source: PassageSource::LocalVad,
        });
        reply(dir.path(), json!(report));
        click_meeting_control(visual, "review-passages");
        let shown = view.read_with(visual, |v, _| v.passages.report.clone().unwrap());
        view.update_in(visual, |v, window, cx| {
            v.load_passages(Request::Reread(&shown, 0, "a"), cx);
            assert!(v.passages.reading(0));
            let first = v.passages.pending.as_ref().unwrap().0.clone();
            v.passage_action(Action::CancelReading, 0, &shown.passages[0], window, cx);
            assert!(first.load(Ordering::Acquire));
            v.load_passages(Request::Reread(&shown, 0, "b"), cx);
            assert!(Arc::ptr_eq(&first, &v.passages.pending.as_ref().unwrap().0));
        });
        visual.run_until_parked();
        let second = view.update_in(visual, |v, _, cx| {
            v.load_passages(Request::Reread(&shown, 0, "b"), cx);
            daemon.update(cx, |d, cx| {
                d.panel.recording = Some(
                    serde_json::from_value(json!({
                        "session_id":"live", "status":"recording", "started_at":m.started_at,
                        "elapsed_s":0.0, "health":{"tracks":[]}
                    }))
                    .unwrap(),
                );
                cx.notify();
            });
            v.passages.pending.as_ref().unwrap().0.clone()
        });
        visual.run_until_parked();
        assert!(second.load(Ordering::Acquire));
        let tree = visual.update(draw_and_read);
        assert!(
            tree.read(tree.find("passage-reading"))
                .1
                .contains("stopped for recording")
        );
        view.update_in(visual, |v, _, cx| {
            v.load_passages(Request::Reread(&shown, 0, "b"), cx);
            assert!(v.passages.pending.is_none());
        });
    }

    #[gpui::test]
    fn review_listens_with_context_and_only_checks_audio_on_request(cx: &mut gpui::TestAppContext) {
        let audio = tempfile::tempdir().unwrap();
        let path = audio.path().join("test.m4a");
        std::fs::write(&path, b"synthetic").unwrap();
        let (view, visual, app, lib, _, dir) = open_edited_rooted(cx, |m, s| {
            m.models.vad = Some("test-vad".into());
            reference_audio(&path, m, s);
        });
        app.update(visual, |app, _| {
            app.set_player(Box::new(broscribe_platform::fakes::FakeAudioPlayer::new(
                60.,
            )))
        });
        let m = view.read_with(visual, |v, _| v.data().unwrap().meeting.clone());
        let mut report = PassageReport::new(lib.root(), &m, true).unwrap();
        let segment = &m.segments[1];
        view.update_in(visual, |v, window, cx| v.play_at(10., true, window, cx));
        visual.run_until_parked();
        view.read_with(visual, |v, _| {
            assert!(v.playback.loaded && !v.playback.playing)
        });
        report.passages.push(Passage {
            track: segment.track.clone(),
            start: m.duration_s,
            end: m.duration_s,
            segment_ids: vec![],
            reason: PassageReason::Unavailable,
            source: PassageSource::MissingChunk,
        });
        reply(dir.path(), json!(report));
        click_meeting_control(visual, "review-passages");
        assert!(kit::tab_to(visual, "Play with context"));
        assert!(kit::tab_to(visual, "Show in transcript"));
        press_key(visual, "enter");
        visual.run_until_parked();
        view.read_with(visual, |v, _| {
            assert_eq!(v.playback.position_s, m.duration_s);
            assert!(!v.playback.playing && v.transcript_cursor.is_none());
        });
        report.passages[0] = Passage {
            track: segment.track.clone(),
            start: segment.start,
            end: segment.end,
            segment_ids: vec![99, segment.id],
            reason: PassageReason::Overlap,
            source: PassageSource::SavedOverlap,
        };
        reply(dir.path(), json!(report));
        click_meeting_control(visual, "review-passages");
        let args = || std::fs::read_to_string(dir.path().join("args.log")).unwrap();
        assert!(args().contains("meeting review-passages"));
        assert!(!args().contains("--check-audio"));
        click_meeting_control(visual, "passage-correct-0");
        click_meeting_control(visual, "passage-edit-0");
        view.read_with(visual, |v, _| {
            assert_eq!(
                v.passages.checked,
                [(report.passages[0].clone(), Assessment::NeedsEdit)]
            )
        });
        click_meeting_control(visual, "passage-play-0");
        assert_eq!(
            app.update(visual, |app, _| app.player_mut().unwrap().poll()),
            PlayerState::Playing {
                position_s: segment.start - 2.
            }
        );
        reply(
            dir.path(),
            json!({"error":{"code":"recording_changed","message":"Replaced"}}),
        );
        click_meeting_control(visual, "passages-check-audio");
        reply(dir.path(), json!(report));
        click_meeting_control(visual, "passages-retry");
        let tree = visual.update(draw_and_read);
        assert!(tree.all("passage-play-0").is_empty());
        assert!(!tree.all("passages-replaced").is_empty());
        report.speech_checked = true;
        report.checked_tracks.push(segment.track.clone());
        reply(dir.path(), json!(report));
        click_meeting_control(visual, "passages-check-audio");
        assert!(args().contains(&format!("--check-audio --expect {}", report.revision)));
        let tree = visual.update(draw_and_read);
        assert!(
            tree.read(tree.find("passages-coverage"))
                .1
                .contains("Audio")
        );
        kit::resize(visual, 880., 560.);
        kit::assert_tab_region_at_both_sizes(
            visual,
            "Passages to review",
            "passages-body",
            &[
                "Play with context",
                "Correct",
                "Needs an edit",
                "Show in transcript",
            ],
        );
        assert!(kit::tab_to(visual, "Show in transcript"));
        press_key(visual, "enter");
        visual.run_until_parked();
        view.read_with(visual, |v, _| {
            assert!(v.samples.active().is_none());
            assert!(v.passages.dialog.is_none());
            assert_eq!(v.transcript_cursor, Some(1));
            assert_eq!(v.data().unwrap().meeting, m);
        });
    }

    #[gpui::test]
    fn unavailable_audio_and_stale_or_cancelled_reviews(cx: &mut gpui::TestAppContext) {
        let (view, visual, _, lib, _, dir) = open_edited_rooted(cx, |m, _| {
            m.segments[0].text = format!("{}line 1", "Earlier words ".repeat(20));
            m.segments[1].speaker = m.segments[0].speaker;
        });
        let mut m = view.read_with(visual, |v, _| v.data().unwrap().meeting.as_ref().clone());
        let mut saved = PassageReport::new(lib.root(), &m, false).unwrap();
        saved.passages.push(Passage {
            track: m.segments[0].track.clone(),
            start: 8.,
            end: 8.,
            segment_ids: vec![],
            reason: PassageReason::Unavailable,
            source: PassageSource::MissingChunk,
        });
        reply(dir.path(), json!(saved));
        click_meeting_control(visual, "review-passages");
        let tree = visual.update(draw_and_read);
        assert!(!tree.all("passages-no-audio").is_empty());
        assert!(tree.all("passages-check-audio").is_empty());
        assert!(tree.all("passage-play-0").is_empty());
        let nearby = tree.read(tree.find("passage-nearby-0")).1;
        assert!(nearby.contains("line 1") && nearby.contains("line 2") && nearby.contains('…'));
        press_key(visual, "escape");
        visual.run_until_parked();
        view.read_with(visual, |v, _| assert!(v.passages.dialog.is_none()));
        m.segments[0].text = "Changed".into();
        reply(
            dir.path(),
            json!(PassageReport::new(lib.root(), &m, true).unwrap()),
        );
        click_meeting_control(visual, "review-passages");
        assert!(
            !visual
                .update(draw_and_read)
                .all("passages-failed")
                .is_empty()
        );
        click_meeting_control(visual, "passages-retry");
        view.read_with(visual, |v, _| assert!(v.passages.dialog.is_none()));
        reply(dir.path(), json!(saved));
        click_meeting_control(visual, "review-passages");
        view.update_in(visual, |v, window, cx| {
            v.load_passages(Request::Saved, cx);
            let cancel = v.passages.pending.as_ref().unwrap().0.clone();
            v.clear_passages(window, cx);
            assert!(cancel.load(Ordering::Acquire));
        });
        visual.run_until_parked();
        view.read_with(visual, |v, _| assert!(v.passages.report.is_none()));
    }
}
