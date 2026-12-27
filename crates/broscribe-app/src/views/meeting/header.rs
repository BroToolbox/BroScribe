//! Meeting facts, header actions, processing feedback and playback transport.

use broscribe_core::activity::{ActivityKind, ActivityState};
use broscribe_core::lifecycle::recording_session;
use broscribe_core::queue::{
    MANIFEST_KIND, QueueSnapshot, RECORD_FINAL_KIND, RECORD_PROVISIONAL_KIND, REPROCESS_KIND,
    is_import_kind,
};
use broscribe_core::schema::Source;
use gpui::assets::IconName;
use gpui::base::ElementExt as _;

use super::*;
use crate::i18n::{self, Key, MenuKey, PluralKey};
use crate::menu::{
    BackFifteenSecondsShortcut, ExportMeeting, ForwardFifteenSecondsShortcut,
    ToggleMeetingPlaybackShortcut,
};
use crate::ui::format::{
    language_name_in, length_in, local_date_time_in, percent_in, progress_value, seconds_in,
    spoken_date_time_in, spoken_length_in,
};
use crate::ui::kit::{InSet as _, OpensMenu as _, SetSize as _};
use crate::ui::select::{OptionItem, Picker};
use crate::views::activity::{is_active_recording, shown_items};

gpui::actions!(meeting_header, [RemoveMeetingTag]);

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum HeaderJob {
    Waiting(usize),
    Running,
}

fn transcribes(kind: &str) -> bool {
    is_import_kind(kind)
        || matches!(
            kind,
            MANIFEST_KIND | RECORD_FINAL_KIND | RECORD_PROVISIONAL_KIND | REPROCESS_KIND
        )
}

pub(super) fn meeting_job(queue: &QueueSnapshot, meeting: &Meeting) -> Option<HeaderJob> {
    let matching = queue.jobs.iter().filter(|job| {
        transcribes(&job.kind)
            && (job.meeting_id().as_ref() == Some(&meeting.id)
                || (job.kind == RECORD_FINAL_KIND
                    && recording_session(meeting) == Some(job.key.as_str())))
    });
    // The current pass takes precedence over work still waiting to start.
    let mut waiting = None;
    for job in matching {
        if queue.is_waiting(job) {
            waiting.get_or_insert_with(|| HeaderJob::Waiting(queue.jobs_ahead(&job.id)));
        } else if matches!(job.state, JobState::Running | JobState::Analyzed) {
            return Some(HeaderJob::Running);
        }
    }
    waiting
}

/// Only changes that affect this view's status wording can repaint it.
#[derive(Default, PartialEq, Eq)]
pub(super) struct JobDisplay {
    pub(super) processing: Option<Option<u8>>,
    preparing_cache: bool,
}

impl JobDisplay {
    pub(super) fn state_changed(&self, old: &Self) -> bool {
        self.processing.is_some() != old.processing.is_some()
            || self.preparing_cache != old.preparing_cache
    }
}

pub(super) fn header_facts(
    locale: crate::i18n::Locale,
    meeting: &Meeting,
    app: Option<&str>,
    audio: &AudioSource,
) -> (String, String) {
    let mut facts = vec![local_date_time_in(locale, &meeting.started_at)];
    let mut label = vec![i18n::fmt_in(
        locale,
        Key::MeetingStartedLocal,
        &[("time", &spoken_date_time_in(locale, &meeting.started_at))],
    )];
    if meeting.duration_s > 0. {
        facts.push(length_in(locale, meeting.duration_s));
        label.push(i18n::fmt_in(
            locale,
            Key::MeetingDurationSpoken,
            &[("duration", &spoken_length_in(locale, meeting.duration_s))],
        ));
    }
    let mut add = |fact: &str| {
        facts.push(fact.to_owned());
        label.push(fact.to_owned());
    };
    if let Some(app) = app {
        add(app);
    }
    add(match meeting.source {
        Source::Recording => i18n::t_in(locale, Key::MeetingRecorded),
        Source::Import => i18n::t_in(locale, Key::MeetingImported),
    });
    match audio {
        AudioSource::NoRecording => add(i18n::t_in(locale, Key::MeetingNoRecording)),
        AudioSource::Deleted => add(i18n::t_in(locale, Key::MeetingAudioDeleted)),
        AudioSource::Missing { .. } => add(i18n::t_in(locale, Key::MeetingRecordingMissing)),
        AudioSource::Available { .. } => {}
    }
    let mut languages = Vec::new();
    for span in &meeting.languages {
        let name = language_name_in(locale, &span.lang);
        if !languages.contains(&name) {
            languages.push(name);
        }
    }
    if !languages.is_empty() {
        add(&languages.join(", "));
    }
    match meeting.processing.status {
        ProcessingStatus::Queued => add(i18n::t_in(locale, Key::RecordSavingQueued)),
        ProcessingStatus::Analyzed => add(i18n::t_in(locale, Key::MeetingIdentifying)),
        ProcessingStatus::Provisional => add(i18n::t_in(locale, Key::MeetingDraftTranscript)),
        ProcessingStatus::Failed => add(i18n::t_in(locale, Key::RecordSavingCouldntTranscribe)),
        ProcessingStatus::Done => {}
    }
    (facts.join(" · "), label.join(", "))
}

fn display_path(path: &Path) -> String {
    if NativePlatform::host_platform() != broscribe_platform::HostPlatform::Windows
        && let Some(home) = std::env::home_dir()
        && let Ok(relative) = path.strip_prefix(home)
    {
        return Path::new("~").join(relative).display().to_string();
    }
    path.display().to_string()
}

impl MeetingView {
    pub(super) fn job_display(&self, cx: &App) -> JobDisplay {
        let state = self.state.read(cx);
        let jobs = &state.jobs().active;
        // The final pass of a draft names its session, not its meeting.
        let session = self
            .data
            .as_ref()
            .and_then(|data| recording_session(&data.meeting));
        JobDisplay {
            processing: shown_items(state, cx)
                .iter()
                .find(|item| {
                    item.state == ActivityState::Running
                        && matches!(
                            item.kind,
                            ActivityKind::Transcription | ActivityKind::Import
                        )
                        && !is_active_recording(item)
                        && (item
                            .meeting
                            .as_ref()
                            .is_some_and(|meeting| meeting.id == self.meeting_id)
                            || (session.is_some() && item.session_id.as_deref() == session))
                })
                .map(|item| item.progress.fraction.and_then(progress_value)),
            preparing_cache: self
                .playback
                .cache_job
                .as_ref()
                .is_some_and(|id| jobs.iter().any(|job| job.job_id == id.as_str())),
        }
    }

    pub(super) fn load_error_in(&self, locale: Locale) -> Option<String> {
        self.load_error.as_ref().map(|error| match error {
            Error::NotFound(_) => i18n::t_in(locale, Key::MeetingFailureGone).to_owned(),
            _ => failure_text(
                i18n::t_in(locale, Key::MeetingFailureOpen),
                &meeting_user_text_in(locale, error),
                "",
            ),
        })
    }

    pub(super) fn load_status(&self, cx: &Context<Self>) -> impl IntoElement {
        let (kind, role, text) = match self.load_error_in(i18n::locale(cx)) {
            Some(text) if self.meeting_not_found => (StatusKind::Info, Role::Status, text),
            Some(text) => (StatusKind::Failed, Role::Alert, text),
            None => (
                StatusKind::Pending,
                Role::Status,
                i18n::t(Key::MeetingHeaderLoading, cx).to_owned(),
            ),
        };
        div()
            .p_4()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                crate::ui::title("meeting-title", i18n::t(Key::NavMeeting, cx))
                    .aria_level(if self.embedded { 2 } else { 1 }),
            )
            .child(kit::status_line_role(
                "meeting-status",
                kind,
                role,
                text,
                cx,
            ))
            .when(self.load_error.is_some(), |body| {
                body.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .when(!self.meeting_not_found, |row| {
                            row.child(
                                button(
                                    "meeting-load-retry",
                                    i18n::t(Key::CommonTryAgain, cx),
                                    true,
                                    cx,
                                    |this, window, cx| {
                                        this.load_error = None;
                                        this.reload(window, cx);
                                        cx.notify();
                                    },
                                )
                                .small(),
                            )
                        })
                        .child(
                            button(
                                "meeting-load-back",
                                i18n::t(Key::MeetingHeaderOpenMeetings, cx),
                                true,
                                cx,
                                |this, _, cx| {
                                    this.state.update(cx, |state, cx| {
                                        state.navigate(Route::Meetings, cx)
                                    });
                                },
                            )
                            .small(),
                        ),
                )
            })
    }

    pub(super) fn processing_notice(
        &self,
        data: &MeetingData,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        let phase = data.meeting.processing.status;
        let live = self.job_display(cx).processing;
        let locale = i18n::locale(cx);
        let (kind, text) = match (phase, &data.processing_job, live) {
            (ProcessingStatus::Provisional, _, _) => (
                StatusKind::Attention,
                i18n::t_in(locale, Key::MeetingProcessingDraft).into(),
            ),
            (ProcessingStatus::Analyzed, _, _) => (
                StatusKind::Pending,
                i18n::t_in(locale, Key::MeetingIdentifying).into(),
            ),
            (_, _, Some(Some(_))) => (
                StatusKind::Pending,
                i18n::t_in(locale, Key::RecordSavingTranscribing).into(),
            ),
            (_, Some(HeaderJob::Running), _) | (_, _, Some(None)) => (
                StatusKind::Pending,
                i18n::t_in(locale, Key::RecordSavingTranscribingEllipsis).into(),
            ),
            (_, Some(HeaderJob::Waiting(0)), _) => (
                StatusKind::Pending,
                i18n::t_in(locale, Key::FeedbackGenerationNext).into(),
            ),
            (_, Some(HeaderJob::Waiting(ahead)), _) => (
                StatusKind::Pending,
                i18n::plural_in(locale, PluralKey::FeedbackGenerationAhead, *ahead as u64),
            ),
            (ProcessingStatus::Queued, _, _) => (
                StatusKind::Pending,
                i18n::t_in(locale, Key::RecordSavingQueued).into(),
            ),
            (ProcessingStatus::Failed, _, _) => {
                let cause = data
                    .meeting
                    .processing
                    .error
                    .as_deref()
                    .and_then(crate::jobs::stored_error)
                    .map_or_else(
                        || i18n::t(Key::MeetingFailureJob, cx).to_owned(),
                        |error| meeting_user_text_in(locale, &error),
                    );
                (
                    StatusKind::Failed,
                    failure_text(i18n::t(Key::MeetingFailureTranscribe, cx), &cause, ""),
                )
            }
            (ProcessingStatus::Done, _, _) => return None,
        };
        let failed = kind == StatusKind::Failed;
        // Beside the announced status, so a new percentage is not read out.
        let percent = live
            .flatten()
            .filter(|_| phase != ProcessingStatus::Analyzed)
            .map(|percent| {
                let percent = percent_in(locale, percent);
                if phase == ProcessingStatus::Provisional {
                    i18n::fmt_in(
                        locale,
                        Key::RecordSavingTranscribingPercent,
                        &[("percent", &percent)],
                    )
                } else {
                    format!("· {percent}")
                }
            });
        let can_retry = matches!(data.audio, AudioSource::Available { .. });
        Some(
            div()
                .mx_4()
                .my_2()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_x_1()
                        .child(kit::status_line(
                            if failed {
                                "processing-failed"
                            } else {
                                "meeting-processing"
                            },
                            kind,
                            text,
                            cx,
                        ))
                        .when_some(percent, |row, percent| {
                            row.child(
                                text_line("meeting-processing-percent", Role::Label, percent)
                                    .text_role(TextRole::Caption),
                            )
                        }),
                )
                .when(phase == ProcessingStatus::Failed, |body| {
                    body.children(self.edit_line(
                        &EditTarget::Processing,
                        "meeting-transcription-write",
                        cx,
                    ))
                })
                .when(failed && can_retry, |body| {
                    body.child(
                        button(
                            "processing-retry",
                            i18n::t(Key::CommonTryAgain, cx),
                            true,
                            cx,
                            Self::retry_transcription,
                        )
                        .small(),
                    )
                })
                .when(failed && !can_retry, |body| {
                    body.child(
                        text_line(
                            "processing-audio-gone",
                            Role::Note,
                            i18n::t_in(locale, Key::MeetingProcessingAudioGone),
                        )
                        .text_role(TextRole::Caption),
                    )
                }),
        )
    }

    fn retry_transcription(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.queue_transcription(None, None, false, None, window, cx);
    }

    pub(super) fn queue_transcription(
        &mut self,
        profile: Option<&str>,
        approval: Option<(&str, &str, &str)>,
        asr_only: bool,
        language: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cli = self.state.read(cx).cli().clone();
        let mut args = vec![
            "reprocess".into(),
            self.meeting_id.as_str().into(),
            "--queue".into(),
        ];
        if asr_only {
            args.push("--asr-only".into());
        }
        if let Some(profile) = profile {
            args.extend([OsString::from("--profile"), profile.into()]);
        }
        if let Some(language) = language {
            args.extend([OsString::from("--lang"), language.into()]);
        }
        if let Some((profile, _, retention)) = approval {
            args.extend([OsString::from("--expect-speech-profile"), profile.into()]);
            args.extend([OsString::from("--expect-retention"), retention.into()]);
        }
        // The inline retry has no destination confirmation. Its follow-up
        // may use local Search.
        args.extend([
            OsString::from("--expect-search"),
            approval.map_or("", |(_, search, _)| search).into(),
        ]);
        self.run_write_then(
            EditTarget::Processing,
            Key::MeetingWaitQueue,
            window,
            cx,
            move |_| Ok(cli.run_blocking(&args, crate::jobs::ChildKind::Command)),
            |view, result, _, cx| match result {
                Ok(Ok(_)) => {
                    view.state.update(cx, |state, cx| state.kick_jobs(cx));
                    Notice::Done(Key::MeetingReprocessQueued)
                }
                Ok(Err(error)) => Notice::FailedWithCause(
                    Some(Key::MeetingFailureQueue),
                    MeetingCause::Command(error),
                ),
                Err(error) => Notice::FailedWithCause(
                    Some(Key::MeetingFailureQueue),
                    MeetingCause::from_core(&error),
                ),
            },
        );
    }

    fn more_menu(&self, narrow: bool, data: &MeetingData, cx: &Context<Self>) -> impl IntoElement {
        let reveal = matches!(data.audio, AudioSource::Available { .. });
        let copy = !data.lines.is_empty();
        let copy_summary = data
            .meeting
            .enrichment
            .as_ref()
            .is_some_and(|result| !result.summary.trim().is_empty());
        let delete = !self.dialog_open();
        let locale = i18n::locale(cx);
        let more = i18n::t_in(locale, Key::MeetingMoreActions);
        let transcribe_block = self
            .transcribe_again_unavailable(data)
            .map(|key| crate::i18n::t_in(locale, key));
        let allowed = self.recording_request_block(data, cx).is_none();
        let owned = allowed && recording_actions::can_delete_recording(data);
        let manage = owned && self.busy.is_none() && delete;
        let kept = recording_actions::is_kept(data);
        let keep_reason = self
            .recording_keep_reason(data, cx)
            .map(|reason| i18n::t_in(locale, reason));
        let rename_label = crate::i18n::t_in(locale, crate::i18n::Key::MenuMeetingRename);
        let transcribe_again_label = crate::i18n::t_menu_in(
            locale,
            crate::i18n::MenuKey::MenuMeetingTranscribeAgain,
            false,
        );
        let delete_meeting_label =
            crate::i18n::t_menu_in(locale, crate::i18n::MenuKey::MenuMeetingDelete, false);
        let referenced = recording_actions::is_referenced(data);
        let imported = data.meeting.source == Source::Import;
        let view = cx.weak_entity();
        Button::new("meeting-more")
            .label(i18n::t_in(locale, Key::MeetingMore))
            .outline()
            .small()
            .dropdown_caret(true)
            .accessibility_label(more)
            .opens_menu(more, move |menu, _, _| {
                let action = |label, run: fn(&mut Self, &mut Window, &mut Context<Self>)| {
                    let view = view.clone();
                    kit::MenuItem::new(label).on_click(move |window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if !this.embedded || this.on_current_meeting(cx) {
                                run(this, window, cx);
                            }
                        });
                    })
                };
                menu.width(gpui::rems(18.5))
                    .when(narrow, |menu| {
                        menu.item(
                            action(i18n::t_in(locale, Key::ImportExport), Self::present_export)
                                .icon(IconName::Download),
                        )
                    })
                    .item(
                        action(rename_label, |this, window, cx| {
                            this.start_rename_from(this.delete_focus.clone(), window, cx);
                        })
                        .icon(IconName::Pencil)
                        .shortcut_for(crate::menu::RenameMeeting),
                    )
                    .when(imported, |menu| {
                        menu.item(
                            action(
                                i18n::t_in(locale, Key::MeetingHeaderChangeDate),
                                Self::open_date,
                            )
                            .icon(IconName::Calendar),
                        )
                    })
                    .item(
                        action(
                            i18n::t_menu_in(locale, MenuKey::MenuMeetingCopyTranscript, false),
                            |this, _, cx| this.copy_transcript(cx),
                        )
                        .icon(IconName::Copy)
                        .disabled(!copy),
                    )
                    .when(copy_summary, |menu| {
                        menu.item(
                            action(
                                i18n::t_menu_in(locale, MenuKey::MenuMeetingCopySummary, false),
                                |this, _, cx| this.copy_summary(cx),
                            )
                            .icon(IconName::FileText),
                        )
                    })
                    .item(
                        action(transcribe_again_label, Self::offer_transcribe_again)
                            .icon(IconName::RefreshCw)
                            .when_some(transcribe_block, kit::MenuItem::detail)
                            .disabled(!delete || transcribe_block.is_some()),
                    )
                    .separator()
                    .when(allowed && !referenced, |menu| {
                        let view = view.clone();
                        menu.item(
                            kit::MenuItem::new(recording_actions::keep_recording_label(
                                kept, locale,
                            ))
                            .on_click(move |window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.set_recording_keep_choice(!kept, window, cx)
                                });
                            })
                            .icon(IconName::Lock)
                            .disabled(keep_reason.is_some())
                            .when_some(keep_reason, kit::MenuItem::detail),
                        )
                    })
                    .when(owned, |menu| {
                        menu.item(
                            action(
                                i18n::t_in(locale, Key::MeetingDeleteRecording),
                                Self::offer_delete_recording,
                            )
                            .icon(IconName::VolumeX)
                            .disabled(!manage),
                        )
                    })
                    .item(
                        action(
                            i18n::t_in(locale, Key::MeetingRecordingRetention),
                            Self::show_recording_retention_from_more,
                        )
                        .icon(IconName::HardDrive),
                    )
                    .when(reveal, |menu| {
                        let view = view.clone();
                        let label =
                            i18n::reveal_recording_in(locale, NativePlatform::host_platform());
                        menu.item(kit::MenuItem::new(label).icon(IconName::Folder).on_click(
                            move |_, cx| {
                                if let Some(view) = view.upgrade() {
                                    let view = view.read(cx);
                                    if !view.embedded || view.on_current_meeting(cx) {
                                        view.reveal_recording(cx);
                                    }
                                }
                            },
                        ))
                    })
                    .separator()
                    .item(
                        kit::MenuItem::new(i18n::t_in(locale, Key::ShortcutsDialogTitle))
                            .icon(IconName::Keyboard)
                            .on_click(|window, cx| {
                                crate::menu::show_meeting_shortcuts(window.window_handle(), cx)
                            }),
                    )
                    .separator()
                    .item(
                        action(delete_meeting_label, Self::present_delete)
                            .icon(crate::ui::icons::icon(IconName::Trash))
                            .shortcut_for(crate::menu::DeleteMeeting)
                            .disabled(!delete),
                    )
            })
            .align_end()
            .opener(&self.delete_focus)
    }

    fn new_action(&self, meeting: &Meeting, cx: &Context<Self>) -> kit::Button {
        use crate::i18n::{self, Key};
        let id = meeting.id.clone();
        let unavailable = meeting.processing.status
            == broscribe_core::schema::ProcessingStatus::Provisional
            || self.busy.is_some();
        kit::design_button(
            "meeting-new-action",
            i18n::t(Key::ActionsShort, cx),
            kit::ActionStyle {
                variant: kit::ActionVariant::Ghost,
                size: kit::ActionSize::Small,
                before: Some(crate::ui::icons::ADD),
                disabled_reason: unavailable.then(|| i18n::t(Key::ActionsMeetingBusy, cx).into()),
                ..Default::default()
            },
            cx,
            move |this, _, cx| {
                if this.busy.is_none() {
                    this.state.update(cx, |_, cx| {
                        cx.emit(crate::state::AppEvent::NewMeetingAction {
                            meeting: id.clone(),
                            line: None,
                        })
                    });
                }
            },
        )
        .accessibility_label(i18n::t(Key::ActionsNewHere, cx))
    }

    fn date_form(&self, cx: &Context<Self>) -> Option<gpui::Div> {
        let (field, _) = self.date_edit.as_ref()?;
        let can_save = self.busy.is_none() && self.date_draft(cx).is_some();
        Some(
            div()
                .track_focus(&self.date_form_focus)
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(div().min_w(rems(13.75)).child(field.clone()))
                .child(
                    button(
                        "date-save",
                        i18n::t(Key::ActionsSave, cx),
                        can_save,
                        cx,
                        Self::submit_date,
                    )
                    .map(|button| kit::primary(button, !can_save, cx))
                    .small(),
                )
                .child(
                    button(
                        "date-cancel",
                        i18n::t(Key::CommonCancel, cx),
                        true,
                        cx,
                        Self::close_date,
                    )
                    .outline()
                    .small(),
                ),
        )
    }

    pub(super) fn header(
        &self,
        data: &MeetingData,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let narrow = self.header_narrow;
        let meeting = &data.meeting;
        let locale = i18n::locale(cx);
        let (facts, spoken) = header_facts(locale, meeting, data.app_name.as_deref(), &data.audio);
        let view = cx.weak_entity();
        let min = window.rem_size() * 40.;
        let viewport = window.viewport_size().width;
        let can_save = self.busy.is_none() && self.rename_draft(cx).is_some();
        div()
            .id("meeting-header")
            .debug_selector(|| "meeting-header".into())
            .role(Role::Group)
            .aria_label(i18n::t(Key::MeetingHeaderDetails, cx))
            .flex()
            .flex_none()
            .flex_col()
            .gap(kit::SPACE_2)
            .px(if self.stacked {
                kit::SPACE_4
            } else {
                kit::DESK_PADDING
            })
            .pt(kit::SPACE_4)
            .pb(kit::SPACE_2)
            .key_context("MeetingControls")
            .on_prepaint(move |bounds, window, cx| {
                let actual = bounds.size.width.min(viewport) < min;
                if actual != narrow {
                    let view = view.clone();
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.header_narrow != actual {
                                this.header_narrow = actual;
                                cx.notify();
                            }
                        });
                    });
                }
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .map(|row| match &self.rename {
                        Some((input, _)) => row
                            .track_focus(&self.rename_form_focus)
                            .child(
                                div().flex_1().min_w_0().flex_basis(rems(12.)).child(
                                    Input::new(input)
                                        .text_role(TextRole::Title)
                                        .aria_label(i18n::t(Key::MeetingHeaderTitle, cx)),
                                ),
                            )
                            .child(
                                button(
                                    "rename-save",
                                    i18n::t(Key::ActionsSave, cx),
                                    can_save,
                                    cx,
                                    Self::submit_rename,
                                )
                                .when_some(self.busy.as_ref(), |button, (_, reason)| {
                                    button.tooltip(i18n::t(*reason, cx))
                                })
                                .track_focus(&self.rename_save_focus)
                                .map(|button| kit::primary(button, !can_save, cx))
                                .small(),
                            )
                            .child(
                                button(
                                    "rename-cancel",
                                    i18n::t(Key::CommonCancel, cx),
                                    true,
                                    cx,
                                    Self::cancel_rename,
                                )
                                .outline()
                                .small(),
                            ),
                        // A focusable title: a reveal target like any control,
                        // ringed (never filled) while it holds keyboard focus.
                        None => {
                            row.child(crate::ui::kit::focus_target(crate::ui::kit::focus_ring(
                                &self.title_focus,
                                crate::ui::title(
                                    "meeting-title",
                                    shown_title_in(locale, meeting.title.as_deref()),
                                )
                                .aria_level(if self.embedded { 2 } else { 1 })
                                // Enter or F2 on the focused title renames
                                // the meeting; the handle makes it a stop.
                                .track_focus(&self.title_focus.clone().tab_stop(true))
                                .aria_description(i18n::t(Key::MeetingHeaderRenameHelp, cx))
                                .on_key_down(cx.listener(
                                    |this, event: &KeyDownEvent, window, cx| {
                                        if matches!(event.keystroke.key.as_str(), "enter" | "f2")
                                            && !event.keystroke.modifiers.modified()
                                        {
                                            this.start_rename(window, cx);
                                            cx.stop_propagation();
                                        }
                                    },
                                ))
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.start_rename(window, cx);
                                        cx.stop_propagation();
                                    }),
                                )
                                .flex_1()
                                .min_w_0()
                                .flex_basis(rems(12.))
                                .map(|title| {
                                    #[cfg(test)]
                                    let title = gpui::base::TestSupportExt::test_support(title);
                                    title
                                }),
                            )))
                        }
                    })
                    .child(self.speaker_history_buttons(cx))
                    .child(self.new_action(meeting, cx))
                    .when(!narrow, |row| {
                        row.child(
                            button(
                                "export-open",
                                i18n::t(Key::ImportExport, cx),
                                true,
                                cx,
                                Self::present_export,
                            )
                            .outline()
                            .small()
                            .icon(IconName::Download)
                            .track_focus(&self.export_focus)
                            .tooltip_with_action(
                                i18n::t(Key::ShortcutsLabelExportMeeting, cx),
                                &ExportMeeting,
                                None,
                            ),
                        )
                    })
                    .child(self.recording_retention_on_more(
                        self.more_menu(narrow, data, cx),
                        data,
                        window,
                        cx,
                    )),
            )
            .children(self.edit_line(&EditTarget::Title, "meeting-title-status", cx))
            .children(self.date_form(cx))
            .children(self.edit_line(&EditTarget::Date, "meeting-date-status", cx))
            .when_some(self.export_result.as_ref(), |header, path| {
                let file = path.file_name().unwrap_or_default().to_string_lossy();
                let path = path.clone();
                header.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(kit::status_line(
                            "meeting-exported",
                            StatusKind::Done,
                            i18n::fmt(i18n::Key::MeetingExported, &[("file", &file)], cx),
                            cx,
                        ))
                        .child(
                            Button::new("show-export")
                                .label(i18n::reveal_label(NativePlatform::host_platform(), cx))
                                .ghost()
                                .small()
                                .on_click(move |_, _, cx| {
                                    crate::views::export::reveal_file(&path, cx)
                                }),
                        ),
                )
            })
            .when(
                self.transcript_copy_status == Some(saved_transcript::CopyStatus::Transcript),
                |header| {
                    header.child(kit::status_line(
                        "meeting-copy-status",
                        StatusKind::Done,
                        i18n::t(Key::MeetingHeaderCopied, cx),
                        cx,
                    ))
                },
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(
                        div()
                            .id("meeting-facts")
                            .spoken(Role::Label, spoken)
                            .flex_1()
                            .min_w_0()
                            .flex_basis(rems(12.))
                            .text_role(TextRole::Body)
                            .text_color(theme.muted_foreground)
                            .child(facts),
                    )
                    .child(self.recording_retention_line(data, window, cx))
                    .child(
                        div().flex().flex_wrap().gap(kit::SPACE_2).children(
                            [
                                (
                                    Key::MeetingHeaderPrevious,
                                    Key::ShortcutsLabelPreviousMeeting,
                                    "previous-meeting",
                                    IconName::ChevronLeft,
                                    &data.neighbours[0],
                                ),
                                (
                                    Key::MeetingHeaderNext,
                                    Key::ShortcutsLabelNextMeeting,
                                    "next-meeting",
                                    IconName::ChevronRight,
                                    &data.neighbours[1],
                                ),
                            ]
                            .map(|(key, spoken, id, icon, target)| {
                                let label = i18n::t(key, cx);
                                let target = target.clone();
                                button(id, label, target.is_some(), cx, move |this, _, cx| {
                                    if let Some(id) = target.clone() {
                                        this.state
                                            .update(cx, |state, cx| state.open_meeting(id, cx));
                                    }
                                })
                                .small()
                                .ghost()
                                .icon(icon)
                                .accessibility_label(i18n::t(spoken, cx))
                            }),
                        ),
                    ),
            )
            .when(!self.recording_retention_open(cx), |header| {
                header.children(self.recording_retention_status("meeting-retention-write", cx))
            })
            .when(
                data.meeting.processing.status != ProcessingStatus::Failed,
                |header| {
                    header.children(self.edit_line(
                        &EditTarget::Processing,
                        "meeting-transcription-write",
                        cx,
                    ))
                },
            )
            .children(meeting.language_effective.as_deref().map(|language| {
                text_line(
                    "meeting-detected-language",
                    Role::Label,
                    i18n::fmt_in(
                        locale,
                        Key::MeetingDetectedLanguage,
                        &[("language", &language_name_in(locale, language))],
                    ),
                )
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground)
            }))
            .when(matches!(data.audio, AudioSource::Deleted), |header| {
                header.child(
                    text_line(
                        "audio-deleted-note",
                        Role::Note,
                        i18n::t(Key::MeetingHeaderRemaining, cx),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(theme.muted_foreground),
                )
            })
            .child(
                div()
                    .id("meeting-people-tags")
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_3()
                    .gap_y_2()
                    .when(!data.participants.is_empty(), |row| {
                        row.child(self.participants(data, cx))
                    })
                    .child(self.unknown_voices(data, window, cx))
                    .child(self.tags(meeting, cx)),
            )
    }

    fn unknown_voices(&self, data: &MeetingData, window: &Window, cx: &Context<Self>) -> Div {
        let cap = if self.header_narrow { 3 } else { 6 };
        div().flex().flex_wrap().gap(kit::SPACE_1).children(
            data.speakers
                .iter()
                .filter(|row| {
                    !row.review_dismissed
                        && matches!(row.assignment, Assignment::None | Assignment::Suggested)
                })
                .take(cap)
                .filter_map(|row| {
                    let speaker = row.id;
                    let id = ("meeting-voice-chip", speaker.number() as usize);
                    let anchor = ElementId::from(id);
                    let opener = self.voice_chip_focus.get(&speaker)?;
                    let identity = match &row.proposal {
                        Some(proposal) => kit::AvatarIdentity::Suggested {
                            name: proposal.name_in(i18n::locale(cx)),
                        },
                        None => kit::AvatarIdentity::Voice {
                            number: speaker.number(),
                        },
                    };
                    let expanded = self
                        .naming
                        .as_ref()
                        .is_some_and(|session| session.speaker_anchor.as_ref() == Some(&anchor));
                    let trigger = kit::person_chip_trigger(
                        id,
                        identity,
                        opener,
                        expanded,
                        cx,
                        move |this, window, cx| {
                            this.start_naming_at(
                                speaker,
                                Some((id.into(), this.voice_chip_focus[&speaker].clone())),
                                window,
                                cx,
                            )
                        },
                    );
                    Some(self.speaker_naming_trigger(speaker, Some(anchor), trigger, window, cx))
                }),
        )
    }

    fn participants(&self, data: &MeetingData, cx: &Context<Self>) -> impl IntoElement {
        let count = data.participants.len();
        let cap = if self.header_narrow { 3 } else { 6 };
        div()
            .id("participants")
            .role(Role::List)
            .aria_label(i18n::t(Key::MeetingHeaderParticipants, cx))
            .set_size(count)
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .children(
                data.participants
                    .iter()
                    .take(if self.participants_expanded {
                        count
                    } else {
                        cap
                    })
                    .enumerate()
                    .map(|(ix, participant)| {
                        div()
                            .id(("participant-row", ix))
                            .role(Role::ListItem)
                            .aria_label(i18n::fmt(
                                Key::MeetingHeaderParticipant,
                                &[(
                                    "number",
                                    &crate::ui::format::integer_in(i18n::locale(cx), ix + 1),
                                )],
                                cx,
                            ))
                            .in_set(ix, count)
                            .child(if let Some(person) = &participant.person {
                                let target = person.clone();
                                let focus = &self.participant_focus[person];
                                let profile = data.people.get(person);
                                let unnamed_self =
                                    profile.is_some_and(|p| p.is_self && p.name.trim().is_empty());
                                let name = if unnamed_self {
                                    person_name_in(i18n::locale(cx), &data.people, person)
                                        .unwrap_or(&participant.name)
                                } else {
                                    &participant.name
                                };
                                let open =
                                    i18n::fmt(Key::MeetingHeaderOpenPerson, &[("name", name)], cx);
                                if let Some(person) = profile {
                                    let identity = if unnamed_self {
                                        kit::AvatarIdentity::Me
                                    } else {
                                        kit::AvatarIdentity::Person {
                                            name,
                                            hue: person.hue(),
                                        }
                                    };
                                    kit::person_chip_button(
                                        ("participant", ix),
                                        identity,
                                        open,
                                        focus,
                                        cx,
                                        move |this, _, cx| {
                                            this.state.update(cx, |state, cx| {
                                                state.open_person(target.clone(), cx)
                                            });
                                        },
                                    )
                                    .into_any_element()
                                } else {
                                    button(
                                        ("participant", ix),
                                        name.to_owned(),
                                        true,
                                        cx,
                                        move |this, _, cx| {
                                            this.state.update(cx, |state, cx| {
                                                state.open_person(target.clone(), cx)
                                            });
                                        },
                                    )
                                    .ghost()
                                    .xsmall()
                                    .track_focus(focus)
                                    .accessibility_label(open)
                                    .into_any_element()
                                }
                            } else {
                                div()
                                    .id(("participant", ix))
                                    .spoken(Role::Label, participant.name.clone())
                                    .child(self.chip(participant.name.clone(), cx))
                                    .into_any_element()
                            })
                    }),
            )
            .when(count > cap, |row| {
                let remaining = count - cap;
                let (label, spoken) = if self.participants_expanded {
                    (
                        i18n::t(Key::MeetingHeaderFewer, cx).to_owned(),
                        i18n::t(Key::MeetingHeaderFewerParticipants, cx).to_owned(),
                    )
                } else {
                    (
                        i18n::fmt(
                            Key::MeetingHeaderMore,
                            &[(
                                "count",
                                &crate::ui::format::integer_in(i18n::locale(cx), remaining),
                            )],
                            cx,
                        ),
                        i18n::plural(
                            i18n::PluralKey::MeetingHeaderMoreParticipants,
                            remaining as u64,
                            cx,
                        ),
                    )
                };
                row.child(
                    button("participants-more", label, true, cx, |this, _, cx| {
                        this.participants_expanded = !this.participants_expanded;
                        cx.notify();
                    })
                    .ghost()
                    .xsmall()
                    .tooltip(spoken),
                )
            })
    }

    fn tags(&self, meeting: &Meeting, cx: &Context<Self>) -> impl IntoElement {
        div()
            .id("tags")
            .role(Role::Group)
            .aria_label(i18n::t(Key::ShortcutsGroupMeetingTags, cx))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_1)
            .children(
                meeting
                    .effective_tags()
                    .into_iter()
                    .enumerate()
                    .map(|(ix, tag)| {
                        let click_tag = tag.clone();
                        let key_tag = tag.clone();
                        let suggestion = !meeting.tags.contains(&tag);
                        let remove = Button::new(("tag-remove", ix))
                            .ghost()
                            .xsmall()
                            .icon(crate::ui::icons::DISMISS)
                            .accessibility_label(i18n::fmt(
                                Key::MeetingHeaderRemoveNamedTag,
                                &[("tag", &tag)],
                                cx,
                            ))
                            .tooltip(i18n::t(Key::MeetingHeaderRemoveTag, cx))
                            .track_focus(&self.tag_focus[&tag])
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_tag(click_tag.clone(), window, cx)
                            }))
                            .key_context("MeetingTag")
                            .on_action(cx.listener(
                                move |this, _: &RemoveMeetingTag, window, cx| {
                                    this.remove_tag(key_tag.clone(), window, cx);
                                },
                            ));
                        kit::tag_chip(tag.clone(), cx)
                            .id(("tag", ix))
                            .spoken(
                                Role::Label,
                                i18n::fmt(Key::MeetingHeaderTagLabel, &[("tag", &tag)], cx),
                            )
                            .when(suggestion, |chip| {
                                chip.tooltip(|window, cx| {
                                    Tooltip::new(i18n::t(Key::MeetingHeaderSuggested, cx))
                                        .build(window, cx)
                                })
                            })
                            .child(remove)
                    }),
            )
            .child(if self.tag_open {
                let suggestions = self.tag_suggestions(cx);
                let count = suggestions.len();
                div()
                    .w(rems(10.))
                    .max_w_full()
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        let count = this.tag_suggestions(cx).len();
                        if count > 0 {
                            match event.keystroke.key.as_str() {
                                "up" => {
                                    this.tag_choice = Some(
                                        this.tag_choice
                                            .map_or(count - 1, |index| (index + count - 1) % count),
                                    )
                                }
                                "down" => {
                                    this.tag_choice =
                                        Some(this.tag_choice.map_or(0, |index| (index + 1) % count))
                                }
                                _ => return,
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }))
                    .child(
                        // The combobox holds the kit tag field, its focus target.
                        kit::focus_target(
                            gpui::base::Select::new("meeting-tag-combobox")
                                .open(!suggestions.is_empty())
                                .accessibility_label(i18n::t(Key::MeetingHeaderAddTag, cx))
                                .content_focus_handle(&self.tag_input.read(cx).focus_handle(cx))
                                .on_dismiss({
                                    let view = cx.weak_entity();
                                    move |window, cx| {
                                        let _ =
                                            view.update(cx, |view, cx| view.close_tag(window, cx));
                                    }
                                })
                                .flex()
                                .flex_col()
                                .child(
                                    Input::new(&self.tag_input)
                                        .aria_label(i18n::t(Key::MeetingHeaderTag, cx)),
                                )
                                .when(!suggestions.is_empty(), |field| {
                                    field.child(
                                        div()
                                            .id("meeting-tag-suggestions")
                                            .role(Role::ListBox)
                                            .aria_label(i18n::t(
                                                Key::MeetingHeaderSuggestedTags,
                                                cx,
                                            ))
                                            .set_size(count)
                                            .flex()
                                            .flex_col()
                                            .children(suggestions.into_iter().enumerate().map(
                                                |(index, tag)| {
                                                    let tag = tag.to_owned();
                                                    kit::list_row(
                                                        ("suggested-tag", index),
                                                        self.tag_choice == Some(index),
                                                        false,
                                                        cx,
                                                    )
                                                    .role(Role::ListBoxOption)
                                                    .aria_label(tag.clone())
                                                    .in_set(index, count)
                                                    .aria_selected(self.tag_choice == Some(index))
                                                    .child(tag.clone())
                                                    .on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.choose_tag(&tag, window, cx)
                                                        },
                                                    ))
                                                },
                                            )),
                                    )
                                }),
                        ),
                    )
                    .into_any_element()
            } else {
                button(
                    "meeting-add-tag",
                    i18n::t(Key::MeetingHeaderAddTag, cx),
                    true,
                    cx,
                    Self::open_tag,
                )
                .ghost()
                .xsmall()
                .track_focus(&self.add_tag_focus)
                .icon(IconName::TagPlus)
                .into_any_element()
            })
            .children(self.edit_line(&EditTarget::Tags, "meeting-tags-status", cx))
    }

    pub(super) fn recording_notice(
        &self,
        data: &MeetingData,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        if let AudioSource::Missing { path } = &data.audio {
            let text = path.as_ref().map_or_else(
                || i18n::t(Key::MeetingVoiceAudioMissing, cx).to_owned(),
                |path| {
                    i18n::fmt(
                        Key::MeetingFailureMissingAt,
                        &[("path", &display_path(path))],
                        cx,
                    )
                },
            );
            let folder = data.missing_folder.clone();
            return Some(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(kit::status_line_role(
                        "audio-missing",
                        StatusKind::Attention,
                        Role::Alert,
                        text,
                        cx,
                    ))
                    .children(folder.map(|folder| {
                        button(
                            "recording-show-folder",
                            i18n::reveal_folder_in(
                                i18n::locale(cx),
                                NativePlatform::host_platform(),
                            ),
                            true,
                            cx,
                            move |_, _, cx| crate::views::export::reveal_file(&folder, cx),
                        )
                        .small()
                    }))
                    .child(
                        button(
                            "recording-check-again",
                            i18n::t(Key::MeetingFailureCheckAgain, cx),
                            true,
                            cx,
                            |this, window, cx| this.reload(window, cx),
                        )
                        .small(),
                    )
                    .into_any_element(),
            );
        }
        if !matches!(data.audio, AudioSource::Available { .. }) {
            return None;
        }
        let locale = i18n::locale(cx);
        if let Some(cause) = &self.playback.cache_failed {
            let text = failure_text(
                i18n::t(Key::MeetingFailurePrepare, cx),
                &cause.text_in(locale),
                "",
            );
            return Some(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(kit::status_line(
                        "audio-unsupported",
                        StatusKind::Failed,
                        text,
                        cx,
                    ))
                    .child(
                        button(
                            "audio-cache-retry",
                            i18n::t(Key::CommonTryAgain, cx),
                            true,
                            cx,
                            |this, window, cx| {
                                this.play_following(this.playback.position_s, window, cx);
                            },
                        )
                        .small(),
                    )
                    .into_any_element(),
            );
        }
        self.playback.error.as_ref().map(|cause| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(kit::status_line(
                    "audio-error",
                    StatusKind::Failed,
                    playback_failure_in(locale, &cause.text_in(locale)),
                    cx,
                ))
                .child(
                    button(
                        "audio-playback-retry",
                        i18n::t(Key::CommonTryAgain, cx),
                        true,
                        cx,
                        |this, window, cx| {
                            this.play_following(this.playback.position_s, window, cx);
                        },
                    )
                    .small(),
                )
                .into_any_element()
        })
    }

    fn playback_state_label(&self, data: &MeetingData, cx: &App) -> Option<String> {
        let key = if self.playback.pending_start.is_some() {
            if !self.job_display(cx).preparing_cache
                && let Some(ahead) = data.cache_ahead
            {
                return Some(if ahead == 0 {
                    i18n::t(Key::MeetingPlaybackPreparingNext, cx).into()
                } else {
                    i18n::plural(PluralKey::MeetingPlaybackPreparingAhead, ahead as u64, cx)
                });
            }
            Key::MeetingPlaybackPreparing
        } else if self.playback.preparing {
            Key::MeetingPlaybackOpening
        } else if self.playback.loaded && self.playback.playing {
            Key::MeetingLinePlaying
        } else if self.playback.loaded {
            Key::RecordStatusPaused
        } else if self.playback.finished {
            Key::MeetingPlaybackFinished
        } else if self.playback.error.is_some() || self.playback.cache_failed.is_some() {
            return None;
        } else if self.playback.cache_changed {
            Key::MeetingPlaybackChanged
        } else {
            Key::MeetingPlaybackReady
        };
        Some(i18n::t(key, cx).into())
    }

    pub(super) fn playback_bar(
        &self,
        data: &MeetingData,
        cx: &Context<Self>,
    ) -> Option<impl IntoElement> {
        if !matches!(data.audio, AudioSource::Available { .. }) {
            return None;
        }
        let locale = i18n::locale(cx);
        let starting = self.playback.pending_start.is_some() || self.playback.preparing;
        let (action, icon) = if starting {
            (Key::CommonCancel, crate::ui::icons::STOP)
        } else if self.playback.playing {
            (Key::MeetingPlaybackPause, crate::ui::icons::PAUSE)
        } else if self.playback.cache_changed {
            (Key::MeetingPlaybackPrepare, crate::ui::icons::PLAY)
        } else {
            (Key::MenuMeetingPlay, crate::ui::icons::PLAY)
        };
        let label = i18n::t_in(locale, action);
        let narrow = self.header_narrow;
        let position = self.scrub.unwrap_or(self.playback.position_s);
        let elapsed = format_clock(position);
        let position_text = if narrow {
            elapsed
        } else {
            format!("{elapsed} / {}", format_clock(data.meeting.duration_s))
        };
        let position_label = i18n::fmt_in(
            locale,
            Key::SetupVoiceMeterTotal,
            &[
                ("elapsed", &spoken_position_in(locale, position)),
                (
                    "total",
                    &spoken_position_in(locale, data.meeting.duration_s),
                ),
            ],
        );
        let speeds = ["0.75", "1", "1.25", "1.5", "1.75", "2"]
            .into_iter()
            .map(|rate| {
                // Only the label uses the locale's decimal separator.
                let label = match locale {
                    Locale::EnUs => format!("{rate}×"),
                    Locale::PtBr | Locale::FrFr => format!("{}×", rate.replace('.', ",")),
                };
                OptionItem::new(rate, label)
            })
            .collect();
        let skip = |id, name, description, delta, icon, action: &dyn gpui::Action| {
            let time = seconds_in(locale, 15);
            let label = i18n::fmt_in(locale, name, &[("time", &time)]);
            button(id, time, !starting, cx, move |this, window, cx| {
                this.seek_relative(delta, window, cx)
            })
            .ghost()
            .small()
            .icon(icon)
            .accessibility_label(label)
            .tooltip_with_action(i18n::t_in(locale, description), action, None)
        };
        let colors = crate::ui::brand::brand(cx);
        Some(
            div()
                .flex()
                .flex_col()
                .gap(kit::SPACE_1)
                .px(kit::SPACE_3)
                .pt(kit::SPACE_3)
                .pb(kit::SPACE_2)
                .border_b_1()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .id("playback-bar")
                        .role(Role::Toolbar)
                        .aria_label(i18n::t_in(locale, Key::MeetingPlaybackToolbar))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(if narrow { kit::SPACE_1 } else { kit::SPACE_2 })
                        .min_h(kit::CONTROL_MD)
                        .child(
                            kit::design_button(
                                "play-pause",
                                label,
                                kit::ActionStyle {
                                    variant: kit::ActionVariant::Primary,
                                    size: kit::ActionSize::Small,
                                    before: Some(icon),
                                    ..Default::default()
                                },
                                cx,
                                Self::toggle_playback,
                            )
                            .min_w(rems(5.5))
                            .flex_none()
                            .tooltip_with_action(
                                label,
                                &ToggleMeetingPlaybackShortcut,
                                None,
                            ),
                        )
                        .when(!narrow, |row| {
                            row.child(skip(
                                "playback-back",
                                Key::MeetingPlaybackBack,
                                Key::ShortcutsLabelBack15s,
                                -15.,
                                IconName::RotateCcw,
                                &BackFifteenSecondsShortcut,
                            ))
                            .child(skip(
                                "playback-forward",
                                Key::MeetingPlaybackForward,
                                Key::ShortcutsLabelForward15s,
                                15.,
                                IconName::RotateCw,
                                &ForwardFifteenSecondsShortcut,
                            ))
                        })
                        .children(self.slider.as_ref().map(|(slider, ..)| {
                            let duration = data.meeting.duration_s;
                            div()
                                .flex_1()
                                .min_w(rems(if narrow { 4. } else { 5. }))
                                .relative()
                                .child(kit::focus_target(
                                    Slider::new(slider)
                                        .horizontal()
                                        .rounded_full()
                                        .bg(colors.primary)
                                        .text_color(colors.primary)
                                        .accessibility_label(i18n::t_in(
                                            locale,
                                            Key::MeetingPlaybackPosition,
                                        )),
                                ))
                                .when(duration > 0., |slider| {
                                    slider.child(
                                        div().absolute().left_2().right_2().bottom_0().children(
                                            self.timeline.iter().enumerate().map(
                                                |(index, marker)| {
                                                    let tick = div()
                                                        .id(("scrub-marker", index))
                                                        .absolute()
                                                        .left(gpui::relative(
                                                            (marker.at / duration).clamp(0., 1.)
                                                                as f32,
                                                        ))
                                                        .bottom_0()
                                                        .when_else(
                                                            marker.is_note(),
                                                            |tick| {
                                                                tick.size(kit::SPACE_1)
                                                                    .rounded_full()
                                                            },
                                                            |tick| {
                                                                tick.w(kit::SPACE_HALF)
                                                                    .h(kit::SPACE_2)
                                                                    .rounded(kit::RADIUS_SMALL)
                                                            },
                                                        )
                                                        .bg(cx.theme().muted_foreground);
                                                    #[cfg(test)]
                                                    let tick =
                                                        gpui::base::TestSupportExt::test_support(
                                                            tick,
                                                        );
                                                    tick
                                                },
                                            ),
                                        ),
                                    )
                                })
                        }))
                        .child(
                            tabular(div())
                                .id("playback-position")
                                .debug_selector(|| "playback-position".into())
                                .spoken(Role::Label, position_label)
                                .child(position_text)
                                .flex_none()
                                .whitespace_nowrap()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_role(TextRole::Mono)
                                .text_color(cx.theme().foreground),
                        )
                        .child(
                            div().w(rems(5.)).flex_none().child(
                                Picker::new(
                                    "playback-speed",
                                    i18n::t_in(locale, Key::MeetingPlaybackSpeed),
                                    speeds,
                                    self.state.read(cx).playback_rate.to_string(),
                                    cx,
                                    |this, value, window, cx| {
                                        if let Ok(rate) = value.parse() {
                                            this.set_playback_rate(rate, window, cx);
                                        }
                                    },
                                )
                                .compact(),
                            ),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_x(kit::SPACE_3)
                        .gap_y(kit::SPACE_1)
                        .children(self.playback_state_label(data, cx).map(|state| {
                            text_line("playback-state", Role::Status, state)
                                .min_w_0()
                                .text_role(TextRole::Caption)
                                .text_color(cx.theme().muted_foreground)
                        }))
                        .child(self.follow_control(cx)),
                ),
        )
    }

    fn follow_control(&self, cx: &Context<Self>) -> Button {
        let following = self.following_transcript;
        let colors = crate::ui::brand::brand(cx);
        kit::design_button(
            "transcript-follow",
            if following {
                i18n::t(Key::MeetingPlaybackFollowing, cx)
            } else {
                i18n::t(Key::MeetingPlaybackFollow, cx)
            },
            kit::ActionStyle {
                size: kit::ActionSize::Small,
                before: Some(if following {
                    crate::ui::icons::DONE
                } else {
                    IconName::Minus
                }),
                ..Default::default()
            },
            cx,
            |this, _, cx| {
                this.following_transcript = !this.following_transcript;
                if this.following_transcript
                    && let Some(ix) = this.playback.current_line
                {
                    this.reveal_transcript_line(ix);
                }
                cx.notify();
            },
        )
        .when(following, |button| {
            button
                .bg(colors.selected)
                .text_color(colors.selected_foreground)
        })
    }
}
