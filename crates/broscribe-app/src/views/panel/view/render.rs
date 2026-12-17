//! Recording panel layout and transcript rendering.

use super::*;
use gpui::assets::IconName;
use gpui::base::Selectable as _;
use gpui::component::button::ButtonCustomVariant;
use kit::{DialogBody as _, SPACE_1, SPACE_2};

const DISCARD_CLEANUP_ATTENTION: &str = "Discard cleanup needs attention";
const DISCARD_WAITING: &str = "Discard waiting for retry";

/// Compact floating-pill level bars driven directly by `LiveMeters`.
pub(in crate::views::panel) struct CompactLiveMeters {
    meters: Entity<crate::daemon::LiveMeters>,
    _subscription: Subscription,
}

impl CompactLiveMeters {
    pub(super) fn new(meters: Entity<crate::daemon::LiveMeters>, cx: &mut Context<Self>) -> Self {
        let _subscription = cx.observe(&meters, |_, _, cx| cx.notify());
        Self {
            meters,
            _subscription,
        }
    }
}

impl Render for CompactLiveMeters {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        const BAR_WEIGHTS: [f32; 7] = [0.35, 0.65, 0.92, 1.0, 0.88, 0.62, 0.35];
        let (levels, states) = {
            let meters = self.meters.read(cx);
            (meters.levels(), meters.states())
        };
        let colours = crate::ui::brand::brand(cx);
        let track_bars = |id: &'static str,
                          track: kit::Track,
                          dbfs: i16,
                          state: kit::MeterState,
                          colour: gpui::Hsla| {
            let label = match track {
                kit::Track::Me => "Me",
                kit::Track::Others => "Others",
            };
            let dbfs = if state == kit::MeterState::Recording {
                f32::from(dbfs).clamp(-60., 0.)
            } else {
                -60.
            };
            let (_, has_sound) = kit::meter_readout(dbfs);
            let activity = match state {
                kit::MeterState::Recording => "recording",
                kit::MeterState::Paused => "paused",
                kit::MeterState::Retrying => "retrying",
                kit::MeterState::NoAccess => "no access",
                kit::MeterState::Unknown => "capture status unavailable",
                kit::MeterState::Disconnected => "not connected",
            };
            let words = if state == kit::MeterState::Recording {
                let sound = if has_sound { "sound" } else { "silent" };
                format!("{label}: {activity}, {sound}")
            } else {
                format!("{label}: {activity}")
            };
            let fraction = if state == kit::MeterState::Recording {
                kit::meter_fraction(dbfs)
            } else {
                0.0
            };
            div()
                .id(id)
                .role(Role::Meter)
                .aria_label(SharedString::from(words))
                .aria_numeric_value(f64::from(dbfs))
                .aria_min_numeric_value(-60.)
                .aria_max_numeric_value(0.)
                .flex()
                .items_center()
                .gap(gpui::rems(0.1875))
                .h(gpui::rems(1.25))
                .children(BAR_WEIGHTS.into_iter().map(|weight| {
                    let height = gpui::rems(0.1875 + fraction * 0.9375 * weight);
                    div()
                        .w(gpui::rems(0.1875))
                        .h(height)
                        .rounded_full()
                        .bg(colour)
                }))
        };
        div()
            .id("compact-audio-levels")
            .debug_selector(|| "compact-audio-levels".into())
            .role(Role::Group)
            .aria_label("Audio levels")
            .flex()
            .flex_wrap()
            .items_center()
            .min_w_0()
            .max_w_full()
            .gap(SPACE_2)
            .child(track_bars(
                "compact-meter-me",
                kit::Track::Me,
                levels[0],
                states[0],
                colours.visor_foreground,
            ))
            .child(track_bars(
                "compact-meter-others",
                kit::Track::Others,
                levels[1],
                states[1],
                colours.visor_accent,
            ))
    }
}

struct CompactIconButton<'a> {
    id: &'static str,
    icon: IconName,
    label: &'static str,
    tooltip: &'static str,
    action: Option<&'static dyn gpui::Action>,
    tint: Option<gpui::Hsla>,
    ghost: bool,
    disabled_reason: Option<&'static str>,
    focus: Option<&'a gpui::FocusHandle>,
}

fn visor_button_variant(primary: bool) -> kit::ActionVariant {
    if primary {
        kit::ActionVariant::VisorPrimary
    } else {
        kit::ActionVariant::Visor
    }
}

fn pill_shell(cx: &App) -> gpui::Div {
    let colours = crate::ui::brand::brand(cx);
    div()
        .relative()
        .w_full()
        .min_h(gpui::rems(2.75))
        .px(SPACE_2)
        .py(SPACE_1)
        .rounded(kit::RADIUS_VISOR)
        .border_1()
        .border_color(colours.visor_rim)
        .bg(colours.visor)
        .shadow(colours.card_shadow())
        .text_color(colours.visor_foreground)
        .flex()
        .flex_wrap()
        .items_center()
        .gap(SPACE_2)
}

fn transcript_empty(connected: bool, preview: &PreviewState) -> String {
    if !connected {
        return "Live transcript paused while BroScribe Agent is disconnected. The recording is unaffected.".into();
    }
    match preview {
        PreviewState::Off => "Live transcript is off for this recording. The full transcript is made after the meeting.".into(),
        _ => preview_notice(preview).unwrap_or_else(|| "Listening. Lines appear a few seconds after someone speaks.".into()),
    }
}

const PROCESS_NOW_EXPLANATION: &str =
    "Make a draft transcript of what's recorded so far. Recording continues.";

fn visor(
    face: kit::Face,
    state: impl Into<SharedString>,
    keep_title_together: bool,
    trailing: Option<(&'static str, AnyElement)>,
    context: Option<String>,
    cx: &App,
) -> Stateful<gpui::Div> {
    kit::visor_shell(cx)
        .w_full()
        .flex_wrap()
        .gap_x(SPACE_2)
        .gap_y(SPACE_2)
        .px_3()
        .justify_between()
        .id("recording-visor")
        .debug_selector(|| "recording-visor".into())
        .role(Role::Group)
        .aria_label("Recording state")
        .child(
            div()
                .flex()
                .items_center()
                .gap(kit::SPACE_2)
                .flex_basis(gpui::rems(11.))
                .flex_grow(1.)
                .min_w_0()
                .child(kit::visor_face(face, cx))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(kit::SPACE_HALF)
                        .child(
                            div()
                                .flex()
                                .gap_x(SPACE_1)
                                .when_else(
                                    keep_title_together,
                                    |title| title.whitespace_nowrap(),
                                    |title| title.flex_wrap(),
                                )
                                .when(face == kit::Face::Recording, |row| {
                                    row.text_color(crate::ui::brand::brand(cx).visor_recording)
                                })
                                .child(
                                    text_line("visor-state", Role::Status, state)
                                        .when(keep_title_together, |state| state.flex_none())
                                        .debug_selector(|| "visor-state".into()),
                                )
                                .when_some(trailing, |row, (separator, value)| {
                                    row.when(!separator.is_empty(), |row| row.child(separator))
                                        .child(value)
                                }),
                        )
                        .when_some(context, |el, context| {
                            el.child(
                                text_line("visor-context", Role::Label, context)
                                    .text_role(TextRole::Caption)
                                    .text_color(crate::ui::brand::brand(cx).visor_accent)
                                    .whitespace_normal(),
                            )
                        }),
                ),
        )
}

fn recording_facts(recording: &RecordingState) -> String {
    let app = recording
        .auto_stop
        .as_ref()
        .and_then(|status| status.app.as_ref())
        .map(|app| app.app_name.as_str())
        .or(recording.app.as_deref())
        .filter(|app| !app.trim().is_empty());
    format!(
        "{} · started at {}",
        app.unwrap_or("Recording"),
        crate::ui::format::local_time(&recording.started_at)
    )
}

const DISCONNECTED_CONTROL: &str = "Can’t reach BroScribe Agent";

fn disconnected_button(button: Button, connected: bool, cx: &App) -> Button {
    button.when(!connected, |button| {
        kit::disable_with_reason(button, true, DISCONNECTED_CONTROL, cx)
    })
}

fn saved_words(count: usize) -> String {
    if count == 0 {
        "Saved".into()
    } else {
        format!(
            "Saved · {count} {} to review",
            if count == 1 { "name" } else { "names" }
        )
    }
}

impl RecordingPanel {
    pub(super) fn live_page(&self, cx: &App) -> bool {
        !self.compact_layout()
            && self.tab == RecordingPanelTab::Transcript
            && self.model(cx).recording.is_some()
    }

    pub(in crate::views::panel) fn dock_attendance_status(
        &self,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(session) = self.model(cx).active_session() else {
            return Vec::new();
        };
        [Control::Participant, Control::Roster]
            .into_iter()
            .filter_map(|control| self.status_for(control, session, cx))
            .collect()
    }

    fn track_problems(&self, recording: &RecordingState, cx: &Context<Self>) -> Vec<AnyElement> {
        use gpui::component::popover::Popover;
        let model = self.model(cx);
        let mut problems = Vec::new();
        for track in [Track::Mic, Track::System] {
            let index = track.index();
            use TrackCaptureState::*;
            let capture = model.track_capture(recording, track);
            let dropped = capture.dropped_frames;
            let (summary, alert) = match capture.state {
                NoAccess if recording.status == RecordingStatus::Paused => {
                    ("will record silence when you resume", true)
                }
                NoAccess => ("recording silence", true),
                Restarting | Waiting => ("retrying audio device", true),
                Unknown => ("capture status unavailable", true),
                Capturing if capture.resumed.is_some() => ("audio is back", false),
                Capturing if dropped > 0 => ("audio frames lost", false),
                Capturing => continue,
            };
            let words = format!("{} · {summary}", track_label(track));
            let state = self.state.clone();
            let permission = match track {
                Track::Mic => broscribe_ipc::CaptureAccess {
                    microphone: model.access.microphone,
                    ..Default::default()
                },
                Track::System => broscribe_ipc::CaptureAccess {
                    system_audio: model.access.system_audio,
                    ..Default::default()
                },
            };
            let status = recording.status;
            let device_detail = match capture.state {
                Restarting | Waiting | Unknown => Some(track_capture_text(track, capture.state).0),
                Capturing => capture.resumed.map(capture_warning_text),
                NoAccess => None,
            };
            problems.push(
                div()
                    .id(("track-notice", index))
                    .when(alert, |line| line.spoken(Role::Alert, words.clone()))
                    .child(
                        Popover::new(("track-explanation", index))
                            .trigger(
                                Button::new(("track-problem", index))
                                    .label(words.clone())
                                    .accessibility_label(format!("{words}. Show track details"))
                                    .dropdown_caret(true)
                                    .small()
                                    .ghost(),
                            )
                            .content(kit::layered(
                                "track-explanation-layer",
                                "Track details",
                                move |_, _, cx| {
                                    let state_for_settings = state.clone();
                                    kit::stack()
                                        .max_w(gpui::rems(18.))
                                        .children(kit::capture_access_warnings(
                                            permission,
                                            Some(status),
                                            &state,
                                            cx,
                                        ))
                                        .when_some(device_detail.clone(), |body, words| {
                                            body.child(text_line(
                                                "track-explanation-text",
                                                Role::Label,
                                                words,
                                            ))
                                        })
                                        .when(dropped > 0, |body| {
                                            body.child(text_line(
                                                "track-dropped-explanation",
                                                Role::Label,
                                                format!(
                                                    "{dropped} audio frames lost before saving"
                                                ),
                                            ))
                                        })
                                        .child(
                                            Button::new("track-recording-settings")
                                                .label("Open Recording settings")
                                                .small()
                                                .ghost()
                                                .on_click(move |_, _, cx| {
                                                    state_for_settings.update(cx, |_, cx| {
                                                        cx.emit(AppEvent::OpenSettings(Some(
                                                            SettingsPage::Recording,
                                                        )))
                                                    });
                                                }),
                                        )
                                },
                            )),
                    )
                    .into_any_element(),
            );
        }
        problems
    }

    fn active_title(&self, recording: &RecordingState, cx: &Context<Self>) -> AnyElement {
        let session = &recording.session_id;
        let paused = recording.status == RecordingStatus::Paused;
        let editor = self.titles.get(session);
        let title = editor
            .and_then(|editor| editor.seen.as_deref())
            .or(recording.title.as_deref())
            .filter(|title| !title.trim().is_empty());
        let edit = title.is_none()
            || editor.is_some_and(|editor| editor.revealed)
            || self.title_draft(session, cx).is_some();
        let target = session.clone();
        let title_button = title.map(|title| {
            Button::new("panel-edit-title")
                .child(
                    div()
                        .min_w_0()
                        .whitespace_normal()
                        .text_role(TextRole::Subheading)
                        .child(title.to_owned()),
                )
                .child(
                    crate::ui::icons::icon(IconName::Pencil)
                        .text_color(cx.theme().muted_foreground),
                )
                .accessibility_label(format!("Rename meeting: {title}"))
                .ghost()
                .h_auto()
                .min_h(kit::CONTROL_SM)
                .px_1()
                .justify_start()
                .max_w_full()
                .when_some(editor, |button, editor| {
                    button.track_focus(&editor.rename_focus)
                })
                .map(|button| disconnected_button(button, self.daemon.read(cx).connected, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.reveal_title(&target, false, window, cx);
                }))
        });
        let facts = text_line(
            "panel-recording-facts",
            Role::Label,
            recording_facts(recording),
        )
        .debug_selector(|| "panel-recording-facts".into())
        .text_role(TextRole::Caption)
        .text_color(cx.theme().muted_foreground)
        .min_w_0();
        div()
            .id(SharedString::from(format!(
                "active-title-{session}-{paused}"
            )))
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(SPACE_1)
            .map(|el| {
                if edit {
                    el.children(self.title_editor(session, cx)).child(facts)
                } else {
                    el.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x(SPACE_2)
                            .children(title_button)
                            .child(facts),
                    )
                    .children(self.status_for(Control::Title, session, cx))
                }
            })
            .into_any_element()
    }

    fn capture_controls(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let session = &recording.session_id;
        let connected = self.daemon.read(cx).connected;
        let busy = self.pending(Control::Session, Some(session));
        let grace = self.grace_pending(cx);
        let paused = recording.status == RecordingStatus::Paused;
        let disabled_reason = if !connected {
            Some(DISCONNECTED_CONTROL.into())
        } else if busy {
            Some("Waiting for BroScribe Agent to answer the recording control.".into())
        } else {
            None
        };
        let control = |id, label, action, primary, focus| {
            let target = session.clone();
            kit::design_button(
                id,
                label,
                kit::ActionStyle {
                    variant: visor_button_variant(primary),
                    size: kit::ActionSize::Small,
                    disabled_reason: disabled_reason.clone(),
                    ..Default::default()
                },
                cx,
                move |this, window, cx| {
                    if this.model(cx).active_session() == Some(&target) {
                        if matches!(action, SessionCommand::Stop) {
                            this.watching_stop = Some(target.clone());
                        }
                        this.session_action(&target, action, window, cx);
                    }
                },
            )
            .when(focus && connected, |button| {
                button.track_focus(&self.first_control)
            })
        };
        let (label, action) = if paused {
            ("Resume", SessionCommand::Resume)
        } else {
            ("Pause", SessionCommand::Pause)
        };
        div()
            .id(SharedString::from(format!(
                "panel-controls-{session}-{paused}"
            )))
            .debug_selector(|| "panel-controls".into())
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .ml_auto()
            .gap(SPACE_2)
            .max_w_full()
            .child(kit::focus_target(control(
                "panel-pause",
                label,
                action,
                paused && !grace,
                true,
            )))
            .child(kit::focus_target(control(
                "panel-stop",
                "Stop and save",
                SessionCommand::Stop,
                !paused && !grace,
                false,
            )))
    }

    fn compact_icon_button(
        &self,
        spec: CompactIconButton<'_>,
        cx: &Context<Self>,
        on_press: impl Fn(&mut Self, &mut Window, &mut Context<Self>) + 'static,
    ) -> Button {
        let theme = cx.theme();
        let colours = crate::ui::brand::brand(cx);
        let pill_bg = if spec.ghost {
            gpui::transparent_black()
        } else {
            theme.muted
        };
        let fg = if spec.disabled_reason.is_some() {
            colours.visor_accent
        } else {
            spec.tint.unwrap_or(colours.visor_foreground)
        };
        let button = Button::new(spec.id)
            .icon(spec.icon)
            .small()
            .accessibility_label(spec.label)
            .when(spec.disabled_reason.is_none(), |button| {
                if let Some(action) = spec.action {
                    button.tooltip_with_action(spec.tooltip, action, None)
                } else {
                    button.tooltip(spec.tooltip)
                }
            })
            .when_some(spec.disabled_reason, |button, reason| {
                kit::disable_with_reason(button, true, reason, cx)
            })
            .when_some(spec.focus, |button, handle| button.track_focus(handle))
            .on_click(cx.listener(move |this, _, window, cx| {
                on_press(this, window, cx);
            }));
        let styled = if spec.ghost {
            button.ghost().text_color(fg)
        } else {
            button
                .custom(
                    ButtonCustomVariant::new(cx)
                        .color(pill_bg)
                        .foreground(fg)
                        .hover(theme.secondary_hover)
                        .active(theme.secondary_active),
                )
                .bg(pill_bg)
                .when(spec.disabled_reason.is_some(), |button| {
                    button.text_color(colours.visor_accent)
                })
        };
        let id = spec.id;
        styled
            .rounded_full()
            .size(kit::CONTROL_SM)
            .p_0()
            .debug_selector(move || id.into())
    }

    fn compact_expand_button(&self, cx: &Context<Self>) -> Button {
        self.compact_icon_button(
            CompactIconButton {
                id: "panel-compact",
                icon: IconName::Maximize,
                label: "Expand view",
                tooltip: "Open recording controls",
                action: None,
                tint: None,
                ghost: true,
                disabled_reason: None,
                focus: Some(&self.compact_focus),
            },
            cx,
            |this, window, cx| this.change_compact_mode(window, cx),
        )
    }

    fn bookmark_button(
        &self,
        session: &str,
        connected: bool,
        compact: bool,
        cx: &Context<Self>,
    ) -> Button {
        let target = session.to_owned();
        kit::design_button(
            "panel-bookmark",
            "Bookmark",
            kit::ActionStyle {
                variant: if compact {
                    kit::ActionVariant::Visor
                } else {
                    kit::ActionVariant::Outline
                },
                size: if compact {
                    kit::ActionSize::Small
                } else {
                    kit::ActionSize::Medium
                },
                before: Some(IconName::Bookmark),
                disabled_reason: (!connected).then(|| DISCONNECTED_CONTROL.into()),
                ..Default::default()
            },
            cx,
            move |this, window, cx| this.bookmark_for(&target, compact, window, cx),
        )
        .debug_selector(|| "panel-bookmark".into())
        .tooltip_with_action(
            if compact {
                "Mark this moment."
            } else {
                "Mark this moment. Text in the note field becomes its label."
            },
            &crate::menu::AddBookmark,
            None,
        )
        .when(self.pending(Control::Note, Some(session)), |button| {
            button.disabled(true)
        })
    }

    fn recording_footer(
        &self,
        recording: &RecordingState,
        connected: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let session = &recording.session_id;
        let paused = recording.status == RecordingStatus::Paused;
        let elapsed = self.model(cx).elapsed_s(Instant::now());
        div()
            .id("panel-recording-footer")
            .debug_selector(|| "panel-recording-footer".into())
            .role(Role::Group)
            .aria_label("Recording notes and bookmarks")
            .flex()
            .flex_col()
            .gap(SPACE_1)
            .flex_none()
            .px_4()
            .pb(SPACE_2)
            .child(
                text_line(
                    "panel-note-time",
                    Role::Label,
                    format!("Note at {}", format_clock(elapsed)),
                )
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .id(SharedString::from(format!(
                        "recording-note-{session}-{paused}"
                    )))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(SPACE_2)
                    .child(
                        div()
                            .debug_selector(|| "panel-note-field".into())
                            .flex_1()
                            .flex_basis(gpui::rems(6.))
                            .min_w_0()
                            .child(
                                Input::new(&self.drafts.note)
                                    .aria_label("Note")
                                    .disabled(!connected),
                            ),
                    )
                    .child(self.bookmark_button(session, connected, false, cx)),
            )
            .children(self.status_for(Control::Note, session, cx))
    }

    fn saving_stack(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let model = self.model(cx);
        let issues_by_session: std::collections::HashMap<&str, &broscribe_ipc::JournalIssue> =
            model
                .journal_issues
                .iter()
                .map(|issue| (issue.session_id.as_str(), issue))
                .collect();
        // Keep the current controls reachable if several jobs are outstanding.
        if model.stopped.len() > 1 {
            let count = model.stopped.len();
            let mut failed = 0usize;
            let mut attention = 0usize;
            for entry in &model.stopped {
                let issue = issues_by_session.get(entry.session_id.as_str()).copied();
                match save_failure(&entry.state, issue) {
                    Some(SaveFailure::LibraryBlocked { .. }) => attention += 1,
                    Some(SaveFailure::Manual | SaveFailure::Repair) => failed += 1,
                    _ if matches!(entry.state, StoppedRecordingState::Failed { .. }) => failed += 1,
                    _ => {}
                }
            }
            let (face, words) = if failed > 0 {
                (
                    kit::Face::Attention,
                    format!("{count} other recordings · {failed} couldn't transcribe"),
                )
            } else if attention > 0 {
                let locale = crate::i18n::locale(cx);
                let total = count.to_string();
                (
                    kit::Face::Attention,
                    crate::i18n::fmt_plural_in(
                        locale,
                        crate::i18n::PluralKey::RecordSavingOtherAttention,
                        attention as u64,
                        &[("total", &total)],
                    ),
                )
            } else {
                (
                    kit::Face::Working,
                    format!("{count} other recordings saving"),
                )
            };
            return vec![
                kit::visor_status(
                    "other-recordings-summary",
                    face,
                    Some(words.into()),
                    None,
                    [Button::new("show-other")
                        .label("Show")
                        .small()
                        .outline()
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.show_details(window, cx);
                            this.other_recordings_anchor.scroll_to(window, cx);
                        }))
                        .into_any_element()],
                    cx,
                )
                .into_any_element(),
            ];
        }
        model
            .stopped
            .iter()
            .map(|entry| {
                let session = entry.session_id.clone();
                let issue = issues_by_session.get(session.as_str()).copied();
                let failure = save_failure(&entry.state, issue);
                let (face, words) = self.saving_phase(entry, failure, cx);
                let actions = failure
                    .filter(|failure| *failure == SaveFailure::Manual)
                    .map(|_| {
                        self.retry_button("attention-retry".into(), &session, cx)
                            .into_any_element()
                    })
                    .into_iter()
                    .chain(Some(
                        Button::new("show-other")
                            .label("Show details")
                            .small()
                            .outline()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_details(window, cx);
                                this.other_recordings_anchor.scroll_to(window, cx);
                            }))
                            .into_any_element(),
                    ));
                kit::visor_status(
                    "other-recording-visor",
                    face,
                    Some(words.into()),
                    Some(meeting_title(entry.title.as_deref()).to_owned().into()),
                    actions,
                    cx,
                )
                .id(SharedString::from(format!("saving-controls-{session}")))
                .debug_selector(|| "other-recording-visor".into())
                .into_any_element()
            })
            .collect()
    }

    fn saving_phase(
        &self,
        entry: &StoppedRecording,
        failure: Option<SaveFailure>,
        cx: &App,
    ) -> (kit::Face, String) {
        use StoppedRecordingState::*;
        let locale = crate::i18n::locale(cx);
        let job_running = self.any_job_running(cx);
        let capture_active =
            self.model(cx).recording.is_some() || self.model(cx).missed_updates.is_some();
        if matches!(failure, Some(SaveFailure::LibraryBlocked { .. })) {
            return (
                kit::Face::Attention,
                crate::i18n::t_in(locale, crate::i18n::Key::ActivityBadgeAttention).to_owned(),
            );
        }
        if is_recovery_placeholder(&entry.state) && failure.is_none() {
            return (
                kit::Face::Waiting,
                stopped_summary_in(&entry.state, job_running, capture_active, locale),
            );
        }
        match entry.state {
            Queued { .. } => (
                kit::Face::Waiting,
                stopped_summary_in(&entry.state, job_running, capture_active, locale),
            ),
            Running { fraction } => (
                kit::Face::Working,
                fraction
                    .and_then(crate::ui::format::progress_percent)
                    .map_or_else(
                        || "Transcribing…".into(),
                        |percent| format!("Transcribing · {percent}"),
                    ),
            ),
            Retrying { retry_in_s, .. } => {
                let remaining = retry_countdown_remaining(
                    retry_in_s,
                    self.model(cx).since_state(Instant::now()),
                );
                (
                    kit::Face::Attention,
                    i18n::fmt_in(
                        locale,
                        Key::FeedbackAgentRetryTime,
                        &[("time", &crate::ui::format::seconds_in(locale, remaining))],
                    ),
                )
            }
            Failed { .. } => (
                kit::Face::Failed,
                stopped_summary_in(&entry.state, job_running, capture_active, locale),
            ),
            Discarding { .. } => self.discard_phase(entry, cx),
        }
    }

    fn discard_waiting(&self, session: &str, cx: &App) -> bool {
        let row_id = format!("cleanup-session:{session}");
        self.state
            .read(cx)
            .activity()
            .read(cx)
            .is_pending_removal(&row_id)
    }

    fn discard_phase(&self, entry: &StoppedRecording, cx: &App) -> (kit::Face, String) {
        if entry.state.discard_inspection_error().is_some() {
            (kit::Face::Attention, DISCARD_CLEANUP_ATTENTION.into())
        } else if self.discard_waiting(&entry.session_id, cx) {
            (kit::Face::Waiting, DISCARD_WAITING.into())
        } else {
            let locale = crate::i18n::locale(cx);
            let job_running = self.any_job_running(cx);
            let capture_active =
                self.model(cx).recording.is_some() || self.model(cx).missed_updates.is_some();
            (
                kit::Face::Working,
                stopped_summary_in(&entry.state, job_running, capture_active, locale),
            )
        }
    }

    pub(super) fn capture_exclusion_section(&self, cx: &Context<Self>) -> impl IntoElement {
        let mut section = div().flex().flex_col().gap_1();
        if let Some(excluded) = self.exclusion_applied {
            section = section
                .child(kit::focus_target(Switch::new("hide-from-sharing")
                    .label("Hide this window from screen sharing")
                    .checked(excluded)
                    .disabled(self.exclusion_pending)
                    .on_change(cx.listener(|this, checked, window, cx| this.change_capture_exclusion(*checked, window, cx)))))
                .child(text_line("capture-exclusion-caption", Role::Label,
                    "When on, this window is hidden in supported screen shares and screenshots.")
                    .text_role(TextRole::Caption).text_color(cx.theme().muted_foreground));
        } else {
            section = section.child(
                text_line(
                    "capture-exclusion",
                    Role::Status,
                    "This system can’t hide windows from screen sharing.",
                )
                .debug_selector(|| "capture-exclusion".into())
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground),
            );
        }
        section.children(self.exclusion_error.clone().map(|error| {
            kit::status_line(
                "capture-exclusion-error",
                kit::StatusKind::Attention,
                error,
                cx,
            )
        }))
    }

    pub(super) fn compact_button(&self, label: &'static str, cx: &Context<Self>) -> Button {
        Button::new("panel-compact")
            .label(label)
            .small()
            .ghost()
            .track_focus(&self.compact_focus)
            .on_click(cx.listener(|this, _, window, cx| {
                this.change_compact_mode(window, cx);
            }))
    }

    pub(super) fn transcript_menu_layer(&self, window: &Window) -> Option<AnyElement> {
        let (id, popup) = self.transcript_menu.as_ref()?;
        let Some(id) = id else {
            return Some(popup.render());
        };
        let ix = self
            .transcript_rows
            .iter()
            .position(|row| row.key == RowKey::Turn(id.clone()));
        let anchor = ix
            .and_then(|ix| self.transcript.bounds_for_item(ix))
            .map_or_else(|| window.bounds().center(), |bounds| bounds.bottom_left());
        Some(popup.render_at(anchor))
    }

    /// Row `ix` of the transcript list; a row gone since the list was
    /// synchronised renders empty, never as another row.
    pub(super) fn transcript_row(
        &self,
        ix: usize,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let model = self.model(cx);
        let selected = |row: &TranscriptRow| row.selected || row.naming;
        self.transcript_rows
            .get(ix)
            .and_then(|row| match &row.key {
                RowKey::Turn(id) => model
                    .turn(id)
                    .map(|turn| self.live_row(turn, row, window, cx)),
                RowKey::Line(number) => model.line(*number).map(|line| {
                    let row_selected = selected(row);
                    let (time, speaker, badge, text, spoken) = line.presentation();
                    self.transcript_row_frame(
                        ("live-preview-line", *number),
                        row,
                        spoken,
                        window,
                        cx,
                    )
                    .child(Self::transcript_time(time, row_selected, cx))
                    .child(
                        Self::transcript_body()
                            .child(Self::transcript_meta(
                                Some(speaker.to_owned()),
                                badge.map(|label| (kit::BadgeTone::Outline, label)),
                                row_selected,
                                cx,
                            ))
                            .child(
                                div()
                                    .when(badge.is_none(), |el| {
                                        el.text_color(kit::row_metadata_colour(row_selected, cx))
                                    })
                                    .child(text.to_owned()),
                            ),
                    )
                    .into_any_element()
                }),
                RowKey::TrackPause(index) => {
                    let row_selected = selected(row);
                    let pause = model.recording.as_ref()?.health.track_pauses.get(*index)?;
                    let track = track_label(pause_track(pause)?);
                    let start = format_clock(pause.from_s);
                    let from = spoken_position(pause.from_s);
                    let (time, spoken) = match pause.to_s {
                        Some(end) => (
                            format!("{start}–{}", format_clock(end)),
                            format!("{track} paused from {from} to {}", spoken_position(end)),
                        ),
                        None => (start, format!("{track} paused at {from}")),
                    };
                    Some(
                        self.transcript_row_frame(
                            ("live-track-pause", *index),
                            row,
                            spoken,
                            window,
                            cx,
                        )
                        .child(Self::transcript_time(time, row_selected, cx))
                        .child(
                            Self::transcript_body()
                                .text_role(TextRole::Caption)
                                .child(format!("{track} paused")),
                        )
                        .into_any_element(),
                    )
                }
                RowKey::Mark(number) => model
                    .recording
                    .as_ref()?
                    .marks
                    .iter()
                    .find(|mark| mark.number == *number)
                    .map(|mark| {
                        let row_selected = selected(row);
                        let kind = mark.kind.label();
                        let mut label = format!("{kind} at {}", spoken_position(mark.at_s));
                        if !mark.text.is_empty() {
                            label.push_str(": ");
                            label.push_str(&mark.text);
                        }
                        let frame = self.transcript_row_frame(
                            ("live-mark", *number),
                            row,
                            label,
                            window,
                            cx,
                        );
                        frame
                            .child(Self::transcript_time(
                                format_clock(mark.at_s),
                                row_selected,
                                cx,
                            ))
                            .child(
                                Self::transcript_body()
                                    .flex_row()
                                    .items_start()
                                    .text_role(TextRole::Caption)
                                    .child(crate::ui::icons::icon(
                                        if mark.kind
                                            == broscribe_ipc::protocol::RecordingMarkKind::Note
                                        {
                                            IconName::StickyNote
                                        } else {
                                            IconName::Bookmark
                                        },
                                    ))
                                    .child(if mark.text.is_empty() {
                                        kind.to_owned()
                                    } else {
                                        format!("{kind} · {}", mark.text)
                                    }),
                            )
                            .into_any_element()
                    }),
            })
            .unwrap_or_else(|| div().into_any_element())
    }

    pub(in crate::views::panel) fn transcript_row_frame(
        &self,
        id: impl Into<gpui::ElementId>,
        row: &TranscriptRow,
        spoken: String,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let focused = self.transcript_focus.is_focused(window);
        kit::list_row(id, row.selected || row.naming, focused, cx)
            .role(Role::ListItem)
            .aria_label(spoken)
            .when(row.selected && focused, |el| el.aria_active_descendant())
            .items_start()
            .gap(SPACE_2)
            .min_w_0()
            .py(SPACE_1)
            .text_role(TextRole::Reading)
    }

    pub(in crate::views::panel) fn transcript_time(
        time: String,
        selected: bool,
        cx: &App,
    ) -> gpui::Div {
        crate::ui::type_scale::tabular(div())
            .w(gpui::rems(2.75))
            .flex_none()
            .font_family(cx.theme().mono_font_family.clone())
            .text_role(TextRole::Mono)
            .text_color(kit::row_metadata_colour(selected, cx))
            .child(time)
    }

    fn transcript_body() -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .gap(kit::SPACE_HALF)
    }

    pub(in crate::views::panel) fn transcript_meta<T: Into<SharedString>>(
        qualifier: Option<String>,
        badge: Option<(kit::BadgeTone, T)>,
        selected: bool,
        cx: &App,
    ) -> gpui::Div {
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .min_w_0()
            .gap_x(SPACE_2)
            .gap_y(kit::SPACE_HALF)
            .when_some(badge, |el, (tone, text)| {
                el.child(
                    kit::badge(tone, text, cx)
                        .id("live-row-badge")
                        .max_w_full()
                        .debug_selector(|| "live-row-badge".into()),
                )
            })
            .when_some(qualifier, |row, text| {
                row.child(
                    div()
                        .min_w_0()
                        .text_role(TextRole::Caption)
                        .text_color(kit::row_metadata_colour(selected, cx))
                        .child(text),
                )
            })
    }

    pub(super) fn library_journal_rows(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let locale = crate::i18n::locale(cx);
        let issues: Vec<_> = self
            .model(cx)
            .journal_issues
            .iter()
            .filter_map(|issue| {
                journal_library_issue(&issue.code)?;
                let unknown = issue.code == JOURNAL_LIBRARY_UNKNOWN;
                Some((
                    issue.session_id.clone(),
                    unknown,
                    library_blocked_text_in(unknown, locale),
                ))
            })
            .collect();
        issues
            .into_iter()
            .map(|(session, unknown, words)| {
                let mut row = kit::stack().child(kit::status_line(
                    SharedString::from(format!("journal-issue-{session}")),
                    kit::StatusKind::Attention,
                    format!("Recording {session}. {words}"),
                    cx,
                ));
                if unknown {
                    let enabled = self.can_resolve_journal_issue(&session, cx);
                    let library_revision = self.library_link_revision(cx);
                    let actions = [
                        (JournalResolution::Adopt, "save", "Save in this library"),
                        (JournalResolution::Discard, "discard", "Discard recording"),
                    ]
                    .map(|(resolution, id, label)| {
                        let session = session.clone();
                        let id = SharedString::from(format!("legacy-journal-{id}-{session}"));
                        let opener = window
                            .use_keyed_state(id.clone(), cx, |_, cx| cx.focus_handle())
                            .read(cx)
                            .clone();
                        let focus = opener.clone();
                        Button::new(id)
                            .label(label)
                            .small()
                            .when(resolution == JournalResolution::Discard, |button| {
                                button.danger().outline()
                            })
                            .track_focus(&opener)
                            .map(|button| kit::disable_action(button, !enabled, cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.present_journal_resolution(
                                    session.clone(),
                                    library_revision,
                                    resolution,
                                    focus.clone(),
                                    window,
                                    cx,
                                );
                            }))
                    });
                    row = row
                        .child(div().flex().flex_wrap().gap_2().children(actions))
                        .children(self.status_for(Control::ResolveJournal, &session, cx));
                }
                row.into_any_element()
            })
            .collect()
    }

    pub(super) fn live_row_menu(
        menu: kit::MenuItems,
        actions: &[LiveRowAction],
        shown: &ShownTurn,
        library_revision: Option<u64>,
        panel: &WeakEntity<Self>,
        busy: bool,
    ) -> kit::MenuItems {
        actions.iter().fold(menu, |menu, item| {
            let panel = panel.clone();
            let shown = shown.clone();
            let action = item.action;
            menu.item(
                kit::MenuItem::new(item.label)
                    .disabled(busy)
                    .on_click(move |window, cx| {
                        let _ = panel.update(cx, |this, cx| {
                            this.run_shown_live_action(&shown, library_revision, action, window, cx)
                        });
                    }),
            )
        })
    }

    /// One live speaker turn of the transcript list.
    pub(super) fn live_row(
        &self,
        turn: &LiveTurn,
        state: &TranscriptRow,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let id = &turn.turn_id;
        let selector = format!("live-turn-{id}");
        let shown = ShownTurn::of(turn);
        let library_revision = self.library_link_revision(cx);
        let panel = cx.weak_entity();
        let busy =
            self.live_pending() || self.live_naming.is_some() || !self.daemon.read(cx).connected;
        let actions = self.live_row_actions(turn);
        let badge = if state.naming {
            (kit::BadgeTone::Neutral, "Naming…".into())
        } else {
            let tone = match turn.status {
                LiveTurnStatus::Named => kit::BadgeTone::Strong,
                LiveTurnStatus::Suggested => kit::BadgeTone::Suggested,
                LiveTurnStatus::Voice => kit::BadgeTone::Outline,
                // Undecided lines are warning-soft with the attention mark.
                LiveTurnStatus::Unresolved => kit::BadgeTone::Attention,
                LiveTurnStatus::Preview => kit::BadgeTone::Outline,
            };
            (tone, turn_badge(turn))
        };
        let row_selected = state.selected || state.naming;
        let head = Self::transcript_meta(
            Some(turn_qualifier(turn).unwrap_or_else(|| track_label(turn.track).to_owned())),
            Some(badge),
            row_selected,
            cx,
        )
        .when(!actions.is_empty(), |row| {
            row.child(
                div()
                    .id(SharedString::from(format!(
                        "live-actions-{}-{}",
                        shown.element_version(),
                        library_revision.unwrap_or_default()
                    )))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(SPACE_1)
                    .ml_auto()
                    .max_w_full()
                    .when(state.naming, |el| el.invisible())
                    .children(actions.iter().map(|item| {
                        let shown = shown.clone();
                        let action = item.action;
                        let button =
                            Button::new(SharedString::from(format!("live-{}-{id}", item.id)))
                                .label(item.label)
                                .accessibility_label(format!(
                                    "{} {}",
                                    item.label,
                                    format_clock(turn.start_s)
                                ))
                                .tooltip(item.description.clone())
                                .small()
                                .when(action == LiveAction::Confirm, |button| button.secondary())
                                .when(action != LiveAction::Confirm, |button| {
                                    button.link().role(Role::Button)
                                })
                                .tab_stop(false)
                                .disabled(busy)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.run_shown_live_action(
                                        &shown,
                                        library_revision,
                                        action,
                                        window,
                                        cx,
                                    );
                                }));
                        div().flex().items_center().gap_1().child(button).when(
                            state.selected && !busy,
                            |el| {
                                let stroke = gpui::Keystroke::parse(item.shortcut)
                                    .expect("valid live row shortcut");
                                el.child(gpui::component::kbd::Kbd::new(stroke))
                            },
                        )
                    })),
            )
        });
        let row = self
            .transcript_row_frame(
                SharedString::from(selector.clone()),
                state,
                spoken_turn_line(turn),
                window,
                cx,
            )
            .debug_selector(|| selector)
            .child(Self::transcript_time(
                format_clock(turn.start_s),
                row_selected,
                cx,
            ))
            .child(
                Self::transcript_body()
                    .child(head)
                    .child(div().child(turn.text.clone()))
                    .children(self.status_line(&ControlKey::live(&turn.session_id, id), cx)),
            );

        if actions.is_empty() {
            row.into_any_element()
        } else {
            row.on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    let items = Self::live_row_menu(
                        kit::MenuItems::new(),
                        &actions,
                        &shown,
                        library_revision,
                        &panel,
                        busy,
                    );
                    this.show_transcript_menu(&shown, Some(event.position), items, window, cx);
                    cx.stop_propagation();
                }),
            )
            .into_any_element()
        }
    }

    pub(super) fn docked_line_picker(
        &self,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let naming = self.live_naming.as_ref()?;
        let title = format!(
            "Name the speaker at {} ({})",
            format_clock(naming.shown.start_s),
            track_label(naming.shown.track)
        );
        let suggestion = self
            .model(cx)
            .turn(&naming.shown.turn_id)
            .filter(|turn| turn.status == LiveTurnStatus::Suggested)
            .and_then(|turn| turn.suggestion.as_ref())
            .map(|suggestion| suggestion.person.name.clone());
        let shown = naming.shown.clone();
        let library_revision = naming.library_revision;
        let picker = naming.picker.entity_id();
        let body = kit::stack()
            .id(SharedString::from(format!("live-naming-actions-{picker}")))
            .child(crate::ui::subheading("live-naming-title", title.clone()))
            .child(crate::ui::naming_popover::scope_note(
                "live-line-scope",
                crate::ui::naming_popover::LIVE_SCOPE,
            ))
            .children(suggestion.map(|name| {
                Button::new("live-naming-accept")
                    .label(format!("Accept {name}"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let Some(naming) = this
                            .live_naming
                            .as_ref()
                            .filter(|naming| naming.picker.entity_id() == picker)
                        else {
                            return;
                        };
                        if !this.library_link_is_current(library_revision, cx) {
                            return;
                        }
                        naming
                            .popover
                            .dismiss_to(&this.transcript_focus, window, cx);
                        this.run_shown_live_action(
                            &shown,
                            library_revision,
                            LiveAction::Confirm,
                            window,
                            cx,
                        );
                    }))
            }))
            .child(naming.picker.clone());
        Some(
            // The dock only anchors the naming popover, whose panel holds
            // the controls; it never scrolls.
            div()
                .id("live-naming-dock")
                .debug_selector(|| "live-naming-dock".into())
                .role(Role::Group)
                .aria_label("Name this transcript line")
                .flex()
                .flex_col()
                .gap_2()
                .flex_none()
                .max_h(gpui::relative(0.45))
                .when(
                    naming.reveal_after_layout.replace(false) && self.naming_followed == Some(true),
                    |el| {
                        let target = RowKey::Turn(naming.shown.turn_id.clone());
                        let panel = cx.weak_entity();
                        el.on_prepaint(move |_, window, cx| {
                            window.defer(cx, move |_, cx| {
                                let _ = panel.update(cx, |this, cx| {
                                    if let Some(index) = this
                                        .transcript_rows
                                        .iter()
                                        .position(|row| row.key == target)
                                    {
                                        this.transcript.scroll_to_reveal_item(index);
                                        cx.notify();
                                    }
                                });
                            });
                        })
                    },
                )
                .child(naming.popover.render(
                    "live-naming",
                    div().size(px(0.)),
                    title,
                    body,
                    window,
                    cx,
                ))
                .into_any_element(),
        )
    }

    pub(super) fn status_line(&self, key: &ControlKey, cx: &Context<Self>) -> Option<AnyElement> {
        let status = &self.controls.get(key)?.status;
        let id = SharedString::from(
            format!(
                // raw-text-allowed: an element id, never shown.
                "status-{:?}-{}-{}",
                key.control,
                key.session.as_deref().unwrap_or(""),
                key.turn.as_deref().unwrap_or("")
            )
            .to_lowercase(),
        );
        let undo_status = match status {
            ControlStatus::Done { text, .. } => Some((kit::StatusKind::Done, text)),
            ControlStatus::Failed(text) => Some((kit::StatusKind::Failed, text)),
            ControlStatus::Pending | ControlStatus::MeetingDeleted { .. } => None,
        };
        if let Some((kind, text)) = undo_status
            && let Some((shown, person)) = &self.live_name_undo
            && key.control == Control::Live
            && key.session.as_deref() == Some(shown.session_id.as_str())
            && key.turn.as_deref() == Some(shown.turn_id.as_str())
            && self
                .model(cx)
                .turn(&shown.turn_id)
                .is_some_and(|turn| ShownTurn::of(turn) == *shown)
        {
            let shown = shown.clone();
            let person = person.clone();
            let library_revision = self.library_link_revision(cx);
            let undo_group_id = SharedString::from(format!(
                "live-undo-{}-{}-{}",
                shown.element_version(),
                person.as_deref().unwrap_or_default(),
                library_revision.unwrap_or_default()
            ));
            let retry = kind == kit::StatusKind::Failed;
            let undo = Button::new("live-naming-undo")
                .label(if retry { "Retry undo" } else { "Undo" })
                .small()
                .outline()
                .disabled(self.live_pending() || !self.daemon.read(cx).connected)
                .tooltip("Undo this line's name")
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.library_link_is_current(library_revision, cx)
                        || this.live_name_undo.as_ref() != Some(&(shown.clone(), person.clone()))
                        || !this
                            .model(cx)
                            .turn(&shown.turn_id)
                            .is_some_and(|turn| ShownTurn::of(turn) == shown)
                    {
                        return;
                    }
                    let action = if person.is_some() {
                        LiveAction::Name
                    } else {
                        LiveAction::Clear
                    };
                    this.submit_live_decision(
                        shown.clone(),
                        action,
                        person.clone(),
                        false,
                        window,
                        cx,
                    );
                }));
            return Some(
                div()
                    .id(undo_group_id)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .child(kit::status_line(id, kind, text.clone(), cx))
                    .child(undo)
                    .into_any_element(),
            );
        }
        Some(match status {
            ControlStatus::Pending => kit::status_line(
                id,
                kit::StatusKind::Pending,
                match key.control {
                    Control::Start => "Starting…",
                    Control::Discard => "Discarding…",
                    _ => "Waiting for BroScribe Agent…",
                },
                cx,
            )
            .into_any_element(),
            ControlStatus::Failed(text) => {
                let text = if key.control == Control::Start
                    && let Some(refusal) = &self.start_refusal
                {
                    refusal.words_in(i18n::locale(cx))
                } else {
                    text.clone()
                };
                kit::status_line(id, kit::StatusKind::Failed, text, cx).into_any_element()
            }
            ControlStatus::MeetingDeleted {
                text,
                details,
                folder,
            } => kit::stack()
                .child(kit::status_line(
                    id,
                    kit::StatusKind::Done,
                    text.clone(),
                    cx,
                ))
                .when_some(folder.clone(), |el, folder| {
                    el.child(crate::views::removal_result::show_folder(
                        "panel-deletion-show-folder",
                        folder,
                        cx,
                    ))
                })
                .child(crate::views::removal_result::copy_details(
                    "panel-deletion-copy",
                    details.clone(),
                    cx,
                ))
                .into_any_element(),
            ControlStatus::Done { text, meeting } => kit::stack()
                .child(
                    kit::status_line(id, kit::StatusKind::Done, text.clone(), cx)
                        .text_role(TextRole::Caption),
                )
                .when_some(
                    meeting.clone().filter(|_| self.library_match.is_some()),
                    |el, link| {
                        el.child(self.meeting_actions(
                            &link.meeting_id,
                            None,
                            link.offer_delete,
                            cx,
                        ))
                    },
                )
                .into_any_element(),
        })
    }

    /// The status line of `control` for recording `session`.
    pub(super) fn status_for(
        &self,
        control: Control,
        session: &str,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        self.status_line(&ControlKey::new(control, Some(session)), cx)
    }

    pub(super) fn meeting_actions(
        &self,
        meeting_id: &str,
        title: Option<String>,
        offer_delete: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let open = meeting_id.to_owned();
        let delete = meeting_id.to_owned();
        let revision = Some(self.library_match_revision);
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new(SharedString::from(format!("open-meeting-{meeting_id}")))
                    .label("Open meeting")
                    .accessibility_label(format!(
                        "Open meeting {}",
                        meeting_title(title.as_deref())
                    ))
                    .small()
                    .when(offer_delete, |button| kit::primary(button, false, cx))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this.library_link_is_current(revision, cx) {
                            this.open_meeting(&open, cx);
                        }
                    })),
            )
            .when(offer_delete, |el| {
                el.child(
                    Button::new(SharedString::from(format!("delete-meeting-{meeting_id}")))
                        .label("Delete meeting")
                        .accessibility_label(format!(
                            "Delete meeting {}",
                            meeting_title(title.as_deref())
                        ))
                        .small()
                        .danger()
                        .outline()
                        .map(|button| {
                            crate::ui::kit::disable_with_reason(
                                button,
                                self.delete.is_some(),
                                "Another meeting deletion is already open.",
                                cx,
                            )
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if this.library_link_is_current(revision, cx) {
                                this.open_delete(&delete, title.clone(), window, cx);
                            }
                        })),
                )
            })
    }

    pub(super) fn more_actions(
        &self,
        recording: &RecordingState,
        busy: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let shown = recording.session_id.clone();
        let connected = self.daemon.read(cx).connected;
        let track = self.more_bounds.clone();
        div()
            .id("recording-more")
            .flex()
            .items_center()
            .flex_none()
            .child(
                Button::new("recording-more-button")
                    .label("More")
                    .accessibility_label("More recording actions")
                    .icon(IconName::Ellipsis)
                    .small()
                    .ghost()
                    .flex_none()
                    .disabled(busy)
                    .selected(self.more_menu.is_some())
                    .aria_expanded(self.more_menu.is_some())
                    .map(|button| disconnected_button(button, connected, cx))
                    .track_focus(&self.more_focus)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if this.more_menu.is_some() {
                            this.close_more_menu(window, cx);
                        } else {
                            this.open_more_menu(shown.clone(), busy, window, cx);
                        }
                        cx.stop_propagation();
                    })),
            )
            .on_prepaint(move |bounds, _, _| track.set(bounds))
            .children(self.more_menu.as_ref().map(|menu| menu.render()))
    }

    fn close_more_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = self.more_menu.take() {
            menu.restore_focus(window, cx);
            cx.notify();
        }
    }

    /// The recording's More menu: its view, Rename, Process now and
    /// Discard.
    fn open_more_menu(
        &mut self,
        shown: String,
        busy: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let panel = cx.weak_entity();
        let discard_unavailable =
            self.pending(Control::Discard, Some(&shown)) || self.discard_confirm.is_some();
        const WAITING: &str = "Waiting for BroScribe Agent to answer this action.";
        let command = |run: fn(&mut Self, &str, &mut Window, &mut Context<Self>)| {
            let panel = panel.clone();
            let shown = shown.clone();
            move |window: &mut Window, cx: &mut App| {
                let _ = panel.update(cx, |this, cx| {
                    if this.model(cx).active_session() == Some(shown.as_str()) {
                        run(this, &shown, window, cx);
                    }
                });
            }
        };
        let rename_label = crate::i18n::t_in(
            crate::i18n::Locale::EnUs,
            crate::i18n::Key::MenuMeetingRename,
        );
        self.more_menu = Some(
            kit::RowPopup::open_below(
                (self.more_bounds.clone(), gpui::base::Align::End),
                &self.more_focus,
                "More recording actions",
                window,
                cx,
                |menu| {
                    // The design's recording More menu is 19 rem wide.
                    menu.width(gpui::rems(19.))
                        .item(
                            kit::MenuItem::new("Details")
                                .icon(IconName::SlidersHorizontal)
                                .detail("Language, tags, automatic stop and capture")
                                .id("panel-details")
                                .on_click(command(|this, _, window, cx| {
                                    this.show_details(window, cx)
                                })),
                        )
                        .item(
                            kit::MenuItem::new("Compact view")
                                .icon(IconName::Minus)
                                .id("panel-compact")
                                .on_click(command(|this, _, window, cx| {
                                    this.change_compact_mode(window, cx)
                                })),
                        )
                        .item(
                            kit::MenuItem::new(rename_label)
                                .icon(IconName::Pencil)
                                .id("panel-rename")
                                .on_click(command(|this, shown, window, cx| {
                                    this.reveal_title(shown, true, window, cx);
                                })),
                        )
                        .item(
                            kit::MenuItem::new("Process now")
                                .icon(IconName::FileText)
                                .id("panel-process")
                                .detail(if busy {
                                    WAITING
                                } else {
                                    PROCESS_NOW_EXPLANATION
                                })
                                .disabled(busy)
                                .on_click(command(|this, shown, window, cx| {
                                    this.session_action(
                                        shown,
                                        SessionCommand::ProcessNow,
                                        window,
                                        cx,
                                    );
                                    cx.notify();
                                })),
                        )
                        .item(
                            kit::MenuItem::new("About this window")
                                .icon(IconName::Info)
                                .on_click(command(|_, _, window, cx| {
                                    Self::show_window_help(window, cx)
                                })),
                        )
                        .separator()
                        .item(
                            kit::MenuItem::new("Discard")
                                .icon(IconName::Trash)
                                .id("panel-discard")
                                .when(busy, |item| item.detail(WAITING))
                                .disabled(discard_unavailable || busy)
                                .on_click(command(|this, shown, window, cx| {
                                    let opener = this.more_focus.clone();
                                    this.present_discard(shown.to_owned(), opener, window, cx);
                                    cx.notify();
                                })),
                        )
                },
                Self::close_more_menu,
            )
            .protect_anchor(cx),
        );
        cx.notify();
    }

    fn show_window_help(window: &mut Window, cx: &mut App) {
        window.open_dialog(cx, |dialog, window, cx| {
            let host = broscribe_platform_native::NativePlatform::host_platform();
            let locale = crate::i18n::locale(cx);
            let keys = crate::ui::keymap::shortcuts(host)
                .into_iter()
                .filter(|row| row.group == crate::i18n::Key::MenuTopRecording)
                .filter_map(|row| {
                    let key = gpui::component::kbd::Kbd::format(&row.keystroke(cx)?);
                    Some(format!("{} · {key}", crate::i18n::t_in(locale, row.label)))
                })
                .collect::<Vec<_>>()
                .join("\n");
            let body = kit::stack()
                .child(kit::fact_row(
                    "recording-about-window",
                    "When the window opens",
                    "Recording controls appear when a recording starts. You can reopen them from the toolbar or the tray.",
                    cx,
                ))
                .child(kit::fact_row(
                    "recording-about-capture",
                    "What closing does",
                    "BroScribe Agent keeps recording when you close this window. Stop and save ends the recording.",
                    cx,
                ))
                .child(kit::fact_row(
                    "recording-about-preview",
                    "What the live transcript reads",
                    "The live transcript is a preview. BroScribe makes the full transcript after you stop and save.",
                    cx,
                ))
                .child(kit::fact_row("recording-about-keys", "Recording commands", keys, cx))
                .child(kit::fact_row(
                    "recording-about-transcript-keys",
                    "When the live transcript has focus",
                    concat!(
                        "Up / Down · Select a row\n",
                        "Home · Go to the first row\n",
                        "End · Jump to latest and resume following\n",
                        "Page Up / Page Down · Scroll a page\n",
                        "Enter · Accept a suggestion or choose a name\n",
                        "N · Choose a name for the selected line\n",
                        "Delete / Backspace · Clear the name on the selected line\n",
                        "Shift+F10 / Menu · Open the selected line’s menu",
                    ),
                    cx,
                ))
                .child(kit::fact_row(
                    "recording-about-dock-keys",
                    "When the transcript or Speaking now has focus",
                    "1–4 · Name the Speaking now line with the matching person\nEnter in Speaking now · Accept its current suggestion",
                    cx,
                ));
            dialog
                .close_button(false)
                .title(kit::dialog_title_with_close(kit::dialog_heading(
                    "recording-about-title",
                    "About this window",
                )))
                .width(window.rem_size() * 28.)
                .bg(cx.theme().popover)
                .scroll_text_body(
                    "recording-about-body",
                    "Recording controls help",
                    Some(gpui::rems(11.)),
                    body,
                )
                .footer(div().flex().justify_end().child(
                    Button::new("recording-about-close")
                        .label(crate::i18n::t_in(locale, crate::i18n::Key::CommonClose))
                        .outline()
                        .on_click(|_, window, cx| window.close_dialog(cx)),
                ))
        });
    }

    pub(super) fn participant_section(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let model = self.model(cx);
        let session = recording.session_id.as_str();
        let attendance = self.attendance_target(session, cx);
        let matched = attendance.library_revision.is_some();
        let muted = cx.theme().muted_foreground;
        let roster_busy = self.pending(Control::Roster, Some(session));
        let row = |id: SharedString, name: String, caption: Stateful<gpui::Div>, action: Button| {
            div()
                .id(id)
                .role(Role::ListItem)
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w(gpui::rems(7.))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(text_line("participant-name", Role::Label, name))
                        .child(caption),
                )
                .child(kit::focus_target(action))
        };
        let unconfirmed = |id: SharedString,
                           person_id: Option<String>,
                           member: Option<broscribe_readers::RosterMember>,
                           name: String,
                           caption| {
            let query = name.clone();
            let target = attendance.clone();
            let confirm = Button::new(format!("confirm-{id}"))
                .label("Confirm…")
                .accessibility_label(format!("Confirm… {name} as a participant"))
                .tooltip(format!("Confirm {name} as a participant"))
                .small()
                .outline()
                .disabled(!matched)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if !this.attendance_is_current(&target, cx) {
                        return;
                    }
                    let model = this.model(cx);
                    let still_listed = if let Some(member) = &member {
                        model
                            .recording
                            .as_ref()
                            .is_some_and(|recording| recording.observed_roster.contains(member))
                            && !observed_confirmed(member, &this.confirmed)
                    } else {
                        person_id.as_ref().is_some_and(|id| {
                            model.people.get(id) == Some(&query) && !this.confirmed.contains_key(id)
                        })
                    };
                    if still_listed {
                        this.open_roster(&target, person_id.clone(), &query, window, cx);
                    }
                }));
            row(
                id,
                name,
                text_line("participant-state", Role::Label, caption)
                    .text_role(TextRole::Caption)
                    .text_color(muted),
                confirm,
            )
        };
        let people = div()
            .id("panel-people")
            .role(Role::List)
            .aria_label("Recording participants")
            .flex()
            .flex_col()
            .gap_2()
            .children(
                recording
                    .observed_roster
                    .iter()
                    .enumerate()
                    .filter(|(_, member)| !observed_confirmed(member, &self.confirmed))
                    .map(|(ix, member)| {
                        unconfirmed(
                            format!("observed-person-{ix}").into(),
                            None,
                            Some(member.clone()),
                            member.name.clone(),
                            "seen in the call · not confirmed",
                        )
                    }),
            )
            .children(
                model
                    .people
                    .iter()
                    .filter(|(id, _)| !self.confirmed.contains_key(*id))
                    .map(|(id, name)| {
                        unconfirmed(
                            format!("person-{id}").into(),
                            Some(id.clone()),
                            None,
                            name.clone(),
                            "named live · not confirmed",
                        )
                    }),
            )
            .children(
                self.confirmed
                    .iter()
                    .enumerate()
                    .map(|(index, (id, person))| {
                        let person_id = id.clone();
                        let target = attendance.clone();
                        let remove = Button::new(SharedString::from(format!("remove-{id}")))
                            .label("Remove")
                            .accessibility_label(format!(
                                "Remove {} from participants",
                                person.name
                            ))
                            .small()
                            .ghost()
                            .map(|button| {
                                kit::disable_with_reason(
                                    button,
                                    roster_busy || !matched,
                                    if matched {
                                        "Waiting for BroScribe Agent to confirm attendance."
                                    } else {
                                        LIVE_LIBRARY_UNAVAILABLE
                                    },
                                    cx,
                                )
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_participant(&target, &person_id, window, cx)
                            }));
                        row(
                            format!("panel-person-{index}").into(),
                            person.name.clone(),
                            kit::status_line(
                                "participant-attended",
                                kit::StatusKind::Done,
                                "attended",
                                cx,
                            ),
                            remove,
                        )
                    }),
            );

        div()
            .id(SharedString::from(format!(
                "participants-{session}-{}",
                attendance.library_revision.unwrap_or_default()
            )))
            .flex()
            .flex_col()
            .gap_2()
            .child(crate::ui::subheading(
                "panel-people-heading",
                "Participants",
            ))
            .child(
                text_line(
                    "panel-attendance-note",
                    Role::Label,
                    "Who attended. Confirming someone doesn’t teach BroScribe their voice.",
                )
                .text_role(TextRole::Caption)
                .text_color(muted),
            )
            .when(!matched, |el| {
                el.child(
                    text_line("roster-library", Role::Label, LIVE_LIBRARY_UNAVAILABLE)
                        .text_role(TextRole::Caption)
                        .text_color(muted),
                )
            })
            .child(people)
            .children(self.status_for(Control::Roster, session, cx))
            .child(kit::focus_target(
                Button::new("show-participant-picker")
                    .label("Add participant…")
                    .small()
                    .ghost()
                    .self_start()
                    .track_focus(&self.roster_focus)
                    .disabled(!matched)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.attendance_is_current(&attendance, cx) {
                            return;
                        }
                        if let Some((picker, _)) = this.picker.as_ref().filter(|_| this.roster_open)
                        {
                            picker.update(cx, |picker, cx| picker.focus_search(window, cx));
                        } else {
                            this.open_roster(&attendance, None, "", window, cx);
                        }
                    })),
            ))
            .when_some(
                self.picker.as_ref().filter(|_| self.roster_open && matched),
                |el, (picker, _)| {
                    el.child(crate::ui::subheading(
                        "add-participant-title",
                        "Add a participant",
                    ))
                    .child(picker.clone())
                },
            )
            .children(self.status_for(Control::Participant, session, cx))
    }

    pub(super) fn auto_stop_section(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let connected = self.daemon.read(cx).connected;
        let session = recording.session_id.as_str();
        let status = recording.auto_stop.as_ref();
        let busy = self.pending(Control::AutoStop, Some(session));
        let generation = status.map(|status| status.generation);
        let mut section = div()
            .id(SharedString::from(format!(
                "auto-stop-{session}-{}",
                generation.unwrap_or_default()
            )))
            .debug_selector(|| "auto-stop".into())
            .role(Role::Group)
            .aria_label("Automatic stop")
            .flex()
            .flex_col()
            .gap_1()
            .text_role(TextRole::Caption)
            .children(
                reader_notice(
                    recording.reader.as_ref(),
                    recording.reader_health.as_ref(),
                    status
                        .and_then(|status| status.app.as_ref())
                        .map(|app| app.app_name.as_str()),
                )
                .map(|text| {
                    text_line("meeting-reader", Role::Status, text)
                        .text_color(theme.muted_foreground)
                }),
            );
        if let Some(status) = status
            && let Some(app) = &status.app
        {
            let enabled = status.enabled;
            let shown = (session.to_owned(), status.clone());
            section = section.child(kit::focus_target(
                Switch::new("auto-stop-switch")
                    .label(format!("Save when the {} call ends", app.app_name))
                    .checked(enabled)
                    .disabled(busy || !connected)
                    .on_change(cx.listener(move |this, checked, window, cx| {
                        this.set_auto_stop(&shown, *checked, None, window, cx);
                    })),
            ));
        }
        section = section.child(text_line(
            "auto-stop-summary",
            if status.is_some_and(|status| status.app.is_some()) {
                Role::Label
            } else {
                Role::Status
            },
            auto_stop_summary(status),
        ));
        if let Some(status) = status {
            let mut actions = div().flex().flex_wrap().gap_2();
            // Linking is always explicit: one button per fresh detected call.
            if status.pending.is_none() {
                let bound = status.app.as_ref().map(|a| a.app_id.as_str());
                for candidate in status
                    .candidates
                    .iter()
                    .filter(|c| Some(c.app_id.as_str()) != bound)
                {
                    let app_id = candidate.app_id.clone();
                    let shown = (session.to_owned(), status.clone());
                    let label = if bound.is_some() {
                        format!("Stop when the {} call ends instead", candidate.app_name)
                    } else {
                        format!("Stop when the {} call ends", candidate.app_name)
                    };
                    actions = actions.child(kit::focus_target(
                        Button::new(SharedString::from(format!("auto-stop-link-{app_id}")))
                            .label(label)
                            .map(|button| {
                                crate::ui::kit::disable_with_reason(
                                    button,
                                    busy,
                                    "Waiting for BroScribe Agent to answer this action.",
                                    cx,
                                )
                            })
                            .map(|button| disconnected_button(button, connected, cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_auto_stop(&shown, true, Some(app_id.clone()), window, cx)
                            })),
                    ));
                }
            }
            section = section.child(actions);
        }
        section.children(self.status_for(Control::AutoStop, session, cx))
    }

    pub(super) fn auto_stop_attention(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let status = recording.auto_stop.as_ref()?;
        let pending = status.pending.as_ref()?;
        let shown = (recording.session_id.clone(), status.clone());
        Some(
            div()
                .id(SharedString::from(format!(
                    "auto-stop-grace-{}-{}-{}",
                    recording.session_id,
                    recording.status == RecordingStatus::Paused,
                    status.generation
                )))
                .child(
                    kit::stack()
                        .child(kit::status_line_role(
                            "auto-stop-pending",
                            kit::StatusKind::Attention,
                            Role::Alert,
                            format!(
                                "{}. Saving automatically unless you keep recording.",
                                auto_stop_reason(pending.reason, status.app.as_ref())
                            ),
                            cx,
                        ))
                        .child(kit::focus_target(
                            Button::new("auto-stop-keep")
                                .label("Keep recording")
                                .tooltip("Turn off automatic stop for this recording")
                                .map(|button| {
                                    kit::primary(
                                        button,
                                        self.pending(
                                            Control::AutoStop,
                                            Some(&recording.session_id),
                                        ),
                                        cx,
                                    )
                                })
                                .track_focus(&self.urgent_control)
                                .small()
                                .self_start()
                                .disabled(
                                    self.pending(Control::AutoStop, Some(&recording.session_id)),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.set_auto_stop(&shown, false, None, window, cx)
                                })),
                        ))
                        .children(self.status_for(Control::AutoStop, &recording.session_id, cx)),
                )
                .into_any_element(),
        )
    }

    pub(super) fn recording_visor(
        &self,
        recording: &RecordingState,
        cx: &App,
    ) -> Stateful<gpui::Div> {
        let model = self.model(cx);
        let now = Instant::now();
        let elapsed = model.elapsed_s(now);
        let paused = recording.status == RecordingStatus::Paused;
        let state = if paused { "Paused" } else { "Recording" };
        let title = meeting_title(
            self.titles
                .get(&recording.session_id)
                .and_then(|editor| editor.seen.as_deref())
                .or(recording.title.as_deref()),
        );
        if !self.daemon.read(cx).connected {
            return visor(
                kit::Face::Failed,
                "Not connected",
                false,
                None,
                Some(format!(
                    "Last known: {} · {}",
                    state.to_lowercase(),
                    format_clock(elapsed)
                )),
                cx,
            );
        }
        if let Some(auto_stop) = &recording.auto_stop
            && let Some(pending) = &auto_stop.pending
        {
            let remaining = auto_stop_remaining(pending.remaining_s, model.since_state(now));
            return visor(
                kit::Face::Recording,
                "Recording",
                false,
                Some((
                    "·",
                    timer_line(
                        "auto-stop-countdown",
                        "Saving in",
                        spoken_seconds(remaining),
                        format!("Saving in {}", crate::ui::format::seconds(remaining)),
                    )
                    .into_any_element(),
                )),
                Some(title.to_owned()),
                cx,
            );
        }
        let context = if paused {
            "Nothing is recorded until you resume"
        } else {
            let capturing =
                |track| model.track_capture(recording, track).state == TrackCaptureState::Capturing;
            match (capturing(Track::Mic), capturing(Track::System)) {
                (true, true) => "Me and Others are being recorded",
                (true, false) => "Me is being recorded · Others has a problem",
                (false, true) => "Others is being recorded · Me has a problem",
                (false, false) => "Me and Others have a problem",
            }
        };
        visor(
            if paused {
                kit::Face::Paused
            } else {
                kit::Face::Recording
            },
            state,
            true,
            Some((
                "·",
                timer_line(
                    "visor-elapsed",
                    "Elapsed time",
                    spoken_position(elapsed),
                    format_clock(elapsed),
                )
                .debug_selector(|| "visor-elapsed".into())
                .into_any_element(),
            )),
            Some(context.to_owned()),
            cx,
        )
    }

    fn idle_selection<'a>(
        &self,
        model: &'a PanelModel,
    ) -> (Option<&'a SavedRecording>, Option<&'a StoppedRecording>) {
        let target = self
            .notice_target
            .as_deref()
            .and_then(|id| model.stopped_session(id));
        let last = self.last_shown_session.as_deref();
        let last_stopped = last.and_then(|session| model.stopped_session(session));
        let last_saved =
            last.and_then(|session| model.saved.iter().find(|entry| entry.session_id == session));
        let stopped = target
            .or(last_stopped)
            .or_else(|| model.stopped.iter().max_by_key(|entry| entry.stopped_at));
        let saved = last_saved.or_else(|| model.saved.iter().max_by_key(|entry| entry.saved_at));
        let show_saved = saved.filter(|saved| {
            target.is_none()
                && (last_saved.is_some()
                    || (last_stopped.is_none()
                        && stopped.is_none_or(|stopped| stopped.stopped_at <= saved.saved_at)))
        });
        (show_saved, stopped)
    }

    pub(super) fn compact_active_visor(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let model = self.model(cx);
        let now = Instant::now();
        let elapsed = model.elapsed_s(now);
        let connected = self.daemon.read(cx).connected;
        let paused = recording.status == RecordingStatus::Paused;
        let colours = crate::ui::brand::brand(cx);
        let pending_stop = recording
            .auto_stop
            .as_ref()
            .filter(|status| status.pending.is_some() && connected);
        let face = if !connected {
            kit::Face::Failed
        } else if paused && pending_stop.is_none() {
            kit::Face::Paused
        } else {
            kit::Face::Recording
        };
        let pill = pill_shell(cx)
            .id("recording-visor")
            .debug_selector(|| "recording-visor".into())
            .role(Role::Group)
            .aria_label(if !connected {
                SharedString::from(format!(
                    "Recording state · Not connected · Last known: {} · {}",
                    if paused { "paused" } else { "recording" },
                    format_clock(elapsed)
                ))
            } else if paused {
                SharedString::from(format!(
                    "Recording state · Paused · {}",
                    format_clock(elapsed)
                ))
            } else {
                SharedString::from(format!(
                    "Recording state · Recording · {}",
                    format_clock(elapsed)
                ))
            })
            .child(kit::compact_visor_face(face, cx));

        // Grace swaps the meters for the countdown and adds Keep recording before the
        // usual controls, which stay available.
        let mut grace_center = None;
        let mut keep = None;
        if let Some(auto_stop) = pending_stop
            && let Some(pending) = &auto_stop.pending
        {
            let remaining = auto_stop_remaining(pending.remaining_s, model.since_state(now));
            let shown = (recording.session_id.clone(), auto_stop.clone());
            let busy = self.pending(Control::AutoStop, Some(&recording.session_id));
            let grace = SharedString::from(format!(
                "auto-stop-grace-{}-{}-{}",
                recording.session_id,
                recording.status == RecordingStatus::Paused,
                auto_stop.generation
            ));
            let keep_button = kit::design_button(
                "auto-stop-keep",
                "Keep recording",
                kit::ActionStyle {
                    variant: visor_button_variant(true),
                    size: kit::ActionSize::Small,
                    disabled_reason: busy
                        .then(|| "Waiting for BroScribe Agent to answer this action.".into()),
                    ..Default::default()
                },
                cx,
                move |this, window, cx| this.set_auto_stop(&shown, false, None, window, cx),
            )
            .when(!busy, |button| {
                button.tooltip("Turn off automatic stop for this recording")
            })
            .track_focus(&self.urgent_control);
            keep = Some(
                div()
                    .id(grace)
                    .flex_none()
                    .child(kit::focus_target(keep_button)),
            );
            grace_center = Some(
                div()
                    .flex_basis(gpui::rems(8.))
                    .flex_grow(1.)
                    .min_w_0()
                    .max_w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(SPACE_2)
                    .text_color(colours.visor_recording)
                    .child(
                        // Keep a constant accessible alert for the grace reason without
                        // duplicating the expanded attention box or repeating every second.
                        div()
                            .id("auto-stop-pending")
                            .absolute()
                            .size_0()
                            .overflow_hidden()
                            .spoken(
                                Role::Alert,
                                format!(
                                    "{}. Saving automatically unless you keep recording.",
                                    auto_stop_reason(pending.reason, auto_stop.app.as_ref())
                                ),
                            ),
                    )
                    .child(
                        timer_line(
                            "auto-stop-countdown",
                            "Saving in",
                            spoken_seconds(remaining),
                            format!("Saving in {}", crate::ui::format::seconds(remaining)),
                        )
                        .text_role(TextRole::Visor),
                    ),
            );
        }

        let center = if let Some(center) = grace_center {
            center
        } else if !connected {
            div()
                .flex_basis(gpui::rems(8.))
                .flex_grow(1.)
                .min_w_0()
                .max_w_full()
                .flex()
                .items_center()
                .child(
                    text_line("visor-state", Role::Status, "Not connected")
                        .text_role(TextRole::Visor)
                        .truncate()
                        .debug_selector(|| "visor-state".into()),
                )
        } else if paused {
            div()
                .flex_basis(gpui::rems(8.))
                .flex_grow(1.)
                .min_w_0()
                .max_w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(SPACE_2)
                .child(
                    text_line("visor-state", Role::Status, "Paused")
                        .text_role(TextRole::Visor)
                        .debug_selector(|| "visor-state".into()),
                )
                .child(
                    crate::ui::type_scale::tabular(timer_line(
                        "visor-elapsed",
                        "Elapsed time",
                        spoken_position(elapsed),
                        format_clock(elapsed),
                    ))
                    .ml_auto()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_role(TextRole::Mono)
                    .text_color(colours.visor_accent)
                    .debug_selector(|| "visor-elapsed".into()),
                )
        } else {
            div()
                .flex_basis(gpui::rems(8.))
                .flex_grow(1.)
                .min_w_0()
                .max_w_full()
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(SPACE_2)
                .child(
                    div()
                        .id("visor-state")
                        .absolute()
                        .size_0()
                        .overflow_hidden()
                        .spoken(Role::Status, "Recording"),
                )
                .child(self.compact_meters.clone())
                .child(
                    crate::ui::type_scale::tabular(timer_line(
                        "visor-elapsed",
                        "Elapsed time",
                        spoken_position(elapsed),
                        format_clock(elapsed),
                    ))
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_role(TextRole::Mono)
                    .text_color(colours.visor_accent)
                    .debug_selector(|| "visor-elapsed".into()),
                )
        };

        let session = &recording.session_id;
        let busy = self.pending(Control::Session, Some(session));
        let control_disabled = if !connected {
            Some(DISCONNECTED_CONTROL)
        } else if busy {
            Some("Waiting for BroScribe Agent to answer the recording control.")
        } else {
            None
        };
        let note_disabled = if !connected {
            Some(DISCONNECTED_CONTROL)
        } else if self.pending(Control::Note, Some(session)) {
            Some("Saving bookmark…")
        } else {
            None
        };
        let bookmark_session = session.clone();
        let pause_session = session.clone();
        let stop_session = session.clone();
        let (pause_icon, pause_label, pause_action) = if paused {
            (crate::ui::icons::PLAY, "Resume", SessionCommand::Resume)
        } else {
            (crate::ui::icons::PAUSE, "Pause", SessionCommand::Pause)
        };
        let controls = div()
            .id(SharedString::from(format!(
                "panel-controls-{session}-{paused}"
            )))
            .debug_selector(|| "panel-controls".into())
            .flex()
            .flex_wrap()
            .flex_none()
            .max_w_full()
            .items_center()
            .gap(SPACE_1)
            .children(keep)
            .child(kit::focus_target(self.compact_icon_button(
                CompactIconButton {
                    id: "panel-bookmark",
                    icon: IconName::Bookmark,
                    label: "Bookmark",
                    tooltip: "Mark this moment.",
                    action: Some(&crate::menu::AddBookmark),
                    tint: None,
                    ghost: false,
                    disabled_reason: note_disabled,
                    focus: None,
                },
                cx,
                move |this, window, cx| this.bookmark_for(&bookmark_session, true, window, cx),
            )))
            .child(kit::focus_target(self.compact_icon_button(
                CompactIconButton {
                    id: "panel-pause",
                    icon: pause_icon,
                    label: pause_label,
                    tooltip: pause_label,
                    action: Some(&crate::menu::PauseOrResumeRecording),
                    tint: None,
                    ghost: false,
                    disabled_reason: control_disabled,
                    focus: connected.then_some(&self.first_control),
                },
                cx,
                move |this, window, cx| {
                    if this.model(cx).active_session() == Some(&pause_session) {
                        this.session_action(&pause_session, pause_action, window, cx);
                    }
                },
            )))
            .child(kit::focus_target(self.compact_icon_button(
                CompactIconButton {
                    id: "panel-stop",
                    icon: crate::ui::icons::STOP,
                    label: "Stop and save",
                    tooltip: "Stop and save",
                    action: None,
                    tint: Some(colours.visor_recording),
                    ghost: false,
                    disabled_reason: control_disabled,
                    focus: None,
                },
                cx,
                move |this, window, cx| {
                    if this.model(cx).active_session() == Some(&stop_session) {
                        this.watching_stop = Some(stop_session.clone());
                        this.session_action(&stop_session, SessionCommand::Stop, window, cx);
                    }
                },
            )))
            .child(kit::focus_target(self.compact_expand_button(cx)));

        pill.child(center).child(controls)
    }

    pub(super) fn compact_idle_visor(
        &self,
        connected: bool,
        agent_connecting: bool,
        start_pending: bool,
        update_waiting: bool,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let colours = crate::ui::brand::brand(cx);
        let model = self.model(cx);
        let (saved, stopped) = self.idle_selection(model);
        // A changing value (progress, retry countdown) stays out of the live status.
        let mut value: Option<AnyElement> = None;
        let (face, words, busy, action): (kit::Face, String, bool, Option<AnyElement>) =
            if !connected {
                let face = if agent_connecting {
                    kit::Face::Waiting
                } else {
                    kit::Face::Failed
                };
                let words = if agent_connecting {
                    "Connecting…".into()
                } else {
                    "Not connected".into()
                };
                (face, words, agent_connecting, None)
            } else if let Some(saved) = saved {
                let target = saved.meeting_id.clone();
                let revision = self.library_match_revision;
                let action = self.library_match.as_ref().map(|_| {
                    let button = kit::design_button(
                        "visor-open",
                        "Open",
                        kit::ActionStyle {
                            variant: visor_button_variant(true),
                            size: kit::ActionSize::Small,
                            ..Default::default()
                        },
                        cx,
                        move |this, _, cx| {
                            if this.library_link_is_current(Some(revision), cx) {
                                this.open_meeting(&target, cx);
                            }
                        },
                    )
                    .accessibility_label(format!(
                        "Open meeting {}",
                        meeting_title(saved.title.as_deref())
                    ));
                    div()
                        .id(SharedString::from(format!(
                            "saved-controls-{}-{}-{revision}",
                            saved.session_id, saved.meeting_id
                        )))
                        .flex_none()
                        .child(kit::focus_target(button))
                        .into_any_element()
                });
                if action.is_none() {
                    // Open is hidden; say why, as the expanded visor does.
                    value = Some(
                        text_line(
                            "visor-library-unavailable",
                            Role::Label,
                            "Meeting unavailable in this library",
                        )
                        .text_role(TextRole::Caption)
                        .min_w_0()
                        .truncate()
                        .into_any_element(),
                    );
                }
                (
                    kit::Face::Saved,
                    saved_words(self.live_reviews(&saved.meeting_id).unwrap_or(0)),
                    false,
                    action,
                )
            } else if let Some(stopped) = stopped {
                use StoppedRecordingState::*;
                let locale = crate::i18n::locale(cx);
                let job_running = self.any_job_running(cx);
                let capture_active = model.recording.is_some() || model.missed_updates.is_some();
                let failure = save_failure(
                    &stopped.state,
                    model
                        .journal_issues
                        .iter()
                        .find(|issue| issue.session_id == stopped.session_id),
                );
                let (face, words, busy) =
                    if matches!(failure, Some(SaveFailure::LibraryBlocked { .. })) {
                        (
                            kit::Face::Attention,
                            crate::i18n::t_in(locale, crate::i18n::Key::ActivityBadgeAttention)
                                .to_owned(),
                            false,
                        )
                    } else if is_recovery_placeholder(&stopped.state) && failure.is_none() {
                        (
                            kit::Face::Waiting,
                            stopped_summary_in(&stopped.state, job_running, capture_active, locale),
                            false,
                        )
                    } else {
                        match &stopped.state {
                            Queued { .. } => (
                                kit::Face::Waiting,
                                stopped_summary_in(
                                    &stopped.state,
                                    job_running,
                                    capture_active,
                                    locale,
                                ),
                                false,
                            ),
                            Running { fraction } => {
                                let percent =
                                    fraction.and_then(crate::ui::format::progress_percent);
                                let words = if percent.is_some() {
                                    "Transcribing"
                                } else {
                                    "Transcribing…"
                                };
                                value = percent.map(|percent| {
                                    text_line("visor-progress", Role::Label, percent)
                                        .text_role(TextRole::Visor)
                                        .flex_none()
                                        .into_any_element()
                                });
                                (kit::Face::Working, words.into(), true)
                            }
                            Retrying { retry_in_s, .. } => {
                                let remaining = retry_countdown_remaining(
                                    *retry_in_s,
                                    model.since_state(Instant::now()),
                                );
                                value = Some(
                                    timer_line(
                                        "visor-retry-countdown",
                                        i18n::t_in(locale, Key::FeedbackAgentRetryIn),
                                        crate::ui::format::spoken_seconds_in(locale, remaining),
                                        crate::ui::format::seconds_in(locale, remaining),
                                    )
                                    .text_role(TextRole::Visor)
                                    .flex_none()
                                    .into_any_element(),
                                );
                                (
                                    kit::Face::Attention,
                                    i18n::t_in(locale, Key::FeedbackAgentRetryIn).into(),
                                    false,
                                )
                            }
                            Failed { .. } => (
                                kit::Face::Failed,
                                stopped_summary_in(
                                    &stopped.state,
                                    job_running,
                                    capture_active,
                                    locale,
                                ),
                                false,
                            ),
                            Discarding { .. } => {
                                let (face, words) = self.discard_phase(stopped, cx);
                                let busy = face == kit::Face::Working;
                                (face, words, busy)
                            }
                        }
                    };
                let action = (failure == Some(SaveFailure::Manual)).then(|| {
                    let target = stopped.session_id.clone();
                    let session = stopped.session_id.as_str();
                    let disabled_reason = if self.pending(Control::Retry, Some(session)) {
                        Some("Waiting for BroScribe Agent to answer this action.".into())
                    } else {
                        None
                    };
                    let notice_target = self.notice_target.as_deref() == Some(session);
                    let controls = SharedString::from(format!("stopped-controls-{session}"));
                    div()
                        .id(controls)
                        .flex_none()
                        .child(kit::focus_target(
                            kit::design_button(
                                "visor-retry",
                                "Try again",
                                kit::ActionStyle {
                                    variant: visor_button_variant(true),
                                    size: kit::ActionSize::Small,
                                    disabled_reason,
                                    ..Default::default()
                                },
                                cx,
                                move |this, window, cx| this.retry(target.clone(), window, cx),
                            )
                            .debug_selector(|| "visor-retry".into())
                            .when(notice_target, |button| {
                                button.track_focus(&self.notice_focus)
                            }),
                        ))
                        .into_any_element()
                });
                (face, words, busy, action)
            } else {
                (kit::Face::Sleep, "Not recording".into(), false, None)
            };
        // Start stays in reach beside a saved or stopped recording, as a secondary action.
        let start = connected.then(|| {
            let primary = action.is_none();
            let disabled_reason = if start_pending {
                Some("Starting recording…".into())
            } else if update_waiting {
                Some(crate::views::update::RECORDING_HELD.into())
            } else {
                None
            };
            let show_start_tooltip = disabled_reason.is_none();
            kit::focus_target(
                kit::design_button(
                    "panel-start",
                    if start_pending {
                        "Starting…"
                    } else {
                        "Start recording"
                    },
                    kit::ActionStyle {
                        variant: visor_button_variant(primary),
                        size: kit::ActionSize::Small,
                        disabled_reason,
                        ..Default::default()
                    },
                    cx,
                    |this, window, cx| this.start_recording(window, cx),
                )
                .when(show_start_tooltip, |button| {
                    button.tooltip_with_action(
                        "Start recording",
                        &crate::menu::BeginRecording,
                        None,
                    )
                })
                .track_focus(&self.first_control),
            )
            .into_any_element()
        });

        pill_shell(cx)
            .id("recording-visor")
            .debug_selector(|| "recording-visor".into())
            .role(Role::Group)
            .aria_label("Recording state")
            .child(kit::compact_visor_face(face, cx))
            .child(
                div()
                    .flex_basis(gpui::rems(8.))
                    .flex_grow(1.)
                    .min_w_0()
                    .max_w_full()
                    .flex()
                    .items_center()
                    .gap(SPACE_2)
                    .when(busy, |row| {
                        row.child(
                            gpui::svg()
                                .path(crate::ui::assets::STATUS_PENDING)
                                .flex_none()
                                .size(gpui::rems(0.875))
                                .text_color(colours.visor_accent),
                        )
                    })
                    .child(
                        text_line("visor-state", Role::Status, words)
                            .text_role(TextRole::Visor)
                            .truncate()
                            .debug_selector(|| "visor-state".into()),
                    )
                    .children(value),
            )
            .child(
                div()
                    .flex_none()
                    .max_w_full()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(SPACE_1)
                    .children(action)
                    .children(start)
                    .child(kit::focus_target(self.compact_expand_button(cx))),
            )
    }

    pub(super) fn new_idle_visor(&self, cx: &Context<Self>) -> (AnyElement, bool) {
        let model = self.model(cx);
        let (saved, stopped) = self.idle_selection(model);
        if let Some(saved) = saved {
            let count = self.live_reviews(&saved.meeting_id).unwrap_or(0);
            let state = saved_words(count);
            let target = saved.meeting_id.clone();
            let mut meta = if self.library_match.is_some() {
                meeting_title(saved.title.as_deref())
            } else {
                "Meeting unavailable in this library"
            }
            .to_owned();
            if let Some(LiveReviews::Published { named, learned, .. }) =
                self.live_reviews.get(&target)
            {
                if !named.is_empty() {
                    meta.push_str(&format!(" · {} named", named.join(", ")));
                }
                if !learned.is_empty() {
                    meta.push_str(&format!(" · Voices learned for {}", learned.join(", ")));
                }
            }
            let revision = self.library_match_revision;
            let open_scope = SharedString::from(format!(
                "saved-controls-{}-{}-{revision}",
                saved.session_id, saved.meeting_id
            ));
            let open = Button::new("visor-open")
                .label("Open meeting")
                .accessibility_label(format!(
                    "Open meeting {}",
                    meeting_title(saved.title.as_deref())
                ))
                .small()
                .map(|button| kit::primary(button, false, cx))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.library_link_is_current(Some(revision), cx) {
                        this.open_meeting(&target, cx);
                    }
                }));
            return (
                visor(kit::Face::Saved, state, false, None, Some(meta), cx)
                    .when(self.library_match.is_some(), |el| {
                        el.child(div().id(open_scope).flex_none().child(open))
                    })
                    .into_any_element(),
                true,
            );
        }
        if let Some(stopped) = stopped {
            use StoppedRecordingState::*;
            let locale = crate::i18n::locale(cx);
            let job_running = self.any_job_running(cx);
            let capture_active = model.recording.is_some() || model.missed_updates.is_some();
            let failure = save_failure(
                &stopped.state,
                model
                    .journal_issues
                    .iter()
                    .find(|issue| issue.session_id == stopped.session_id),
            );
            let mut time = None;
            let (face, words) = if matches!(failure, Some(SaveFailure::LibraryBlocked { .. })) {
                (
                    kit::Face::Attention,
                    crate::i18n::t_in(locale, crate::i18n::Key::ActivityBadgeAttention).to_owned(),
                )
            } else if is_recovery_placeholder(&stopped.state) && failure.is_none() {
                (
                    kit::Face::Waiting,
                    stopped_summary_in(&stopped.state, job_running, capture_active, locale),
                )
            } else {
                match stopped.state {
                    Queued { .. } => (
                        kit::Face::Waiting,
                        stopped_summary_in(&stopped.state, job_running, capture_active, locale),
                    ),
                    Running { fraction } => {
                        if let Some(percent) =
                            fraction.and_then(crate::ui::format::progress_percent)
                        {
                            time = Some((
                                "·",
                                text_line("visor-progress", Role::Label, percent)
                                    .into_any_element(),
                            ));
                            (kit::Face::Working, "Transcribing".into())
                        } else {
                            (kit::Face::Working, "Transcribing…".into())
                        }
                    }
                    Retrying { retry_in_s, .. } => {
                        let remaining = retry_countdown_remaining(
                            retry_in_s,
                            model.since_state(Instant::now()),
                        );
                        time = Some((
                            "",
                            timer_line(
                                "visor-retry-countdown",
                                i18n::t_in(locale, Key::FeedbackAgentRetryIn),
                                crate::ui::format::spoken_seconds_in(locale, remaining),
                                crate::ui::format::seconds_in(locale, remaining),
                            )
                            .into_any_element(),
                        ));
                        (
                            kit::Face::Attention,
                            i18n::t_in(locale, Key::FeedbackAgentRetryIn).into(),
                        )
                    }
                    Failed { .. } => (
                        kit::Face::Failed,
                        stopped_summary_in(&stopped.state, job_running, capture_active, locale),
                    ),
                    Discarding { .. } => self.discard_phase(stopped, cx),
                }
            };
            let retry = failure == Some(SaveFailure::Manual);
            return (
                kit::stack()
                    .id(SharedString::from(format!(
                        "stopped-controls-{}",
                        stopped.session_id
                    )))
                    .child(visor(
                        face,
                        words,
                        false,
                        time,
                        Some(meeting_title(stopped.title.as_deref()).to_owned()),
                        cx,
                    ))
                    .when(retry, |stack| {
                        stack.child(self.retry_button(
                            "visor-retry".into(),
                            &stopped.session_id,
                            cx,
                        ))
                    })
                    .into_any_element(),
                retry,
            );
        }
        (
            visor(kit::Face::Sleep, "Not recording", false, None, None, cx).into_any_element(),
            false,
        )
    }

    pub(super) fn retry_button(
        &self,
        id: SharedString,
        session: &str,
        cx: &Context<Self>,
    ) -> Button {
        let target = session.to_owned();
        let is_notice_target = self.notice_target.as_deref() == Some(session)
            && ((self.model(cx).recording.is_none() && id == "visor-retry")
                || (self.model(cx).recording.is_some()
                    && id.as_ref() == format!("retry-{session}")));
        let selector = id.to_string();
        Button::new(id)
            .debug_selector(move || selector)
            .label(i18n::t(Key::SpeechRetry, cx))
            .map(|button| {
                kit::primary(
                    button,
                    self.pending(Control::Retry, Some(session)) || !self.daemon.read(cx).connected,
                    cx,
                )
            })
            .small()
            .self_start()
            .when(is_notice_target, |button| {
                button.track_focus(&self.notice_focus)
            })
            .tooltip("Process this recording again")
            .disabled(self.pending(Control::Retry, Some(session)))
            .map(|button| disconnected_button(button, self.daemon.read(cx).connected, cx))
            .on_click(
                cx.listener(move |this, _, window, cx| this.retry(target.clone(), window, cx)),
            )
    }

    pub(super) fn settings_link(
        &self,
        id: impl Into<gpui::ElementId>,
        page: SettingsPage,
        cx: &Context<Self>,
    ) -> Button {
        Button::new(id)
            .label(format!("Open {} settings", page.title()))
            .link()
            .small()
            .self_start()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.state
                    .update(cx, |_, cx| cx.emit(AppEvent::OpenSettings(Some(page))));
            }))
    }

    pub(super) fn stop_reason_row(
        &self,
        stopped: &StoppedRecording,
        attention: bool,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let reason = stopped.stop_reason.as_deref()?;
        let session = stopped.session_id.clone();
        let page = match reason {
            "disk_low" | "disk_check_failed" => Some(SettingsPage::Storage),
            "capture_device_unavailable" => Some(SettingsPage::Recording),
            _ => None,
        };
        let id = |suffix| {
            SharedString::from(format!(
                "stop-{suffix}-{}-{}",
                if attention { "attention" } else { "row" },
                stopped.session_id
            ))
        };
        Some(
            kit::stack()
                .child(kit::status_line_role(
                    id("reason"),
                    kit::StatusKind::Attention,
                    if attention { Role::Alert } else { Role::Label },
                    stop_reason_text(reason),
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .children(page.map(|page| {
                            self.settings_link(id("settings"), page, cx)
                                .outline()
                                .role(Role::Button)
                        }))
                        .when(attention, |row| {
                            row.child(
                                Button::new(id("dismiss"))
                                    .label("Dismiss")
                                    .ghost()
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.stop_reason_dismissed = Some(session.clone());
                                        cx.notify();
                                    })),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    /// Per-track capture, dropped audio and disk headroom (RT21/RT22).
    /// Abnormal lines go to Needs attention. Other diagnostics go to Capture.
    pub(super) fn health_lines(
        &self,
        recording: &RecordingState,
        urgent: bool,
        cx: &App,
    ) -> Vec<Stateful<gpui::Div>> {
        let theme = cx.theme();
        let daemon = self.daemon.read(cx);
        let model = &daemon.panel;
        let warnings: Vec<_> = model.capture_warnings().collect();
        let mut lines = disk_lines(recording.health.disk.as_ref(), &warnings, urgent, cx);
        if daemon.connected {
            for track in [Track::Mic, Track::System] {
                let capture = model.track_capture(recording, track);
                let track_ix = track.index();
                if capture.state != TrackCaptureState::NoAccess
                    && (capture.state != TrackCaptureState::Capturing
                        || recording.status != RecordingStatus::Paused)
                {
                    let (text, attention) = track_capture_text(track, capture.state);
                    if attention == urgent {
                        lines.push(kit::status_line_role(
                            ("track-health", track_ix),
                            if urgent {
                                kit::StatusKind::Attention
                            } else {
                                kit::StatusKind::Info
                            },
                            if urgent { Role::Alert } else { Role::Status },
                            text,
                            cx,
                        ));
                    }
                }
                if urgent && capture.dropped_frames > 0 {
                    lines.push(
                        text_line(
                            ("track-dropped", track_ix),
                            Role::Label,
                            format!("{} audio frames lost before saving", capture.dropped_frames),
                        )
                        .text_color(theme.danger),
                    );
                }
                if !urgent && let Some(resumed) = capture.resumed {
                    lines.push(text_line(
                        ("capture-warning", track_ix),
                        Role::Status,
                        capture_warning_text(resumed),
                    ));
                }
            }
        }
        if urgent {
            lines.extend(
                warnings
                    .into_iter()
                    .filter(|warning| matches!(warning, CaptureWarning::PreviewUnavailable))
                    .map(|warning| {
                        text_line(
                            "capture-preview-warning",
                            Role::Alert,
                            capture_warning_text(warning),
                        )
                        .text_color(theme.danger)
                    }),
            );
        }
        lines
    }

    pub(super) fn title_editor(&self, session: &str, cx: &Context<Self>) -> Option<AnyElement> {
        let editor = self.titles.get(session)?;
        let connected = self.daemon.read(cx).connected;
        let can_save =
            !self.pending(Control::Title, Some(session)) && self.title_draft(session, cx).is_some();
        let target = session.to_owned();
        let cancel_target = target.clone();
        let input_target = target.clone();
        let component_target = target.clone();
        let key_target = target.clone();
        Some(
            div()
                .id(SharedString::from(format!("title-editor-{session}")))
                .key_context("RecordingTitleEditor")
                .flex()
                .flex_col()
                .gap_1()
                .capture_action(cx.listener(
                    move |this, _: &crate::ui::keymap::CancelTransient, window, cx| {
                        this.cancel_title(&cancel_target, window, cx);
                    },
                ))
                .capture_action(cx.listener(
                    move |this, _: &gpui::component::input::Escape, window, cx| {
                        this.cancel_title(&input_target, window, cx);
                    },
                ))
                .on_action(
                    cx.listener(move |this, _: &gpui::base::actions::Cancel, window, cx| {
                        this.cancel_title(&component_target, window, cx);
                    }),
                )
                .on_key_down(
                    cx.listener(move |this, ev: &gpui::KeyDownEvent, window, cx| {
                        if ev.keystroke.key == "escape" && !ev.keystroke.modifiers.modified() {
                            this.cancel_title(&key_target, window, cx);
                        }
                    }),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div().flex_1().flex_basis(gpui::rems(8.)).min_w_0().child(
                                Input::new(&editor.input)
                                    .aria_label("Meeting title")
                                    .disabled(!connected),
                            ),
                        )
                        .child(
                            Button::new(SharedString::from(format!("panel-title-{session}")))
                                .label("Rename")
                                .map(|button| kit::disable_action(button, !can_save, cx))
                                .map(|button| disconnected_button(button, connected, cx))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.submit_title(&target, window, cx)
                                })),
                        ),
                )
                .children(self.status_for(Control::Title, session, cx))
                .into_any_element(),
        )
    }

    /// Each stopped recording not saved yet, as itself: what it is doing
    /// (RT24), its own title editor, Retry once its processing failed, and
    /// Discard; then the recordings saved during this agent run.
    pub(super) fn stopped_rows(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let model = self.model(cx);
        let since = model.since_state(Instant::now());
        let locale = crate::i18n::locale(cx);
        let job_running = self.any_job_running(cx);
        let capture_active = model.recording.is_some() || model.missed_updates.is_some();
        let mut rows = Vec::new();
        let connected = self.daemon.read(cx).connected;
        let issues_by_session: std::collections::HashMap<&str, &broscribe_ipc::JournalIssue> =
            model
                .journal_issues
                .iter()
                .map(|issue| (issue.session_id.as_str(), issue))
                .collect();
        for stopped in &model.stopped {
            let title = meeting_title(stopped.title.as_deref());
            let session = stopped.session_id.as_str();
            let issue = issues_by_session.get(session).copied();
            let failure = save_failure(&stopped.state, issue);
            let mut row = kit::card(SharedString::from(format!("stopped-{session}")), cx)
                .debug_selector({
                    let id = format!("stopped-{session}");
                    move || id.clone()
                })
                .when(self.notice_target.as_deref() == Some(session), |row| {
                    row.anchor_scroll(Some(self.notice_anchor.clone()))
                })
                .role(Role::Group)
                .aria_label("Stopped recording")
                .child(text_line(
                    SharedString::from(format!("stopped-title-{session}")),
                    Role::Label,
                    title.to_owned(),
                ))
                .children(self.stop_reason_row(stopped, false, cx));
            use StoppedRecordingState::*;
            let id = SharedString::from(format!("stopped-state-{session}"));
            match (&stopped.state, failure) {
                (
                    Retrying {
                        attempts,
                        retry_in_s,
                        error,
                    },
                    Some(SaveFailure::Automatic { .. }),
                ) => {
                    let remaining = retry_countdown_remaining(*retry_in_s, since);
                    let time = crate::ui::format::seconds_in(locale, remaining);
                    let words = if *attempts == 0 {
                        i18n::fmt_in(locale, Key::FeedbackAgentRetryTime, &[("time", &time)])
                    } else {
                        i18n::fmt_in(
                            locale,
                            Key::FeedbackAgentRetryAttempt,
                            &[("time", &time), ("attempts", &attempts.to_string())],
                        )
                    };
                    row = row
                        .child(kit::status_line(
                            SharedString::from(format!(
                                "stopped-state-{session}-attempt-{attempts}"
                            )),
                            kit::StatusKind::Attention,
                            if broscribe_core::activity::final_save_recovery(error.as_deref())
                                .is_some()
                            {
                                save_failure_text_in(
                                    SaveFailure::Automatic {
                                        attempts: *attempts,
                                    },
                                    error.as_deref(),
                                    locale,
                                )
                            } else {
                                failure_text(
                                    i18n::t_in(locale, Key::FeedbackAgentTranscribeFailed),
                                    &local_stopped_cause_in(locale, error.as_deref()),
                                    "",
                                )
                            },
                            cx,
                        ))
                        .child(
                            timer_line(
                                SharedString::from(format!("retry-countdown-{session}")),
                                i18n::t_in(locale, Key::FeedbackAgentRetryIn),
                                crate::ui::format::spoken_seconds_in(locale, remaining),
                                words,
                            )
                            .text_role(TextRole::Caption),
                        );
                }
                (Failed { error }, Some(SaveFailure::Manual)) => {
                    row = row
                        .child(kit::status_line(
                            id,
                            kit::StatusKind::Failed,
                            stopped_summary_in(&stopped.state, job_running, capture_active, locale),
                            cx,
                        ))
                        .child(text_line(
                            SharedString::from(format!("stopped-cause-{session}")),
                            Role::Label,
                            if broscribe_core::activity::final_save_recovery(error.as_deref())
                                .is_some()
                            {
                                save_failure_text_in(SaveFailure::Manual, error.as_deref(), locale)
                            } else {
                                failure_text(
                                    "",
                                    &local_stopped_cause_in(locale, error.as_deref()),
                                    i18n::t_in(locale, Key::FeedbackAgentKept),
                                )
                            },
                        ));
                }
                (
                    Failed { error } | Retrying { error, .. },
                    Some(failure @ SaveFailure::LibraryBlocked { .. }),
                ) => {
                    row = row.child(kit::status_line(
                        id,
                        kit::StatusKind::Attention,
                        save_failure_text_in(failure, error.as_deref(), locale),
                        cx,
                    ));
                }
                (Failed { error } | Retrying { error, .. }, Some(failure)) => {
                    row = row.child(kit::status_line(
                        id,
                        kit::StatusKind::Failed,
                        save_failure_text_in(failure, error.as_deref(), locale),
                        cx,
                    ));
                }
                (
                    Discarding {
                        inspection_error: Some(reason),
                    },
                    _,
                ) => {
                    row = row.child(kit::status_line(
                        id,
                        kit::StatusKind::Attention,
                        crate::jobs::refusal_text_in(locale, reason),
                        cx,
                    ));
                }
                (Discarding { .. }, _) if self.discard_waiting(session, cx) => {
                    row = row.child(kit::status_without_wait_clock(
                        id,
                        kit::StatusKind::Pending,
                        DISCARD_WAITING,
                        cx,
                    ));
                }
                (Running { fraction }, _)
                    if fraction
                        .and_then(crate::ui::format::progress_value)
                        .is_some() =>
                {
                    let percent = fraction
                        .and_then(crate::ui::format::progress_value)
                        .unwrap();
                    row = row
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_x_1()
                                .child(kit::status_line(
                                    id,
                                    kit::StatusKind::Pending,
                                    "Transcribing",
                                    cx,
                                ))
                                .child(
                                    text_line(
                                        SharedString::from(format!("stopped-progress-{session}")),
                                        Role::Label,
                                        format!("· {}", crate::ui::format::percent(percent)),
                                    )
                                    .text_role(TextRole::Caption),
                                ),
                        )
                        .child(kit::progress(
                            format!("stopped-progress-bar-{session}"),
                            format!("Transcribing {title}"),
                            f32::from(percent) / 100.,
                        ));
                }
                _ => {
                    row = row.child(kit::status_line(
                        id,
                        kit::StatusKind::Pending,
                        stopped_summary_in(&stopped.state, job_running, capture_active, locale),
                        cx,
                    ));
                }
            }
            if stopped.state.is_pending_save() {
                let mut actions = div().flex().flex_wrap().gap_2();
                // Only a failure the agent retries on request: never one it
                // retries by itself or a journal kept for repair.
                if failure == Some(SaveFailure::Manual) {
                    actions = actions.child(self.retry_button(
                        format!("retry-{session}").into(),
                        session,
                        cx,
                    ));
                }
                if let Failed { error } | Retrying { error, .. } = &stopped.state
                    && let Some(paths) = conflicting_folders(error.as_deref())
                {
                    actions = actions.child(crate::views::removal_result::copy_details(
                        format!("copy-conflict-{session}"),
                        paths.to_owned(),
                        cx,
                    ));
                }
                let target = session.to_owned();
                let rename_target = target.clone();
                let opener = self
                    .titles
                    .get(session)
                    .map(|editor| editor.discard_focus.clone());
                let focus = opener.clone();
                actions = actions
                    .when_some(self.titles.get(session), |actions, editor| {
                        actions.child(
                            Button::new(SharedString::from(format!("rename-{session}")))
                                .label("Rename")
                                .small()
                                .ghost()
                                .track_focus(&editor.rename_focus)
                                .map(|button| disconnected_button(button, connected, cx))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.reveal_title(&rename_target, false, window, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new(SharedString::from(format!("discard-{session}")))
                            .label("Discard")
                            .small()
                            .when_some(opener, |button, opener| button.track_focus(&opener))
                            .danger()
                            .outline()
                            .disabled(
                                self.pending(Control::Discard, Some(session))
                                    || self.discard_confirm.is_some(),
                            )
                            .map(|button| disconnected_button(button, connected, cx))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let opener =
                                    focus.clone().unwrap_or_else(|| this.more_focus.clone());
                                this.present_discard(target.clone(), opener, window, cx);
                            })),
                    );
                row = row
                    .child(actions)
                    .when(
                        self.titles.get(session).is_some_and(|editor| {
                            editor.revealed || self.title_draft(session, cx).is_some()
                        }),
                        |row| row.children(self.title_editor(session, cx)),
                    )
                    .when(
                        self.titles.get(session).is_some_and(|editor| {
                            !editor.revealed && self.title_draft(session, cx).is_none()
                        }),
                        |row| row.children(self.status_for(Control::Title, session, cx)),
                    );
            } else {
                row = row.children(self.status_for(Control::Title, session, cx));
            }
            for control in [
                Control::Session,
                Control::Retry,
                Control::Discard,
                Control::ResolveJournal,
            ] {
                row = row.children(self.status_for(control, session, cx));
            }
            rows.push(row.into_any_element());
        }
        for saved in &model.saved {
            let title = saved.title.clone().filter(|_| self.library_match.is_some());
            let session = saved.session_id.as_str();
            let mut row = kit::card(SharedString::from(format!("saved-{session}")), cx)
                .role(Role::Group)
                .aria_label("Saved recording")
                .child(text_line(
                    SharedString::from(format!("saved-recording-label-{session}")),
                    Role::Label,
                    if self.library_match.is_some() {
                        meeting_title(title.as_deref())
                    } else {
                        "Meeting unavailable in this library"
                    }
                    .to_owned(),
                ))
                .child(kit::status_line(
                    SharedString::from(format!("saved-state-{session}")),
                    kit::StatusKind::Done,
                    "Saved",
                    cx,
                ))
                .children(
                    self.live_reviews(&saved.meeting_id)
                        .filter(|count| *count > 0)
                        .map(|count| {
                            kit::status_line(
                                SharedString::from(format!("live-review-{session}")),
                                kit::StatusKind::Attention,
                                format!(
                                    "{count} {} to review",
                                    if count == 1 { "name" } else { "names" }
                                ),
                                cx,
                            )
                            .tooltip(kit::title_tooltip(
                                live_review_notice(count).unwrap_or_default(),
                            ))
                        }),
                )
                .when(self.library_match.is_some(), |el| {
                    el.child(self.meeting_actions(&saved.meeting_id, title, true, cx))
                });
            for control in [
                Control::Session,
                Control::Title,
                Control::Retry,
                Control::Discard,
                Control::ResolveJournal,
            ] {
                row = row.children(self.status_for(control, session, cx));
            }
            rows.push(row.into_any_element());
        }
        rows
    }

    /// Results about recordings the agent no longer lists (a discarded one,
    /// a deleted meeting): shown on their own, never on another recording.
    pub(super) fn unlisted_statuses(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let model = self.model(cx);
        let known_sessions: std::collections::HashSet<&str> = model
            .recording
            .iter()
            .map(|r| r.session_id.as_str())
            .chain(model.stopped.iter().map(|s| s.session_id.as_str()))
            .collect();
        let saved_sessions: std::collections::HashSet<&str> =
            model.saved.iter().map(|r| r.session_id.as_str()).collect();
        let issue_sessions: std::collections::HashSet<&str> = model
            .journal_issues
            .iter()
            .map(|i| i.session_id.as_str())
            .collect();
        self.controls
            .keys()
            .filter(|key| key.control.per_recording())
            .filter(|key| {
                key.session.as_deref().is_none_or(|s| {
                    !known_sessions.contains(s)
                        && !saved_sessions.contains(s)
                        && !(key.control == Control::ResolveJournal && issue_sessions.contains(s))
                })
            })
            .filter_map(|key| self.status_line(key, cx))
            .collect()
    }

    /// The shared "Start BroScribe Agent" request's own line (starting,
    /// waiting for the agent, not installed, failed), its message as its
    /// accessible text; nothing when idle.
    pub(in crate::views::panel) fn agent_start_notice(
        &self,
        cx: &App,
    ) -> Option<Stateful<gpui::Div>> {
        let start =
            AgentStartStatus::unavailable(self.daemon.read(cx), self.agent.read(cx).status())?;
        let text = start.message_in(i18n::locale(cx))?;
        let kind = if start.is_failure() {
            kit::StatusKind::Failed
        } else if start.is_pending() {
            kit::StatusKind::Pending
        } else {
            kit::StatusKind::Attention
        };
        Some(kit::status_line("agent-start", kind, text, cx))
    }

    pub(super) fn notification_card(
        &self,
        notice: &broscribe_ipc::NotificationRequest,
        first_ask: bool,
        compact: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let locale = i18n::locale(cx);
        let notice = self.notifications.read(cx).display_notice(notice, locale);
        let ask = notice.is_recording_prompt();
        let id = &notice.id;
        // Generation notices are posted by the app for its own library.
        let agent_meeting = notice
            .meeting_id
            .as_ref()
            .filter(|_| !id.starts_with(crate::notify::GENERATION_PREFIX));
        let final_transcript = id.starts_with(crate::notify::FINAL_PREFIX);
        let unavailable = agent_meeting.is_some() && self.library_match.is_none();
        let (title, body) = if unavailable {
            (
                i18n::t_in(locale, Key::NotifySaveSaved).to_owned(),
                i18n::t_in(locale, Key::NotifySaveUnavailable).to_owned(),
            )
        } else {
            (notice.title.clone(), notice.body.clone())
        };
        let mut card = if ask {
            kit::confirm_box(kit::ConfirmTone::Warning, cx)
                .id(SharedString::from(format!("prompt-{id}")))
                .spoken(Role::Alert, format!("{title}. {body}"))
                .child(div().text_role(TextRole::Section).child(title))
                .child(body)
        } else if compact {
            div()
                .id(SharedString::from(format!("prompt-{id}")))
                .flex()
                .flex_col()
                .gap(SPACE_2)
                .pt(SPACE_2)
                .border_t_1()
                .border_color(cx.theme().border)
                .child(crate::ui::heading(
                    SharedString::from(format!("prompt-{id}-title")),
                    title,
                ))
                .child(text_line(
                    SharedString::from(format!("prompt-{id}-body")),
                    Role::Label,
                    body,
                ))
        } else {
            kit::card(SharedString::from(format!("prompt-{id}")), cx)
                .child(crate::ui::heading(
                    SharedString::from(format!("prompt-{id}-title")),
                    title,
                ))
                .child(text_line(
                    SharedString::from(format!("prompt-{id}-body")),
                    Role::Label,
                    body,
                ))
        };
        let mut actions = div().flex().flex_wrap().gap_2();
        // A native body click has an explicit accessible counterpart here.
        let implicit_open = (notice.meeting_id.is_some()
            && !notice
                .actions
                .iter()
                .any(|action| action.id == crate::notify::OPEN))
        .then(|| broscribe_ipc::NotificationButton {
            id: crate::notify::OPEN.into(),
            label: i18n::t_in(locale, Key::ActionsOpenMeeting).into(),
        });
        for action in notice.actions.iter().chain(implicit_open.iter()) {
            let record = ask && action.id == crate::notify::RECORD;
            let opens_meeting = action.id == crate::notify::OPEN && notice.meeting_id.is_some();
            let agent_meeting = agent_meeting
                .filter(|_| opens_meeting && !final_transcript)
                .cloned();
            if agent_meeting.is_some() && self.library_match.is_none() {
                continue;
            }
            let label = if opens_meeting {
                i18n::t_in(locale, Key::ActionsOpenMeeting).to_owned()
            } else {
                action.label.clone()
            };
            let id = id.clone();
            let action_id = action.id.clone();
            let revision = Some(self.library_match_revision);
            actions = actions.child(
                Button::new(SharedString::from(format!("prompt-{id}-{action_id}")))
                    .map(|button| {
                        if record {
                            // The record dot sits before the words.
                            button
                                .accessibility_label(label.clone())
                                .child(kit::record_dot(true, false, cx))
                                .child(label)
                        } else {
                            button.label(label)
                        }
                    })
                    .small()
                    .when(opens_meeting, |button| {
                        let linked = notice
                            .meeting_id
                            .as_deref()
                            .and_then(|id| MeetingId::parse(id).ok());
                        let label = match &notice.notice {
                            _ if unavailable => i18n::t_in(locale, Key::CommonUntitledMeeting),
                            Some(broscribe_ipc::NoticeKind::FinalTranscript { title, .. }) => title
                                .as_deref()
                                .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting)),
                            _ => linked
                                .as_ref()
                                .filter(|_| {
                                    self.state
                                        .read(cx)
                                        .config()
                                        .notifications
                                        .show_meeting_title
                                })
                                .and_then(|id| self.state.read(cx).job_meeting_title(id))
                                .unwrap_or(&notice.body),
                        };
                        button.accessibility_label(i18n::fmt_in(
                            locale,
                            Key::ActivityActionOpenMeetingA11y,
                            &[("title", label)],
                        ))
                    })
                    .when(record, |button| kit::primary(button, false, cx))
                    .when(!record, |button| button.outline())
                    .when(record && first_ask, |button| {
                        button.track_focus(&self.urgent_control)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(meeting) = &agent_meeting {
                            if this.library_link_is_current(revision, cx) {
                                this.open_notification_meeting(&id, meeting, cx);
                            }
                        } else {
                            this.notifications
                                .update(cx, |host, cx| host.act(&id, &action_id, cx));
                        }
                    })),
            );
        }
        if notice.actions.is_empty() {
            let id = id.clone();
            actions = actions.child(
                Button::new(SharedString::from(format!("dismiss-{id}")))
                    .label(i18n::t_in(locale, Key::CommonDismiss))
                    .small()
                    .ghost()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.notifications
                            .update(cx, |host, cx| host.dismiss_local(&id, cx));
                    })),
            );
        }
        card = card.child(actions);
        card.into_any_element()
    }
}

/// The journal disk's lines while recording (RT21, RT22): one live alert
/// for the level, spoken when the level changes, and non-live labels for
/// the free space, headroom and stop thresholds, which follow every update.
///
/// The agent sends its one-off low-disk warning and the health snapshot
/// that reports the new level separately, in either order. The model drops
/// that warning once a later snapshot reports the disk Ok, so a warning it
/// still holds is newer than any Ok snapshot shown. The level is the
/// health's once it reports Warning or Low, else Warning while the agent's
/// warning is held (with that warning's numbers). Warning from either
/// source is the same node with the same words, so whichever arrives second
/// says nothing new.
fn disk_lines(
    health: Option<&DiskHealth>,
    warnings: &[&CaptureWarning],
    urgent: bool,
    cx: &App,
) -> Vec<Stateful<gpui::Div>> {
    let theme = cx.theme();
    let warned = warnings.iter().find_map(|w| match w {
        CaptureWarning::DiskLow {
            free_bytes,
            headroom_s,
            stop_below_bytes,
            stop_below_s,
        } => Some((
            DiskHealth {
                free_bytes: *free_bytes,
                headroom_s: *headroom_s,
                level: DiskLevel::Warning,
            },
            (*stop_below_bytes, *stop_below_s),
        )),
        _ => None,
    });
    let disk = match (health, warned) {
        (Some(health), _) if health.level != DiskLevel::Ok => *health,
        (_, Some((warned, _))) => warned,
        (Some(health), None) => *health,
        (None, None) => return Vec::new(),
    };
    if urgent != (disk.level != DiskLevel::Ok) {
        return Vec::new();
    }
    let alert = disk_alert_text(disk.level).map(|alert| {
        kit::status_line_role(
            ("disk-health-alert", 0usize),
            kit::StatusKind::Attention,
            Role::Alert,
            alert,
            cx,
        )
    });
    let space = div()
        .id(("disk-health", 0usize))
        .spoken(Role::Label, spoken_disk_space(&disk))
        .text_role(TextRole::Caption)
        .child(disk_space_text(&disk))
        .when(disk.level != DiskLevel::Ok, |el| {
            el.text_color(theme.danger)
        });
    let thresholds = warned.filter(|_| disk.level == DiskLevel::Warning).map(
        |(_, (stop_below_bytes, stop_below_s))| {
            div()
                .id(("disk-stop", 0usize))
                .spoken(
                    Role::Label,
                    disk_stop_text(
                        stop_below_bytes,
                        stop_below_s,
                        crate::ui::format::spoken_length,
                    ),
                )
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground)
                .child(disk_stop_text(
                    stop_below_bytes,
                    stop_below_s,
                    crate::ui::format::length,
                ))
        },
    );
    alert
        .into_iter()
        .chain(Some(space))
        .chain(thresholds)
        .collect()
}

/// The transcript's own view. Normal rendering caches its subtree across
/// unrelated meter/clock paints; active accessibility renders the real rows
/// because GPUI's cache does not retain their semantic children. It keeps
/// no state of its own: rows, scroll and picker belong to the panel.
pub(in crate::views::panel) struct TranscriptView {
    panel: WeakEntity<RecordingPanel>,
    #[cfg(test)]
    pub(in crate::views::panel) renders: usize,
}

impl TranscriptView {
    pub(super) fn new(panel: WeakEntity<RecordingPanel>) -> Self {
        Self {
            panel,
            #[cfg(test)]
            renders: 0,
        }
    }
}

impl Render for TranscriptView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let panel = self.panel.clone();
        let Some((state, page)) = panel.upgrade().map(|p| {
            let p = p.read(cx);
            (p.transcript.clone(), p.transcript_page.clone())
        }) else {
            return div().into_any_element();
        };
        let rows = panel.clone();
        let state_for_scroll = state.clone();
        div()
            .relative()
            .size_full()
            .child(
                kit::virtual_list("live-transcript-rows", &state, move |ix, window, cx| {
                    rows.update(cx, |panel, cx| {
                        let row = panel.transcript_row(ix, window, cx);
                        if panel
                            .transcript_rows
                            .get(ix)
                            .is_some_and(|row| row.selected)
                        {
                            // Count the ring space as part of the selected
                            // item so reveal and scrollbar drag agree on it.
                            div().py(kit::RING_OUTSET).child(row).into_any_element()
                        } else {
                            row
                        }
                    })
                    .unwrap_or_else(|_| div().into_any_element())
                })
                .size_full()
                .pr(kit::LIST_SCROLLBAR_GUTTER),
            )
            .vertical_scrollbar(&state)
            .on_prepaint(move |bounds, window, cx| {
                page.set(bounds.size.height);
                // Keep the viewport stable while the thumb is held. The
                // follow footer updates after release, using the final offset.
                if panel.upgrade().is_some_and(|p| {
                    let p = p.read(cx);
                    p.reveal_transcript_selection
                        || (!state_for_scroll.is_scrollbar_dragging()
                            && p.following_visible != state_for_scroll.is_following_tail())
                }) {
                    window.defer(cx, move |_, cx| {
                        let _ = panel.update(cx, |this, cx| {
                            if std::mem::take(&mut this.reveal_transcript_selection)
                                && let Some(index) =
                                    this.transcript_rows.iter().position(|row| row.selected)
                            {
                                // The footer can shorten the list after the key's
                                // initial reveal. Reapply it with the list's new
                                // height and ring insets, even for a partial row.
                                let before = this.transcript.logical_scroll_top();
                                this.transcript.scroll_to_reveal_item(index);
                                if this.transcript.logical_scroll_top() != before {
                                    this.refresh_transcript_view(cx);
                                }
                            }
                            let following = this.transcript.is_following_tail();
                            if !this.transcript.is_scrollbar_dragging()
                                && this.following_visible != following
                            {
                                this.following_visible = following;
                                cx.notify();
                            }
                        });
                    });
                }
            })
            .into_any_element()
    }
}

impl Render for RecordingPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let journal_rows = self.library_journal_rows(window, cx);
        let live_page = self.live_page(cx);
        let short = live_page
            && window.viewport_size().height - crate::ui::chrome::panel_chrome_height(window)
                < gpui::rems(30.).to_pixels(window.rem_size());
        let narrow = window.viewport_size().width <= gpui::rems(24.).to_pixels(window.rem_size());
        let (speaking_now, people, dock_keys) = (!self.compact_layout()
            && self.tab == RecordingPanelTab::Transcript)
            .then(|| self.speaking_dock(narrow, window, cx))
            .flatten()
            .map_or_else(
                || (None, None, dock_view::DockKeys::default()),
                |dock| (Some(dock.now), Some(dock.people), dock.keys),
            );
        let daemon = self.daemon.read(cx);
        let model = &daemon.panel;
        let rendered_revision = model.rows_revision();
        let rendered_library = self.library_link_revision(cx);
        let connected = daemon.connected;
        let recording = model.recording.clone();
        let theme = cx.theme();
        let active = recording.is_some();
        let compact = self.compact_layout();
        let details_page = !compact && active && self.tab == RecordingPanelTab::Details;
        // Keep the active controls and earlier recordings in the same scroll
        // area so the active recording's facts aren't cut at a pane boundary.
        let scroll_details_together = details_page && !model.stopped.is_empty();
        let header;
        let mut footer = None;
        let mut attention = Vec::new();
        let command_notice = self.menu_refusal.map(|reason| {
            let locale = crate::i18n::locale(cx);
            let dismiss = Button::new("dismiss-command-notice")
                .label(crate::i18n::t_in(locale, crate::i18n::Key::CommonDismiss))
                .ghost()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.menu_refusal = None;
                    cx.notify();
                }));
            kit::notice_line(
                "command-notice",
                kit::StatusKind::Failed,
                crate::i18n::t_in(locale, crate::i18n::Key::NoticeMenuRefusalTitle),
                crate::i18n::t_in(locale, reason),
                Some(dismiss.into_any_element()),
                cx,
            )
            .flex_none()
            .debug_selector(|| "command-notice-banner".into())
        });
        if connected && (!active || compact) {
            attention.extend(
                kit::capture_access_warnings(
                    model.access,
                    recording.as_ref().map(|recording| recording.status),
                    &self.state,
                    cx,
                )
                .map(IntoElement::into_any_element),
            );
        }
        if let Some(recording) = &recording
            && connected
        {
            if !compact {
                attention.extend(self.auto_stop_attention(recording, cx));
            }
            if compact {
                attention.extend(
                    self.health_lines(recording, true, cx)
                        .into_iter()
                        .map(IntoElement::into_any_element),
                );
            } else {
                let warnings = model.capture_warnings().collect::<Vec<_>>();
                attention.extend(
                    disk_lines(recording.health.disk.as_ref(), &warnings, true, cx)
                        .into_iter()
                        .map(IntoElement::into_any_element),
                );
                if warnings
                    .iter()
                    .any(|warning| matches!(warning, CaptureWarning::PreviewUnavailable))
                {
                    attention.push(
                        kit::status_line(
                            "capture-preview-unavailable",
                            kit::StatusKind::Attention,
                            capture_warning_text(&CaptureWarning::PreviewUnavailable),
                            cx,
                        )
                        .into_any_element(),
                    );
                }
            }
        }
        if connected
            && let Some(stopped) = model.stopped.iter().max_by_key(|entry| entry.stopped_at)
            && self.stop_reason_dismissed.as_deref() != Some(&stopped.session_id)
        {
            attention.extend(self.stop_reason_row(stopped, true, cx));
        }
        let mut content = div()
            .id("panel-upper")
            .debug_selector(|| "panel-upper".into())
            .role(Role::Group)
            .aria_label("Recording")
            .text_role(TextRole::Body)
            .w_full()
            .px(SPACE_2)
            .py(SPACE_2)
            .flex()
            .flex_col()
            .gap(SPACE_2)
            .when(!active && !compact, |header| {
                header.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(SPACE_2)
                        .child({
                            let title = crate::ui::title("recording-controls-title", WINDOW_TITLE)
                                .min_w_0();
                            #[cfg(test)]
                            let title = gpui::base::TestSupportExt::test_support(title);
                            title
                        })
                        .child(self.compact_button("Compact view", cx)),
                )
            });
        let mut urgent_action = self.grace_pending(cx);
        let mut asks = Vec::new();
        let mut informational = Vec::new();
        for notice in self.notifications.read(cx).panel_notices() {
            let ask = notice.is_recording_prompt();
            let card = self.notification_card(notice, ask && !urgent_action, compact, cx);
            if ask || compact {
                asks.push(card);
                urgent_action |= ask;
            } else {
                informational.push(card);
            }
        }
        let locale = i18n::locale(cx);
        let agent_status = AgentStartStatus::unavailable(daemon, self.agent.read(cx).status());
        let mut agent_attention = Vec::new();
        if let Some(status) = &agent_status {
            let buttons = div()
                .flex()
                .flex_wrap()
                .gap_2()
                .when_some(status.recovery(), |row, action| {
                    row.child(
                        Button::new("start-agent")
                            .label(action.label_in(locale, false))
                            .map(|button| kit::primary(button, false, cx))
                            .small()
                            .track_focus(&self.first_control)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.agent.update(cx, |agent, cx| agent.recover(cx));
                            })),
                    )
                })
                .when(status.copy_details().is_some(), |row| {
                    row.child(
                        Button::new("agent-copy-details")
                            .label(i18n::t_in(locale, Key::CommonCopyDetails))
                            .small()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.agent
                                    .update(cx, |agent, cx| agent.copy_recovery_details(cx));
                            })),
                    )
                });
            agent_attention.push(
                kit::stack()
                    .children(self.agent_start_notice(cx))
                    .when(!connected && active, |row| {
                        row.child(text_line(
                            "agent-capture-disconnected",
                            Role::Label,
                            i18n::t_in(locale, Key::FeedbackAgentDisconnected),
                        ))
                    })
                    .child(buttons)
                    .into_any_element(),
            );
        }
        if let Some(refusal) = &daemon.menu_start_refusal {
            agent_attention.push(
                kit::stack()
                    .child(kit::status_line(
                        "menu-start-refused",
                        kit::StatusKind::Failed,
                        refusal.words_in(locale),
                        cx,
                    ))
                    .children(kit::start_recovery_button(
                        "menu-start-recovery",
                        refusal,
                        &self.state,
                        cx,
                    ))
                    .into_any_element(),
            );
        }
        if let Some(error) = daemon.panel_error_in(locale)
            && !matches!(
                agent_status,
                Some(AgentStartStatus::Stopped | AgentStartStatus::Outdated { .. })
            )
        {
            agent_attention.push(
                kit::status_line("agent-error", kit::StatusKind::Failed, error, cx)
                    .into_any_element(),
            );
        }
        attention.extend(agent_attention);
        attention.extend(journal_rows);
        attention.extend(asks);
        if let Some(recording) = recording {
            let session = recording.session_id.clone();
            let paused = recording.status == RecordingStatus::Paused;
            let session_busy = self.pending(Control::Session, Some(&session));
            if self.consent_reminder && self.consent_dismissed.as_deref() != Some(&session) {
                let shown = session.clone();
                attention.push(
                    kit::banner(
                        "consent-reminder",
                        kit::StatusKind::Info,
                        Role::Note,
                        "Let everyone know this meeting is being recorded.",
                        cx,
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "consent-actions-{session}-{paused}"
                            )))
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(self.settings_link(
                                "consent-settings",
                                SettingsPage::Recording,
                                cx,
                            ))
                            .child(
                                Button::new("consent-reminder-dismiss")
                                    .label("Dismiss")
                                    .small()
                                    .ghost()
                                    .self_start()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.consent_dismissed = Some(shown.clone());
                                        cx.notify();
                                    })),
                            ),
                    )
                    .into_any_element(),
                );
            }
            content = content
                .when(!compact, |header| header.children(self.saving_stack(cx)))
                .child(if compact {
                    self.compact_active_visor(&recording, cx).into_any_element()
                } else {
                    self.recording_visor(&recording, cx)
                        .child(self.capture_controls(&recording, cx))
                        .into_any_element()
                })
                .children(self.status_for(Control::Session, &session, cx))
                .children(self.status_for(Control::Discard, &session, cx))
                .when(compact, |header| {
                    header
                        .children(self.status_for(Control::AutoStop, &session, cx))
                        .children(self.status_for(Control::Note, &session, cx))
                })
                .when(!compact, |header| {
                    header
                        .child(
                            div()
                                .id("panel-title-row")
                                .debug_selector(|| "panel-title-row".into())
                                .role(Role::Group)
                                .aria_label("Recording title and actions")
                                .flex()
                                .flex_wrap()
                                .items_stretch()
                                .gap(SPACE_2)
                                .mx(SPACE_2)
                                .child(kit::focus_target(self.active_title(&recording, cx)))
                                .child(kit::focus_target(self.more_actions(
                                    &recording,
                                    session_busy,
                                    cx,
                                ))),
                        )
                        .child(div().mx(SPACE_2).child(daemon.meters().clone()))
                        .when(connected, |header| {
                            header.children(self.track_problems(&recording, cx))
                        })
                });
            let upper = content
                .flex_none()
                .when(!compact && self.tab == RecordingPanelTab::Details, |el| {
                    el.border_b_1().border_color(theme.border)
                });
            header = Some(if compact || live_page || scroll_details_together {
                // The enclosing scroll area reveals the focused control.
                upper
            } else {
                // Keep the thumb stationary while the recording controls scroll.
                div()
                    .id("panel-header-frame")
                    .relative()
                    .w_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .max_h(gpui::relative(0.38))
                    .child(
                        kit::scroll_y("panel-header-scroll")
                            .track_scroll(&self.header_scroll)
                            .debug_selector(|| "panel-header-scroll".into())
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .pr(kit::LIST_SCROLLBAR_GUTTER)
                            .child(upper),
                    )
                    .vertical_scrollbar(&self.header_scroll)
            });
            let details = self.tab == RecordingPanelTab::Details;
            content = div()
                .id(SharedString::from(format!(
                    "recording-panel-page-{session}-{paused}"
                )))
                .debug_selector(|| "recording-panel-page".into())
                .role(Role::Group)
                .aria_label(if details { "Details" } else { "Transcript" })
                .w_full()
                .min_h_0()
                .when(short || scroll_details_together, |el| el.flex_none())
                .when(live_page && !short, |el| el.flex_grow(1.).flex_shrink(0.))
                .when(!live_page && !scroll_details_together, |el| el.flex_1())
                .px_2()
                .pb(SPACE_2)
                .flex()
                .flex_col()
                .gap_2()
                .when(details, |el| {
                    el.when(!scroll_details_together, |el| {
                        el.pr(kit::LIST_SCROLLBAR_GUTTER)
                    })
                    .track_focus(&self.details_focus)
                });
            if !compact && details {
                content = content
                    .child(kit::focus_target(
                        Button::new("panel-back-to-transcript")
                            .label("Back to transcript")
                            .ghost()
                            .self_start()
                            .track_focus(&self.details_back_focus)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.hide_details(window, cx);
                            })),
                    ))
                    .child(
                        crate::ui::heading("panel-details-heading", "Details")
                            .debug_selector(|| "panel-details-heading".into()),
                    )
                    .child(crate::ui::subheading(
                        "panel-language-heading",
                        crate::i18n::t(crate::i18n::Key::CommonLanguage, cx),
                    ))
                    .child(kit::field(
                        "panel-language-label",
                        crate::i18n::t(crate::i18n::Key::CommonLanguage, cx),
                        None,
                        |label| {
                            let selected = self.shown_language(cx);
                            let shown = selected.to_owned();
                            let target = session.clone();
                            crate::ui::select::Picker::languages(
                                SharedString::from(format!("panel-language-{session}")),
                                label,
                                &self.preferred_languages,
                                selected,
                                cx,
                                move |this, value, window, cx| {
                                    this.set_language(&target, &shown, value, window, cx);
                                },
                            )
                            .disabled(!connected || self.pending(Control::Language, Some(&session)))
                        },
                        cx,
                    ))
                    .children(self.status_for(Control::Language, &session, cx));

                // People: attendance only; a voice is never learned here.
                content = content.child(self.participant_section(&recording, cx));

                content = content.child(crate::ui::subheading("panel-tags-heading", "Tags"));
                // Tags: chips with Remove, comma-separated additions.
                let tags_busy = self.pending(Control::Tag, Some(&session));
                let tags = self.shown_tags(cx);
                let tag_revision = self.tag_snapshots;
                content = content
                    .child(
                        div()
                            .id(SharedString::from(format!("panel-tags-{tag_revision}")))
                            .role(Role::List)
                            .aria_label("Recording tags")
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .children(tags.into_iter().map(|tag| {
                                let remove = tag.clone();
                                let target = session.clone();
                                kit::tag_chip(tag.clone(), cx).child(kit::focus_target(
                                    Button::new(format!("panel-tag-remove-{tag}"))
                                        .icon(crate::ui::icons::DISMISS)
                                        .accessibility_label(format!("Remove tag {tag}"))
                                        .xsmall()
                                        .tooltip(format!("Remove tag {tag}"))
                                        .disabled(tags_busy)
                                        .map(|button| disconnected_button(button, connected, cx))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.remove_tag(
                                                &target,
                                                &remove,
                                                tag_revision,
                                                window,
                                                cx,
                                            )
                                        })),
                                ))
                            })),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("recording-tag-draft-{session}")))
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                div().flex_1().flex_basis(gpui::rems(8.)).min_w_0().child(
                                    kit::focus_target(
                                        Input::new(&self.drafts.tag)
                                            .aria_label("Recording tags to add")
                                            .disabled(!connected),
                                    ),
                                ),
                            )
                            .child(kit::focus_target(
                                Button::new("panel-tag")
                                    .label("Add tags")
                                    .disabled(
                                        tags_busy
                                            || typed_tags(
                                                self.drafts.tag.read(cx).value().as_ref(),
                                            )
                                            .is_empty(),
                                    )
                                    .map(|button| disconnected_button(button, connected, cx))
                                    .on_click({
                                        let target = session.clone();
                                        cx.listener(move |this, _, window, cx| {
                                            this.submit_tags(&target, window, cx)
                                        })
                                    }),
                            )),
                    )
                    .children(self.status_for(Control::Tag, &session, cx))
                    .child(crate::ui::subheading(
                        "panel-auto-stop-heading",
                        "Automatic stop",
                    ))
                    .child(self.auto_stop_section(&recording, cx))
                    .child(
                        crate::ui::subheading("panel-capture-heading", "Capture")
                            .debug_selector(|| "panel-capture-heading".into()),
                    )
                    .child(self.capture_exclusion_section(cx))
                    .children(self.health_lines(&recording, false, cx))
                    .children(self.overlay_note.then(|| {
                        text_line(
                            "overlay-note",
                            Role::Status,
                            i18n::t_in(locale, Key::NotifyOverlayStandard),
                        )
                        .text_role(TextRole::Caption)
                    }))
                    .child(
                        crate::ui::subheading("panel-other-heading", "Other recordings")
                            .anchor_scroll(Some(self.other_recordings_anchor.clone())),
                    );
            } else if !compact {
                let empty = transcript_empty(connected, &model.preview);
                let announcement = |id, text: String, attention| {
                    kit::status_line(
                        id,
                        if attention {
                            kit::StatusKind::Attention
                        } else {
                            kit::StatusKind::Pending
                        },
                        text,
                        cx,
                    )
                    .text_role(TextRole::Caption)
                };
                let no_rows = self.transcript_rows.is_empty();
                // Whether a notice brought a control (a settings link, an
                // Undo): then the area is not a text region.
                let mut notice_controls = false;
                let mut notices = kit::scroll_y("panel-transcript-notices")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .flex_shrink(1.)
                    .min_h_0()
                    .max_h(gpui::rems(3.))
                    // Room inside the clipping card for the focus ring the
                    // area shows outside its edge when it is a text region.
                    .m(kit::RING_OUTSET);
                if !no_rows {
                    notices = notices.children(
                        if connected {
                            preview_notice(&model.preview)
                        } else {
                            Some(empty.clone())
                        }
                        .map(|text| {
                            announcement(
                                "live-preview",
                                text,
                                !connected
                                    || matches!(
                                        model.preview,
                                        PreviewState::Restarting { .. }
                                            | PreviewState::Unavailable { .. }
                                    ),
                            )
                        }),
                    );
                }
                if connected
                    && matches!(
                        model.preview,
                        PreviewState::Restarting {
                            reason: WorkerProblem::ModelMissing | WorkerProblem::InvalidSettings,
                            ..
                        } | PreviewState::Unavailable {
                            reason: WorkerProblem::ModelMissing | WorkerProblem::InvalidSettings
                        }
                    )
                {
                    notice_controls = true;
                    notices = notices.child(self.settings_link(
                        "preview-settings",
                        SettingsPage::SpeechModels,
                        cx,
                    ));
                }
                let missed = div()
                    .id("live-missed-strip")
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .flex_none()
                    .when_some(model.missed_updates, |row, dropped| {
                        row.child(announcement(
                            "live-missed",
                            missed_updates_notice().to_owned(),
                            false,
                        ))
                        .child(
                            text_line(
                                "live-missed-count",
                                Role::Label,
                                missed_updates_count(dropped),
                            )
                            .text_role(TextRole::Caption)
                            .whitespace_nowrap()
                            .flex_none(),
                        )
                    });
                notices = notices.when(model.missed_updates.is_some(), |el| el.child(missed));
                if connected {
                    notices = notices.children(identity_notice(&model.identity).map(|text| {
                        announcement(
                            "live-identity",
                            text,
                            matches!(
                                model.identity.status,
                                LiveIdentityStatus::Restarting { .. }
                                    | LiveIdentityStatus::Unavailable { .. }
                            ),
                        )
                    }));
                    let settings = match model.identity.status {
                        LiveIdentityStatus::Disabled => Some(SettingsPage::Recording),
                        LiveIdentityStatus::Restarting {
                            reason: WorkerProblem::ModelMissing,
                        }
                        | LiveIdentityStatus::Unavailable {
                            reason: WorkerProblem::ModelMissing,
                        } => Some(SettingsPage::SpeechModels),
                        LiveIdentityStatus::Restarting {
                            reason: WorkerProblem::InvalidSettings,
                        }
                        | LiveIdentityStatus::Unavailable {
                            reason: WorkerProblem::InvalidSettings,
                        } => Some(SettingsPage::SpeechAndVoices),
                        _ => None,
                    };
                    notice_controls |= settings.is_some();
                    notices = notices.children(
                        settings.map(|page| self.settings_link("identity-settings", page, cx)),
                    );
                }
                if let Some(turn) = self
                    .live_status_turn
                    .as_deref()
                    .filter(|turn| model.turn(turn).is_none())
                {
                    let status = self.status_line(&ControlKey::live(&session, turn), cx);
                    notice_controls |= status.is_some();
                    notices = notices.children(status);
                }
                if !notice_controls {
                    notices = notices.text_region("Transcript notices");
                }
                let show_jump = !self.following_visible && self.live_naming.is_none() && !no_rows;
                let jump_height = if show_jump {
                    kit::CONTROL_SM + SPACE_2 * 2.
                } else {
                    gpui::rems(0.)
                };
                content = content
                .child(kit::focus_target(
                    // The viewport and Speaking now share the transcript card, one Tab stop.
                    kit::desk_card("live-transcript", cx)
                        .debug_selector(|| "live-transcript".into())
                        .role(Role::List)
                        .aria_label("Live transcript")
                        .aria_keyshortcuts("ArrowUp ArrowDown Home End PageUp PageDown Enter N Backspace Delete Shift+F10 ContextMenu")
                        .track_focus(&self.transcript_focus.clone().tab_index(0).tab_stop(true))
                        .on_key_down(cx.listener(move |this, event, window, cx| {
                            this.transcript_key_down((rendered_revision, rendered_library), &dock_keys, event, window, cx);
                        }))
                        .relative()
                        .when(short, |el| el
                            .flex_none()
                            .min_h(gpui::rems(13.) + jump_height))
                        .when(!short, |el| el.flex_1().min_h(gpui::rems(9.) + jump_height))
                        .overflow_hidden()
                        .child(notices)
                        .child(div()
                        .id("live-transcript-viewport")
                        .debug_selector(|| "live-transcript-viewport".into())
                        .relative()
                        .flex_1()
                        .min_h_0()
                        // On a short page the card can grow with Speaking now
                        // and the notices. Leave a reading area for the rows.
                        .when(short, |el| el.min_h(gpui::rems(9.)))
                        .flex()
                        .flex_col()
                        .overflow_hidden()
                        .when(no_rows, |el| el.child(kit::scroll_y("live-transcript-empty-scroll").text_region("Live transcript status").size_full().child(
                            text_line(if matches!(model.preview, PreviewState::Loading { .. }) { "live-preview" } else { "live-transcript-empty" }, Role::Status, empty.clone())
                                .debug_selector(|| "live-transcript-status".into())
                                .w_full().min_w_0().px_4().py_2().text_center().text_role(TextRole::Caption)
                        )))
                        .when(!no_rows, |el| el.child(
                            // Cached GPUI subtrees do not rebuild their accessibility children.
                            if window.is_a11y_active() {
                                self.transcript_view.clone().into_any_element()
                            } else {
                                self.transcript_view.clone()
                                    .cached(StyleRefinement::default().size_full())
                                    .into_any_element()
                            },
                        )))
                        .when(show_jump, |card| {
                            card.child(
                                div().id("live-jump-footer")
                                    .debug_selector(|| "live-jump-footer".into())
                                    .flex().flex_none().justify_end().py(SPACE_2)
                                    // Keep the viewport and line anchor stable while
                                    // the menu temporarily takes the Jump action's place.
                                    .min_h(jump_height)
                                    .pr(kit::LIST_SCROLLBAR_GUTTER)
                                    .when(self.transcript_menu.is_none(), |footer| {
                                        footer.child(Button::new("live-show-latest").label("Jump to latest").small()
                                            .on_click(cx.listener(|this, _, _, cx| this.show_latest(cx))))
                                    }),
                            )
                        })
                        .children(speaking_now)))
                .children(people.map(|people| kit::focus_target(div().id("live-people-section").flex_none()
                    .child(people))))
                .when(connected, |el| el.children(self.docked_line_picker(window, cx)))
                .children(self.transcript_menu_layer(window));
                footer = Some(
                    self.recording_footer(&recording, connected, cx)
                        .into_any_element(),
                );
            }
        } else {
            if compact {
                let start_pending =
                    self.pending(Control::Start, None) || daemon.record_start_pending();
                let update_waiting = crate::menu::update_waiting(cx);
                let connecting = matches!(agent_status, Some(AgentStartStatus::Connecting));
                if connected {
                    if update_waiting {
                        attention.push(
                            kit::stack()
                                .child(kit::status_line(
                                    "panel-update-hold",
                                    kit::StatusKind::Attention,
                                    crate::views::update::RECORDING_HELD,
                                    cx,
                                ))
                                .child(
                                    Button::new("panel-open-updates")
                                        .label("Open update settings")
                                        .small()
                                        .outline()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.state.update(cx, |_, cx| {
                                                cx.emit(crate::state::AppEvent::OpenSettings(
                                                    Some(crate::state::SettingsPage::Updates),
                                                ));
                                            });
                                        })),
                                )
                                .into_any_element(),
                        );
                    }
                    let start_status = self.status_line(&ControlKey::new(Control::Start, None), cx);
                    if start_status.is_some() || self.start_refusal.is_some() {
                        attention.push(
                            kit::stack()
                                .children(start_status)
                                .children(self.start_refusal.as_ref().and_then(|refusal| {
                                    kit::start_recovery_button(
                                        "panel-start-recovery",
                                        refusal,
                                        &self.state,
                                        cx,
                                    )
                                }))
                                .into_any_element(),
                        );
                    }
                    if let (None, Some(stopped)) = self.idle_selection(model)
                        && let Some(retry_status) =
                            self.status_for(Control::Retry, &stopped.session_id, cx)
                    {
                        attention.push(retry_status);
                    }
                }
                content = content.child(self.compact_idle_visor(
                    connected,
                    connecting,
                    start_pending,
                    update_waiting,
                    cx,
                ));
            } else if connected {
                let (visor, has_primary) = self.new_idle_visor(cx);
                let start_pending =
                    self.pending(Control::Start, None) || daemon.record_start_pending();
                let update_waiting = crate::menu::update_waiting(cx);
                let start_words = if start_pending {
                    "Starting…"
                } else {
                    "Start recording"
                };
                let idle = model.stopped.is_empty() && model.saved.is_empty();
                content = content.child(visor)
                    .when(idle && model.detection_enabled, |el| el.child(text_line("panel-idle-detection", Role::Label,
                        "Start a recording here, or let BroScribe start one when a meeting app joins a call.")))
                    .child(div().flex().flex_wrap().gap_2()
                        .child(Button::new("panel-start").track_focus(&self.first_control)
                            // The record dot sits before the words.
                            .accessibility_label(start_words)
                            .child(kit::record_dot(!has_primary, start_pending || update_waiting, cx))
                            .child(start_words)
                            .when(has_primary, |button| button.outline())
                            .when(!has_primary, |button| kit::primary(button, start_pending || update_waiting, cx))
                            .tooltip_with_action("Start recording", &crate::menu::BeginRecording, None)
                            .disabled(start_pending || update_waiting)
                            .on_click(cx.listener(|this, _, window, cx| this.start_recording(window, cx))))
                        .child(Button::new("panel-library").label("Open library").ghost()
                            .on_click(cx.listener(|this, _, _, cx| this.open_library(cx)))))
                    .when(update_waiting, |el| el
                        .child(kit::status_line("panel-update-hold", kit::StatusKind::Attention,
                            crate::views::update::RECORDING_HELD, cx))
                        .child(Button::new("panel-open-updates").label("Open update settings").outline()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |_, cx| cx.emit(crate::state::AppEvent::OpenSettings(
                                    Some(crate::state::SettingsPage::Updates))));
                            }))))
                    .children(self.status_line(&ControlKey::new(Control::Start, None), cx))
                    .children(self.start_refusal.as_ref().and_then(|refusal| {
                        kit::start_recovery_button("panel-start-recovery", refusal, &self.state, cx)
                    }));
            } else {
                let connecting = matches!(agent_status, Some(AgentStartStatus::Connecting));
                content = content.child(visor(
                    if connecting {
                        kit::Face::Waiting
                    } else {
                        kit::Face::Failed
                    },
                    if connecting {
                        "Connecting…"
                    } else {
                        "Not connected"
                    },
                    false,
                    None,
                    None,
                    cx,
                ));
            }
            header = Some(
                content
                    .flex_none()
                    .when(!compact, |el| el.border_b_1().border_color(theme.border)),
            );
            content = div()
                .id("panel-idle-body")
                .w_full()
                .px_4()
                .py_2()
                .flex()
                .flex_col()
                .gap_2()
                .child(crate::ui::heading("panel-recordings", "Recordings"))
                .when(model.stopped.is_empty() && model.saved.is_empty(), |el| {
                    el.child(text_line(
                        "panel-empty",
                        Role::Label,
                        "Recordings you make appear here until they’re saved.",
                    ))
                });
        }
        if !compact && !active && self.has_unsent_drafts(cx) {
            let note = self.drafts.note.read(cx).value().trim().to_owned();
            let tags = self.drafts.tag.read(cx).value().trim().to_owned();
            let participant = self.participant_query(cx).trim();
            content = content
                .child(crate::ui::heading("unsent-drafts", "Unsent drafts"))
                .when(!note.is_empty(), |el| {
                    el.child(text_line(
                        "unsent-note",
                        Role::Label,
                        format!("Note: {note}"),
                    ))
                })
                .when(!tags.is_empty(), |el| {
                    el.child(text_line(
                        "unsent-tags",
                        Role::Label,
                        format!("Tags: {tags}"),
                    ))
                })
                .when(!participant.is_empty(), |el| {
                    el.child(text_line(
                        "unsent-participant",
                        Role::Label,
                        format!("Participant search: {participant}"),
                    ))
                })
                .child(
                    Button::new("clear-unsent-drafts")
                        .label("Clear drafts")
                        .self_start()
                        .on_click(
                            cx.listener(|this, _, window, cx| this.clear_unsent_drafts(window, cx)),
                        ),
                );
        }
        if self.overlay_warning {
            attention.push(
                kit::banner(
                    "overlay-warning",
                    kit::StatusKind::Attention,
                    Role::Alert,
                    i18n::t_in(locale, Key::NotifyOverlayBody),
                    cx,
                )
                .into_any_element(),
            );
        }
        let content = (!compact).then(|| {
            let content = content.when(!active, |el| el.flex_1().min_h_0()).when(
                !active || self.tab == RecordingPanelTab::Details,
                |el| {
                    el.children(informational)
                        .children(self.stopped_rows(cx).into_iter().map(kit::focus_target))
                        .children(self.unlisted_statuses(cx))
                },
            );
            let scrolls = !active || (details_page && !scroll_details_together);
            let area = kit::ScrollArea::from_div(content).scrolls(scrolls);
            if scrolls {
                area.track_scroll(&self.details_scroll)
            } else {
                area
            }
        });
        // Where the window system leaves decorations to the app: the
        // title, which moves the window, and Close, never minimise
        // (design §4).
        let panel = cx.weak_entity();
        let restore_size = self.compact_height.is_some();
        if !compact
            && (restore_size || window.viewport_size().height < px(crate::ui_state::PANEL_MIN.1))
        {
            window.defer(cx, move |window, cx| {
                let _ = panel.update(cx, |panel, cx| panel.size_for_layout(px(0.), window, cx));
            });
        }
        let theme = cx.theme();
        let root = div()
            .id("recording-panel")
            .role(Role::Main)
            .aria_label("Recording controls")
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.popover)
            .text_color(theme.foreground)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if this.tab == RecordingPanelTab::Details
                    && this.model(cx).active_session().is_some()
                    && this.details_focus.contains_focused(window, cx)
                    && event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.modified()
                {
                    this.hide_details(window, cx);
                    cx.stop_propagation();
                    return;
                }
                if event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.modified()
                    && !this.has_unsent_drafts(cx)
                    && this
                        .titles
                        .keys()
                        .all(|session| this.title_draft(session, cx).is_none())
                    && this.live_naming.is_none()
                    && !this.roster_open
                    && this.more_menu.is_none()
                    && this.discard_confirm.is_none()
                    && this.delete.is_none()
                    && this.transcript_menu.is_none()
                    && this.return_overlay_focus(window)
                {
                    cx.stop_propagation();
                }
            }))
            .debug_selector(|| "recording-panel".into())
            .when(!compact, |el| {
                el.on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                    crate::views::import_sheet::ImportRuns::request_dialog(
                        crate::views::import_sheet::dropped_paths(paths),
                        cx,
                    );
                    this.state
                        .update(cx, |_, cx| cx.emit(crate::state::AppEvent::OpenMainWindow));
                }))
            });
        // The compact panel scrolls as a whole.
        let root = kit::ScrollArea::from_div(root).scrolls(compact);
        let attention = (!attention.is_empty()).then(|| {
            let colours = crate::ui::brand::brand(cx);
            let card = kit::scroll_y("panel-attention")
                .scrolls(!compact && !live_page && !scroll_details_together)
                .debug_selector(|| "panel-attention".into())
                .role(Role::Group)
                .aria_label("Needs attention")
                .flex()
                .flex_col()
                .flex_none()
                .gap(SPACE_2)
                .when_else(
                    compact,
                    |el| {
                        el.px(kit::SPACE_3)
                            .py(SPACE_2)
                            .rounded(kit::RADIUS_CARD)
                            .bg(colours.visor)
                            .text_color(colours.visor_foreground)
                            .border_1()
                            .border_color(colours.visor_rim)
                            .shadow(colours.card_shadow())
                    },
                    |el| {
                        el.px_4()
                            .py(SPACE_2)
                            .border_b_1()
                            .border_color(theme.border)
                            .when(!live_page && !scroll_details_together, |el| {
                                el.max_h(gpui::relative(0.3))
                            })
                    },
                )
                .child(
                    crate::ui::heading("panel-attention-heading", "Needs attention")
                        .text_role(TextRole::Label),
                )
                .children(attention);
            if compact {
                div()
                    .flex_none()
                    .px(SPACE_2)
                    .pb(SPACE_2)
                    .child(card)
                    .into_any_element()
            } else {
                card.into_any_element()
            }
        });
        let root = if compact {
            let panel = cx.weak_entity();
            root.child(
                div()
                    .w_full()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .on_children_prepainted(move |bounds, window, cx| {
                        let chrome =
                            crate::ui::chrome::panel_chrome_height(window) + kit::RING_OUTSET * 2.;
                        let height = bounds
                            .iter()
                            .fold(chrome, |height, bounds| height + bounds.size.height);
                        let panel = panel.clone();
                        window.defer(cx, move |window, cx| {
                            let _ = panel
                                .update(cx, |panel, cx| panel.size_for_layout(height, window, cx));
                        });
                    })
                    .children(command_notice)
                    .children(header)
                    .children(attention),
            )
        } else if live_page || scroll_details_together {
            // On a short page the note controls follow the roster inside the
            // scroll area. At regular heights they stay at the window edge.
            let scrolling_footer = if short { footer.take() } else { None };
            let (id, scroll) = if scroll_details_together {
                ("recording-details-scroll", &self.details_scroll)
            } else {
                ("live-page-scroll", &self.live_scroll)
            };
            root.children(command_notice).child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        kit::scroll_y(id)
                            .track_scroll(scroll)
                            .debug_selector(move || id.into())
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .pr(kit::LIST_SCROLLBAR_GUTTER)
                            .children(header.map(kit::focus_target))
                            .children(attention.map(kit::focus_target))
                            .children(content)
                            .children(scrolling_footer.map(kit::focus_context)),
                    )
                    .vertical_scrollbar(scroll),
            )
        } else {
            root.children(command_notice)
                .children(header)
                .children(attention)
                .children(content.map(|content| {
                    if details_page {
                        div()
                            .relative()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_h_0()
                            .child(content)
                            .vertical_scrollbar(&self.details_scroll)
                            .into_any_element()
                    } else {
                        content.into_any_element()
                    }
                }))
        }
        .children(footer);
        crate::ui::chrome::framed_panel(WINDOW_TITLE, root, window)
    }
}
