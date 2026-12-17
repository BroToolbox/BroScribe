use super::sections::voice_label;
use super::*;
use crate::i18n::{self, Key};
use crate::ui::kit::DialogBody as _;
use broscribe_core::SpeakerId;
use broscribe_core::schema::{Meeting, RecordingState};
use gpui::component::dialog::{Dialog, DialogEntrance};

struct Choice {
    speaker: SpeakerId,
    revision: String,
    sample: Option<Clip>,
    quote: String,
}

struct MeetingVoices {
    id: MeetingId,
    title: Option<String>,
    fence: ops::SpeakerFence,
    choices: Vec<Choice>,
}

fn meeting_voices(meeting: &Meeting) -> MeetingVoices {
    let source = meeting
        .recording
        .as_ref()
        .filter(|recording| recording.state != RecordingState::Deleted)
        .map(|recording| ClipSource::Meeting {
            meeting_id: meeting.id.clone(),
            sha256: Some(recording.sha256.clone()),
        });
    // Paired mic analysis pools unverified speech. Room and single-track
    // analysis diarize the voices separately, including the user's voice.
    let paired_mic = meeting.paired_mic_track();
    let choices = ops::effective_speakers(meeting)
        .filter(|speaker| {
            speaker.named_person().is_none() && paired_mic != Some(speaker.track.as_str())
        })
        .filter_map(|speaker| {
            let clip = ops::sample_clips(meeting, speaker.id).into_iter().next();
            let sample = source
                .as_ref()
                .zip(clip.as_ref())
                .map(|(source, clip)| crate::views::speaker_review::clip_of(source, clip));
            if sample.is_none() && speaker.centroid.is_none() {
                return None;
            }
            Some(Choice {
                speaker: speaker.id,
                revision: ops::speaker_revision(meeting, speaker),
                sample,
                quote: clip.map_or_else(String::new, |clip| clip.text),
            })
        })
        .collect();
    MeetingVoices {
        id: meeting.id.clone(),
        title: meeting.title.clone(),
        fence: ops::SpeakerFence::of(meeting),
        choices,
    }
}

pub(super) struct VoiceFromMeeting {
    person: PersonId,
    meetings: Option<Vec<MeetingHit>>,
    selected: Option<MeetingVoices>,
    meeting_id: Option<MeetingId>,
    choice: Option<usize>,
    working: bool,
    status: Option<(StatusKind, String)>,
    request: u64,
}

pub(super) enum VoiceUndo {
    Ready(Box<ops::ReviewEdit>),
    Replaying(u64),
}

impl PeopleView {
    pub(super) fn open_own_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(detail) = self.detail.as_ref().filter(|d| d.person.is_self) else {
            return;
        };
        if self.own_voice.is_some() {
            return;
        }
        let person = detail.person.id.clone();
        self.playback.stop(&self.state, cx);
        self.own_voice_serial += 1;
        let request = self.own_voice_serial;
        self.own_voice = Some(VoiceFromMeeting {
            person,
            meetings: None,
            selected: None,
            meeting_id: None,
            choice: None,
            working: false,
            status: None,
            request,
        });
        let view = cx.weak_entity();
        let cancel_view = view.clone();
        self.own_voice_focus.focus(window, cx);
        window.open_dialog(cx, move |dialog, window, cx| {
            let cancel_view = cancel_view.clone();
            let dialog = dialog
                .title(crate::ui::kit::dialog_heading(
                    "own-voice-title",
                    i18n::t(Key::PeopleSectionOwnTitle, cx),
                ))
                // The design's own-voice dialog is 32 rem wide.
                .width(window.rem_size() * 32.)
                .bg(cx.theme().popover)
                .entrance(DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .on_ok(|_, _, _| false)
                .on_cancel(move |_, _, cx| {
                    cancel_view
                        .update(cx, |view, cx| view.cancel_own_voice(cx))
                        .unwrap_or(true)
                });
            if let Some(view) = view.upgrade() {
                view.update(cx, |view, cx| view.render_own_voice(dialog, window, cx))
            } else {
                dialog
            }
        });
        let lib = self.state.read(cx).library().clone();
        let work = cx.background_executor().spawn(async move {
            Index::open_readonly(lib.root())?.search_meetings(&SearchQuery::default())
        });
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |view, cx| {
                let Some(dialog) = view
                    .own_voice
                    .as_mut()
                    .filter(|dialog| dialog.request == request)
                else {
                    return;
                };
                match result {
                    Ok(meetings) => dialog.meetings = Some(meetings),
                    Err(error) => {
                        dialog.status = Some((
                            StatusKind::Failed,
                            failure_text(
                                i18n::t(Key::PeopleSectionLoadFailed, cx),
                                &core_user_text(&error),
                                "",
                            ),
                        ))
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn cancel_own_voice(&mut self, cx: &mut Context<Self>) -> bool {
        if self.own_voice.as_ref().is_some_and(|dialog| dialog.working) {
            return false;
        }
        self.own_voice = None;
        self.playback.stop(&self.state, cx);
        cx.notify();
        true
    }

    fn choose_voice_meeting(&mut self, id: MeetingId, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.own_voice else {
            return;
        };
        self.own_voice_serial += 1;
        let request = self.own_voice_serial;
        dialog.request = request;
        dialog.selected = None;
        dialog.meeting_id = Some(id.clone());
        dialog.choice = None;
        dialog.status = Some((
            StatusKind::Pending,
            i18n::t(Key::PeopleSectionReading, cx).into(),
        ));
        self.playback.stop(&self.state, cx);
        let lib = self.state.read(cx).library().clone();
        let work = cx.background_executor().spawn(async move {
            lib.load_meeting(&id)
                .map(|meeting| meeting_voices(&meeting))
        });
        cx.spawn(async move |view, cx| {
            let result = work.await;
            let _ = view.update(cx, |view, cx| {
                let Some(dialog) = view
                    .own_voice
                    .as_mut()
                    .filter(|dialog| dialog.request == request)
                else {
                    return;
                };
                match result {
                    Ok(voices) => {
                        dialog.selected = Some(voices);
                        dialog.status = None;
                    }
                    Err(error) => {
                        dialog.status = Some((
                            StatusKind::Failed,
                            failure_text(
                                i18n::t(Key::PeopleSectionReadFailed, cx),
                                &core_user_text(&error),
                                "",
                            ),
                        ))
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn confirm_own_voice(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.own_voice.as_mut().filter(|dialog| !dialog.working) else {
            return;
        };
        let Some(meeting) = &dialog.selected else {
            return;
        };
        let Some(choice) = dialog.choice.and_then(|ix| meeting.choices.get(ix)) else {
            return;
        };
        let (id, title, fence) = (
            meeting.id.clone(),
            meeting.title.clone(),
            meeting.fence.clone(),
        );
        let (speaker, revision) = (choice.speaker, choice.revision.clone());
        let person = dialog.person.clone();
        dialog.working = true;
        dialog.status = Some((
            StatusKind::Pending,
            i18n::t(Key::PeopleSectionSaving, cx).into(),
        ));
        self.playback.stop(&self.state, cx);
        let state = self.state.read(cx);
        let lib = state.library().clone();
        let model = state.config().profile.speaker_embedding.clone();
        let work = cx.background_executor().spawn(async move {
            super::super::meeting::name_own_voice(
                &lib, &id, speaker, &person, &model, &fence, &revision,
            )
        });
        cx.spawn_in(window, async move |view, cx| {
            let result = work.await;
            let _ = view.update_in(cx, |view, window, cx| {
                match result {
                    Ok((naming, edit)) => {
                        view.own_voice = None;
                        view.undo = None;
                        view.identity_undo = None;
                        view.own_voice_undo = edit.map(|edit| VoiceUndo::Ready(Box::new(edit)));
                        view.message = Some(
                            i18n::fmt(
                                Key::PeopleSectionIdentified,
                                &[
                                    ("voice", &voice_label(speaker, cx)),
                                    (
                                        "title",
                                        title
                                            .as_deref()
                                            .unwrap_or(i18n::t(Key::CommonUntitledMeeting, cx)),
                                    ),
                                ],
                                cx,
                            )
                            .into(),
                        );
                        view.message_kind = StatusKind::Done;
                        view.forget_recheck = Some(naming.learning.clone());
                        view.state.update(cx, |state, cx| {
                            state.recheck_requested(naming.learning, cx);
                            state.refresh_review_count(cx);
                        });
                        window.close_dialog(cx);
                        view.reload(cx);
                    }
                    Err(error) => {
                        if let Some(dialog) = &mut view.own_voice {
                            dialog.working = false;
                            dialog.status = Some((
                                StatusKind::Failed,
                                failure_text(
                                    i18n::t(Key::PeopleSectionVoiceFailed, cx),
                                    &core_user_text(&error),
                                    "",
                                ),
                            ));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn undo_own_voice(&mut self, cx: &mut Context<Self>) {
        let mut edit = match self.own_voice_undo.take() {
            Some(VoiceUndo::Ready(edit)) => edit,
            undo => {
                self.own_voice_undo = undo;
                return;
            }
        };
        self.own_voice_serial += 1;
        let request = self.own_voice_serial;
        self.own_voice_undo = Some(VoiceUndo::Replaying(request));
        let lib = self.state.read(cx).library().clone();
        self.message = Some(i18n::t(Key::PeopleSectionUndoing, cx).into());
        self.message_kind = StatusKind::Pending;
        let work = cx.background_executor().spawn(async move {
            let result = edit.replay(&lib, false);
            (edit, result)
        });
        cx.spawn(async move |view, cx| {
            let (edit, result) = work.await;
            let _ = view.update(cx, |view, cx| {
                if result.is_ok() {
                    view.state.update(cx, |state, cx| {
                        state.kick_jobs(cx);
                        state.refresh_review_count(cx);
                    });
                    view.reload(cx);
                }
                // Selection changes, leaving People, or a new identification
                // can clear or replace this offer while the worker runs.
                if !matches!(view.own_voice_undo, Some(VoiceUndo::Replaying(id)) if id == request) {
                    return;
                }
                match result {
                    Ok(()) => {
                        view.own_voice_undo = None;
                        view.message = Some(i18n::t(Key::PeopleSectionUndone, cx).into());
                        view.message_kind = StatusKind::Done;
                    }
                    Err(error) => {
                        // Replay can update the receipt before a partial write
                        // fails. Retrying needs that exact receipt.
                        view.own_voice_undo = Some(VoiceUndo::Ready(edit));
                        view.message = Some(
                            failure_text(
                                i18n::t(Key::PeopleSectionUndoFailed, cx),
                                &core_user_text(&error),
                                "",
                            )
                            .into(),
                        );
                        view.message_kind = StatusKind::Failed;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn render_own_voice(&self, dialog: Dialog, window: &Window, cx: &Context<Self>) -> Dialog {
        let Some(voice) = &self.own_voice else {
            return dialog;
        };
        let body = kit::stack()
            .gap(kit::SPACE_3)
            .w_full()
            .min_w_0()
            .child(text_line(
                "own-voice-instructions",
                Role::Label,
                i18n::t(Key::PeopleSectionInstructions, cx),
            ))
            .children(voice.status.as_ref().map(|(kind, words)| {
                kit::status_line("own-voice-status", *kind, words.clone(), cx)
            }))
            .when(voice.meetings.is_none() && voice.status.is_none(), |body| {
                body.child(kit::status_line(
                    "own-voice-loading",
                    StatusKind::Pending,
                    i18n::t(Key::PeopleSectionLoading, cx),
                    cx,
                ))
            })
            .children(
                voice
                    .meetings
                    .as_ref()
                    .map(|meetings| self.own_voice_meetings(meetings, voice, cx)),
            )
            .when_some(voice.selected.as_ref(), |body, meeting| {
                body.child(self.own_voice_choices(meeting, voice, cx))
            });
        let can_use_voice = voice.choice.is_some() && !voice.working;
        let footer = kit::confirm_actions(
            button(
                "own-voice-cancel",
                i18n::t(Key::CommonCancel, cx),
                !voice.working,
                cx,
                |this, window, cx| {
                    if this.cancel_own_voice(cx) {
                        window.close_dialog(cx);
                    }
                },
            )
            .outline(),
            kit::primary(
                button(
                    "own-voice-use",
                    i18n::t(Key::PeopleSectionConfirmVoice, cx),
                    can_use_voice,
                    cx,
                    Self::confirm_own_voice,
                ),
                !can_use_voice,
                cx,
            ),
            cx,
        );
        dialog
            .scroll_body(
                "own-voice-dialog-body",
                kit::scroll_y("own-voice-dialog-scroll")
                    .max_h(window.viewport_size().height / 2.)
                    .child(body),
            )
            .footer(footer)
    }

    fn own_voice_meetings(
        &self,
        meetings: &[MeetingHit],
        voice: &VoiceFromMeeting,
        cx: &Context<Self>,
    ) -> AnyElement {
        use crate::ui::select::{OptionItem, Picker};
        if meetings.is_empty() {
            return muted(
                "own-voice-no-meetings",
                i18n::t(Key::PeopleSectionNoSaved, cx),
                cx,
            )
            .into_any_element();
        }
        let options = meetings
            .iter()
            .map(|meeting| {
                let title = meeting
                    .title
                    .as_deref()
                    .unwrap_or(i18n::t(Key::CommonUntitledMeeting, cx));
                let date =
                    crate::ui::format::local_date_time_in(i18n::locale(cx), &meeting.started_at);
                OptionItem::new(meeting.meeting_id.to_string(), format!("{title} · {date}"))
            })
            .collect();
        let selected = voice
            .meeting_id
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        Picker::new(
            "own-voice-meeting",
            i18n::t(Key::PeopleSectionMeeting, cx),
            options,
            selected,
            cx,
            |this: &mut Self, value, _, cx| {
                if let Ok(id) = MeetingId::parse(value) {
                    this.choose_voice_meeting(id, cx);
                } else if let Some(dialog) = &mut this.own_voice {
                    this.own_voice_serial += 1;
                    dialog.request = this.own_voice_serial;
                    dialog.selected = None;
                    dialog.meeting_id = None;
                    dialog.choice = None;
                    dialog.status = None;
                    this.playback.stop(&this.state, cx);
                    cx.notify();
                }
            },
        )
        .clearable(i18n::t(Key::PeopleSectionChooseMeeting, cx))
        .disabled(voice.working)
        .into_any_element()
    }

    fn own_voice_choices(
        &self,
        meeting: &MeetingVoices,
        voice: &VoiceFromMeeting,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let group = kit::ChoiceGroup::new(
            kit::stack().gap(kit::SPACE_2),
            "own-voice-options",
            i18n::t(Key::PeopleSectionWhichVoice, cx),
        );
        let separate_playback = meeting.choices.len() > 5;
        let choices = meeting
            .choices
            .iter()
            .enumerate()
            .fold(group, |group, (ix, choice)| {
                let name = voice_label(choice.speaker, cx);
                let option = kit::radio_option(
                    ("own-voice-choose", ix),
                    name,
                    voice.choice == Some(ix),
                    !voice.working,
                    cx,
                    move |this: &mut Self, _, cx| {
                        if let Some(voice) = &mut this.own_voice {
                            voice.choice = Some(ix);
                        }
                        cx.notify();
                    },
                );
                let option = if separate_playback {
                    option
                } else {
                    option.trailing(self.own_voice_sample(meeting, voice, ix, choice, cx))
                };
                group.option(option)
            });
        kit::stack()
            .w_full()
            .when_else(
                meeting.choices.is_empty(),
                |body| {
                    body.child(muted(
                        "own-voice-none",
                        i18n::t(Key::PeopleSectionNoVoices, cx),
                        cx,
                    ))
                },
                |body| body.child(choices),
            )
            .when(separate_playback, |body| {
                body.children(
                    meeting
                        .choices
                        .iter()
                        .enumerate()
                        .map(|(ix, choice)| self.own_voice_sample(meeting, voice, ix, choice, cx)),
                )
            })
            .when(voice.choice.is_some(), |body| {
                body.child(text_line(
                    "own-voice-consequences",
                    Role::Note,
                    i18n::t(Key::PeopleSectionConsequences, cx),
                ))
            })
    }

    fn own_voice_sample(
        &self,
        meeting: &MeetingVoices,
        voice: &VoiceFromMeeting,
        ix: usize,
        choice: &Choice,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let key: SharedString = format!("own-voice/{}/{}", meeting.id, choice.speaker).into();
        let play_key = key.clone();
        kit::stack()
            .min_w_0()
            .gap(kit::SPACE_1)
            .children(choice.sample.clone().map(|clip| {
                let label = if self.playback.is_playing(&key) || self.playback.is_pending(&key) {
                    i18n::t(Key::PeopleSectionStop, cx)
                } else {
                    i18n::t(Key::PeopleSectionPlay, cx)
                };
                kit::design_button(
                    ("own-voice-play", ix),
                    i18n::fmt(
                        Key::PeopleSectionVoiceAction,
                        &[
                            ("action", label),
                            ("voice", &voice_label(choice.speaker, cx)),
                        ],
                        cx,
                    ),
                    kit::ActionStyle {
                        size: kit::ActionSize::Small,
                        disabled_reason: voice
                            .working
                            .then(|| i18n::t(Key::PeopleSectionSaving, cx).into()),
                        ..Default::default()
                    },
                    cx,
                    move |this: &mut Self, _, cx| {
                        this.playback.toggle(
                            play_key.clone(),
                            clip.clone(),
                            &this.state,
                            cx,
                            playback_of,
                        );
                    },
                )
            }))
            .when(!choice.quote.is_empty(), |row| {
                row.child(
                    muted(("own-voice-quote", ix), choice.quote.clone(), cx).whitespace_normal(),
                )
            })
            .children(self.playback.status_of(&key).map(|words| {
                kit::status_line(
                    ("own-voice-playback", ix),
                    if self.playback.is_pending(&key) {
                        StatusKind::Pending
                    } else {
                        StatusKind::Failed
                    },
                    SamplePlayback::status_text(words, cx).to_owned(),
                    cx,
                )
            }))
    }
}

#[cfg(test)]
impl PeopleView {
    /// An open own-voice dialog showing `n` unnamed voices of one meeting.
    pub(super) fn fill_own_voice_for_test(&mut self, n: u32) {
        let id = MeetingId::random();
        let meeting = Meeting::new(
            id.clone(),
            broscribe_core::schema::Source::Recording,
            broscribe_core::schema::now(),
        );
        let mut voices = meeting_voices(&meeting);
        voices.choices = (1..=n)
            .map(|i| Choice {
                speaker: SpeakerId::new(i).unwrap(),
                revision: String::new(),
                sample: Some(Clip {
                    source: ClipSource::Meeting {
                        meeting_id: id.clone(),
                        sha256: None,
                    },
                    start_s: 0.,
                    end_s: 2.,
                }),
                quote: "A synthetic line spoken by this voice in the meeting.".into(),
            })
            .collect();
        let voice = self.own_voice.as_mut().expect("the dialog is open");
        voice.meetings = Some(Vec::new());
        voice.selected = Some(voices);
        voice.meeting_id = Some(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::schema::{Centroid, Source, Speaker, Track, TrackRole};

    #[test]
    fn room_mic_voices_are_selectable_and_pooled_mic_speech_is_excluded() {
        let mut meeting = Meeting::new(
            MeetingId::random(),
            Source::Recording,
            broscribe_core::schema::now(),
        );
        let tracks = [
            Track {
                id: "mic".into(),
                role: TrackRole::Mic,
            },
            Track {
                id: "system".into(),
                role: TrackRole::System,
            },
        ];
        let [first, second] = [1, 2].map(|id| SpeakerId::new(id).unwrap());
        for (id, vector) in [(first, [1., 0.]), (second, [0., 1.])] {
            let mut speaker = Speaker::new(id, "mic");
            speaker.centroid = Some(Centroid::new("synthetic-model", &vector, 2));
            meeting.speakers.push(speaker);
        }
        // A mic-only in-person recording can have multiple unnamed voices.
        meeting.setup = Some("in_person".into());
        meeting.tracks.push(tracks[0].clone());
        let choices = |meeting: &Meeting| {
            meeting_voices(meeting)
                .choices
                .into_iter()
                .map(|choice| choice.speaker)
                .collect::<Vec<_>>()
        };
        assert_eq!(choices(&meeting), [first, second]);

        meeting.tracks = tracks.into();
        meeting.setup = Some("hybrid_room".into());
        assert_eq!(choices(&meeting), [first, second]);

        // In a call the unnamed mic speaker is pooled, while the system
        // track's diarized speaker is still eligible.
        meeting.setup = Some("headphones".into());
        meeting.speakers[1].track = "system".into();
        assert_eq!(choices(&meeting), [second]);
        meeting.setup = None;
        assert_eq!(choices(&meeting), [second]);
    }
}
