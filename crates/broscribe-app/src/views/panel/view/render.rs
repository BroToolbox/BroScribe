//! Recording panel layout and transcript rendering.

use super::*;
use gpui::assets::IconName;
use gpui::base::Selectable as _;
use gpui::component::button::ButtonCustomVariant;
use kit::{DialogBody as _, SPACE_1, SPACE_2};

const DISCARD_WAITING: Key = Key::PanelLiveDiscardWaiting;

/// Compact floating-pill level bars driven directly by `LiveMeters`.
pub(in crate::views::panel) struct CompactLiveMeters {
    meters: Entity<crate::daemon::LiveMeters>,
    /// The Live visor names each track beside its bars (Me, Others).
    labelled: bool,
    _subscription: Subscription,
}

impl CompactLiveMeters {
    pub(super) fn new(meters: Entity<crate::daemon::LiveMeters>, cx: &mut Context<Self>) -> Self {
        let _subscription = cx.observe(&meters, |_, _, cx| cx.notify());
        Self {
            meters,
            labelled: false,
            _subscription,
        }
    }

    /// Stacked bars with the track names shown, for the Live visor.
    pub(super) fn labelled(
        meters: Entity<crate::daemon::LiveMeters>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            labelled: true,
            ..Self::new(meters, cx)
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
                kit::Track::Me => i18n::t(Key::PeopleListMe, cx),
                kit::Track::Others => i18n::t(Key::MeterOthers, cx),
            };
            let dbfs = if state == kit::MeterState::Recording {
                f32::from(dbfs).clamp(-60., 0.)
            } else {
                -60.
            };
            let (_, has_sound) = kit::meter_readout(dbfs);
            let activity = i18n::t(
                match state {
                    kit::MeterState::Recording => Key::MeterRecording,
                    kit::MeterState::Paused => Key::MeterPaused,
                    kit::MeterState::Retrying => Key::MeterRetrying,
                    kit::MeterState::NoAccess => Key::MeterNoAccess,
                    kit::MeterState::Unknown => Key::MeterUnknown,
                    kit::MeterState::Disconnected => Key::MeterDisconnected,
                },
                cx,
            );
            let words = if state == kit::MeterState::Recording {
                let sound = i18n::t(
                    if has_sound {
                        Key::MeterSound
                    } else {
                        Key::MeterSilent
                    },
                    cx,
                );
                i18n::fmt(
                    Key::MeterLevel,
                    &[("track", label), ("state", activity), ("sound", sound)],
                    cx,
                )
            } else {
                i18n::fmt(
                    Key::MeterStatus,
                    &[("track", label), ("state", activity)],
                    cx,
                )
            };
            let fraction = if state == kit::MeterState::Recording {
                kit::meter_fraction(dbfs)
            } else {
                0.0
            };
            let bars = div()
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
                }));
            // The meter is named by its words; the visible name is decoration.
            div()
                .flex()
                .items_center()
                .gap(SPACE_2)
                .when(self.labelled, |row| {
                    row.child(
                        div()
                            .min_w(gpui::rems(3.))
                            .text_role(TextRole::Caption)
                            .text_color(colours.visor_accent)
                            .child(label),
                    )
                })
                .child(bars)
        };
        div()
            .id("compact-audio-levels")
            .debug_selector(|| "compact-audio-levels".into())
            .role(Role::Group)
            .aria_label(i18n::t(Key::PanelLiveAudioLevels, cx))
            .flex()
            .when_else(
                self.labelled,
                |el| el.flex_col().items_start(),
                |el| el.flex_wrap().items_center(),
            )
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

fn transcript_empty(locale: Locale, connected: bool, preview: &PreviewState) -> String {
    if !connected {
        return i18n::t_in(locale, Key::PanelLiveEmptyDisconnected).into();
    }
    match preview {
        PreviewState::Off => i18n::t_in(locale, Key::PanelLiveEmptyOff).into(),
        _ => preview_notice_in(locale, preview)
            .unwrap_or_else(|| i18n::t_in(locale, Key::PanelLiveEmptyListening).into()),
    }
}

pub(super) fn visor(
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
        .aria_label(i18n::t(Key::PanelLiveRecordingState, cx))
        .child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .justify_center()
                .gap_x(SPACE_2)
                .gap_y(kit::SPACE_HALF)
                .flex_basis(gpui::rems(if keep_title_together { 15. } else { 11. }))
                .flex_grow(1.)
                .min_w_0()
                .max_w_full()
                .child(kit::visor_face(face, cx))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        // Give the words their own line below the face before
                        // a narrow panel has to split the recording state.
                        .flex_basis(gpui::rems(6.5))
                        .flex_grow(1.)
                        .min_w_0()
                        .max_w_full()
                        .gap(kit::SPACE_HALF)
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .gap_x(SPACE_1)
                                .min_w_0()
                                .max_w_full()
                                .when(face == kit::Face::Recording, |row| {
                                    row.text_color(crate::ui::brand::brand(cx).visor_recording)
                                })
                                .child(
                                    text_line("visor-state", Role::Status, state)
                                        .min_w_0()
                                        .max_w_full()
                                        .whitespace_normal()
                                        .debug_selector(|| "visor-state".into()),
                                )
                                .when_some(trailing, |row, (separator, value)| {
                                    // Keep the separator with its timer even when
                                    // a long translation pushes both below the state.
                                    row.child(
                                        div()
                                            .flex()
                                            .gap_x(SPACE_1)
                                            .min_w_0()
                                            .max_w_full()
                                            .whitespace_normal()
                                            .when(!separator.is_empty(), |el| el.child(separator))
                                            .child(div().min_w_0().child(value)),
                                    )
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

fn recording_facts(locale: Locale, recording: &RecordingState) -> String {
    let app = recording
        .auto_stop
        .as_ref()
        .and_then(|status| status.app.as_ref())
        .map(|app| app.app_name.as_str())
        .or(recording.app.as_deref())
        .filter(|app| !app.trim().is_empty());
    i18n::fmt_in(
        locale,
        Key::PanelLiveRecordingFacts,
        &[
            (
                "app",
                app.unwrap_or_else(|| i18n::t_in(locale, Key::MenuTopRecording)),
            ),
            (
                "time",
                &crate::ui::format::local_time_in(locale, &recording.started_at),
            ),
        ],
    )
}

const DISCONNECTED_CONTROL: Key = Key::PanelLiveDisconnected;

fn disconnected_button(button: Button, connected: bool, cx: &App) -> Button {
    button.when(!connected, |button| {
        kit::disable_with_reason(button, true, i18n::t(DISCONNECTED_CONTROL, cx), cx)
    })
}

fn saved_words(locale: Locale, count: usize) -> String {
    if count == 0 {
        i18n::t_in(locale, Key::PanelLiveSaved).into()
    } else {
        i18n::plural_in(locale, i18n::PluralKey::PanelLiveSavedReview, count as u64)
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

    pub(super) fn track_problems(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        use gpui::component::popover::Popover;
        let locale = i18n::locale(cx);
        let model = self.model(cx);
        let mut problems = Vec::new();
        for track in [Track::Mic, Track::System] {
            let index = track.index();
            use TrackCaptureState::*;
            let capture = model.track_capture(recording, track);
            let dropped = capture.dropped_frames;
            let (summary, alert) = match capture.state {
                NoAccess if recording.status == RecordingStatus::Paused => {
                    (Key::PanelLiveSilenceOnResume, true)
                }
                NoAccess => (Key::PanelLiveSilence, true),
                Restarting | Waiting => (Key::PanelLiveRetryingDevice, true),
                Unknown => (Key::MeterUnknown, true),
                Capturing if capture.resumed.is_some() => (Key::PanelLiveAudioBack, false),
                Capturing if dropped > 0 => (Key::PanelLiveAudioLost, false),
                Capturing => continue,
            };
            let words = format!(
                "{} · {}",
                track_label_in(locale, track),
                i18n::t_in(locale, summary)
            );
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
                Restarting | Waiting | Unknown => {
                    Some(track_capture_text_in(locale, track, capture.state).0)
                }
                Capturing => capture
                    .resumed
                    .map(|warning| capture_warning_text_in(locale, warning)),
                NoAccess => None,
            };
            problems.push(
                div()
                    .id(("track-notice", index))
                    .when(alert, |line| line.spoken(Role::Alert, words.clone()))
                    .child(
                        Popover::new(("track-explanation", index))
                            .trigger(
                                kit::wrapping_action(
                                    Button::new(("track-problem", index))
                                        .dropdown_caret(true)
                                        .small()
                                        .ghost(),
                                    words.clone(),
                                    kit::CONTROL_SM,
                                )
                                .accessibility_label(i18n::fmt_in(
                                    locale,
                                    Key::PanelLiveShowTrackDetails,
                                    &[("status", &words)],
                                )),
                            )
                            .content(kit::layered(
                                "track-explanation-layer",
                                i18n::t_in(locale, Key::PanelLiveTrackDetails),
                                move |_, window, cx| {
                                    let state_for_settings = state.clone();
                                    let width = (window.rem_size() * 18.)
                                        .min(window.viewport_size().width - window.rem_size() * 3.);
                                    kit::stack()
                                        .w(width)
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
                                                i18n::plural(
                                                    i18n::PluralKey::PanelLiveDroppedFrames,
                                                    dropped,
                                                    cx,
                                                ),
                                            ))
                                        })
                                        .child(
                                            kit::wrapping_action(
                                                Button::new("track-recording-settings")
                                                    .small()
                                                    .ghost(),
                                                i18n::t(Key::RecordRecoveryRecording, cx),
                                                kit::CONTROL_SM,
                                            )
                                            .on_click(
                                                move |_, _, cx| {
                                                    state_for_settings.update(cx, |_, cx| {
                                                        cx.emit(AppEvent::OpenSettings(Some(
                                                            SettingsPage::Recording,
                                                        )))
                                                    });
                                                },
                                            ),
                                        )
                                },
                            )),
                    )
                    .into_any_element(),
            );
        }
        problems
    }

    pub(super) fn active_title(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> AnyElement {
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
                .accessibility_label(i18n::fmt(
                    Key::PanelLiveRenameTitle,
                    &[("title", title)],
                    cx,
                ))
                .ghost()
                .h_auto()
                .min_h(kit::CONTROL_SM)
                .px_1()
                .justify_start()
                .min_w_0()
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
            recording_facts(i18n::locale(cx), recording),
        )
        .debug_selector(|| "panel-recording-facts".into())
        .text_role(TextRole::Caption)
        .text_color(cx.theme().muted_foreground)
        .whitespace_normal()
        .max_w_full()
        .min_w_0();
        div()
            .id(SharedString::from(format!(
                "active-title-{session}-{paused}"
            )))
            .flex()
            .flex_col()
            // Let More wrap instead of squeezing the title into a few letters.
            .flex_basis(gpui::rems(10.))
            .flex_grow(1.)
            .max_w_full()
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

    pub(super) fn capture_controls(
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
            Some(i18n::t(DISCONNECTED_CONTROL, cx).into())
        } else if busy {
            Some(i18n::t(Key::PanelLiveWaitControl, cx).into())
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
            (i18n::t(Key::RecordActionResume, cx), SessionCommand::Resume)
        } else {
            (i18n::t(Key::RecordActionPause, cx), SessionCommand::Pause)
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
                i18n::t(Key::RecordActionStopAndSave, cx),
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
                label: i18n::t(Key::PanelLiveExpandView, cx),
                tooltip: i18n::t(Key::DeleteOpenControls, cx),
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

    pub(super) fn bookmark_button(
        &self,
        session: &str,
        connected: bool,
        compact: bool,
        cx: &Context<Self>,
    ) -> Button {
        let target = session.to_owned();
        kit::design_button(
            "panel-bookmark",
            i18n::t(Key::MeetingLineBookmark, cx),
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
                disabled_reason: (!connected).then(|| i18n::t(DISCONNECTED_CONTROL, cx).into()),
                ..Default::default()
            },
            cx,
            move |this, window, cx| this.bookmark_for(&target, compact, window, cx),
        )
        .debug_selector(|| "panel-bookmark".into())
        .tooltip_with_action(
            if compact {
                i18n::t(Key::PanelLiveMarkMoment, cx)
            } else {
                i18n::t(Key::PanelLiveMarkNote, cx)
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
            .aria_label(i18n::t(Key::PanelLiveNotesBookmarks, cx))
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
                    i18n::fmt(
                        Key::PanelLiveNoteAt,
                        &[("time", &format_clock(elapsed))],
                        cx,
                    ),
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
                                    .aria_label(i18n::t(Key::MeetingLineNote, cx))
                                    .disabled(!connected),
                            ),
                    )
                    .child(self.bookmark_button(session, connected, false, cx)),
            )
            .children(self.status_for(Control::Note, session, cx))
    }

    fn saving_stack(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        let locale = i18n::locale(cx);
        let model = self.model(cx);
        let issues_by_session: std::collections::HashMap<&str, &broscribe_ipc::JournalIssue> =
            model
                .journal_issues
                .iter()
                .map(|issue| (issue.session_id.as_str(), issue))
                .collect();
        // Keep the current controls reachable if several jobs are outstanding.
        if model.stopped.len() > 1 {
            let total = crate::ui::format::integer_in(locale, model.stopped.len());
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
                    i18n::fmt_plural_in(
                        locale,
                        i18n::PluralKey::PanelLiveOtherFailed,
                        failed as u64,
                        &[("total", &total)],
                    ),
                )
            } else if attention > 0 {
                (
                    kit::Face::Attention,
                    i18n::fmt_plural_in(
                        locale,
                        i18n::PluralKey::RecordSavingOtherAttention,
                        attention as u64,
                        &[("total", &total)],
                    ),
                )
            } else {
                (
                    kit::Face::Working,
                    i18n::fmt_in(locale, Key::PanelLiveOtherSaving, &[("count", &total)]),
                )
            };
            return vec![
                kit::visor_status(
                    "other-recordings-summary",
                    face,
                    Some(words.into()),
                    None,
                    [Button::new("show-other")
                        .label(i18n::t_in(locale, Key::PanelLiveShow))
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
                            .label(i18n::t_in(locale, Key::PanelLiveShowDetails))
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
                    Some(
                        meeting_title_in(locale, entry.title.as_deref())
                            .to_owned()
                            .into(),
                    ),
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
                    .and_then(|value| crate::ui::format::progress_percent_in(locale, value))
                    .map_or_else(
                        || i18n::t_in(locale, Key::RecordSavingTranscribingEllipsis).into(),
                        |percent| {
                            i18n::fmt_in(
                                locale,
                                Key::RecordSavingTranscribingPercent,
                                &[("percent", &percent)],
                            )
                        },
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
            (
                kit::Face::Attention,
                i18n::t(Key::PanelLiveDiscardCleanupAttention, cx).into(),
            )
        } else if self.discard_waiting(&entry.session_id, cx) {
            (kit::Face::Waiting, i18n::t(DISCARD_WAITING, cx).into())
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
                .child(kit::focus_target(
                    Switch::new("hide-from-sharing")
                        .label(i18n::t(Key::PanelLiveHideSharing, cx))
                        .checked(excluded)
                        .disabled(self.exclusion_pending)
                        .on_change(cx.listener(|this, checked, window, cx| {
                            this.change_capture_exclusion(*checked, window, cx)
                        })),
                ))
                .child(
                    text_line(
                        "capture-exclusion-caption",
                        Role::Label,
                        i18n::t(Key::PanelLiveHideCaption, cx),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
                );
        } else {
            section = section.child(
                text_line(
                    "capture-exclusion",
                    Role::Status,
                    i18n::t(Key::PanelLiveHideUnavailable, cx),
                )
                .debug_selector(|| "capture-exclusion".into())
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground),
            );
        }
        section.children(self.exclusion_error.as_ref().map(|error| {
            kit::status_line(
                "capture-exclusion-error",
                kit::StatusKind::Attention,
                error.text_in(i18n::locale(cx)),
                cx,
            )
        }))
    }

    pub(super) fn compact_button(&self, label: &'static str, cx: &Context<Self>) -> Button {
        kit::wrapping_action(
            Button::new("panel-compact").small().ghost(),
            label,
            kit::CONTROL_SM,
        )
        .track_focus(&self.compact_focus)
        .on_click(cx.listener(|this, _, window, cx| {
            this.change_compact_mode(window, cx);
        }))
    }

    /// What needs attention, in the order the recording window lists it, and the
    /// informational notices and agent status it shows elsewhere. Shared with the
    /// Live view.
    pub(super) fn attention_items(
        &self,
        journal_rows: Vec<AnyElement>,
        compact: bool,
        cx: &Context<Self>,
    ) -> (Vec<AnyElement>, Vec<AnyElement>, Option<AgentStartStatus>) {
        let locale = i18n::locale(cx);
        let daemon = self.daemon.read(cx);
        let model = &daemon.panel;
        let connected = daemon.connected;
        let recording = model.recording.as_ref();
        let active = recording.is_some();
        let mut attention = Vec::new();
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
            if compact {
                attention.extend(
                    self.health_lines(recording, true, cx)
                        .into_iter()
                        .map(IntoElement::into_any_element),
                );
            } else {
                if let Some(status) = &recording.auto_stop
                    && let Some(pending) = &status.pending
                {
                    attention.push(
                        kit::status_line_role(
                            "auto-stop-pending",
                            kit::StatusKind::Attention,
                            Role::Alert,
                            Self::auto_stop_alert(locale, status, pending.reason),
                            cx,
                        )
                        .into_any_element(),
                    );
                    attention.extend(self.status_for(Control::AutoStop, &recording.session_id, cx));
                }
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
                            capture_warning_text_in(locale, &CaptureWarning::PreviewUnavailable),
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
                            .map(|button| {
                                kit::wrapping_action(
                                    button,
                                    action.label_in(locale, false),
                                    kit::CONTROL_SM,
                                )
                            })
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
            if self.consent_reminder && self.consent_dismissed.as_deref() != Some(&session) {
                let shown = session.clone();
                attention.push(
                    kit::banner(
                        "consent-reminder",
                        kit::StatusKind::Info,
                        Role::Note,
                        i18n::t_in(locale, Key::PanelControlsConsent),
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
                                    .label(i18n::t(Key::CommonDismiss, cx))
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
        }
        (attention, informational, agent_status)
    }

    /// The live transcript card: notices, rows (or their status), Show latest and
    /// Speaking now, one Tab stop. Shared by the recording window and the Live view.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn transcript_card(
        &self,
        session: &str,
        short: bool,
        rendered: (u64, Option<u64>),
        dock_keys: dock_view::DockKeys,
        speaking_now: Option<AnyElement>,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let locale = i18n::locale(cx);
        let daemon = self.daemon.read(cx);
        let model = &daemon.panel;
        let connected = daemon.connected;
        let (rendered_revision, rendered_library) = rendered;
        let empty = transcript_empty(locale, connected, &model.preview);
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
                    preview_notice_in(locale, &model.preview)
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
                                PreviewState::Restarting { .. } | PreviewState::Unavailable { .. }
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
                    missed_updates_notice_in(locale).to_owned(),
                    false,
                ))
                .child(
                    text_line(
                        "live-missed-count",
                        Role::Label,
                        missed_updates_count_in(locale, dropped),
                    )
                    .text_role(TextRole::Caption)
                    .whitespace_nowrap()
                    .flex_none(),
                )
            });
        notices = notices.when(model.missed_updates.is_some(), |el| el.child(missed));
        if connected {
            notices = notices.children(identity_notice_in(locale, &model.identity).map(|text| {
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
            notices = notices
                .children(settings.map(|page| self.settings_link("identity-settings", page, cx)));
        }
        if let Some(turn) = self
            .live_status_turn
            .as_deref()
            .filter(|turn| model.turn(turn).is_none())
        {
            let status = self.status_line(&ControlKey::live(session, turn), cx);
            notice_controls |= status.is_some();
            notices = notices.children(status);
        }
        if !notice_controls {
            notices = notices.text_region(i18n::t_in(locale, Key::PanelControlsNotices));
        }
        let show_jump = !self.following_visible && self.live_naming.is_none() && !no_rows;
        let jump_height = if show_jump {
            kit::CONTROL_SM + SPACE_2 * 2.
        } else {
            gpui::rems(0.)
        };
        kit::focus_target(
            // The viewport and Speaking now share the transcript card, one Tab stop.
            kit::desk_card("live-transcript", cx)
                .debug_selector(|| "live-transcript".into())
                .role(Role::List)
                .aria_label(i18n::t_in(locale, Key::PanelControlsLive))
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
                .when(no_rows, |el| el.child(kit::scroll_y("live-transcript-empty-scroll").text_region(i18n::t_in(locale, Key::PanelControlsLiveStatus)).size_full().child(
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
                                footer.child(Button::new("live-show-latest").map(|button| kit::wrapping_action(button, i18n::t_in(locale, Key::PanelControlsLatest), kit::CONTROL_SM)).small()
                                    .on_click(cx.listener(|this, _, _, cx| this.show_latest(cx))))
                            }),
                    )
                })
                .children(speaking_now))
        .into_any_element()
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
        let locale = i18n::locale(cx);
        let selected = |row: &TranscriptRow| row.selected || row.naming;
        self.transcript_rows
            .get(ix)
            .and_then(|row| match &row.key {
                RowKey::Turn(id) => model
                    .turn(id)
                    .map(|turn| self.live_row(turn, row, window, cx)),
                RowKey::Line(number) => model.line(*number).map(|line| {
                    let row_selected = selected(row);
                    let (time, speaker, badge, text, spoken) = line.presentation_in(locale);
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
                    let track = track_label_in(locale, pause_track(pause)?);
                    let start = format_clock(pause.from_s);
                    let from = crate::ui::format::spoken_position_in(locale, pause.from_s);
                    let (time, spoken) = match pause.to_s {
                        Some(end) => (
                            format!("{start}–{}", format_clock(end)),
                            i18n::fmt_in(
                                locale,
                                Key::PanelLivePausedFrom,
                                &[
                                    ("track", track),
                                    ("from", &from),
                                    ("to", &crate::ui::format::spoken_position_in(locale, end)),
                                ],
                            ),
                        ),
                        None => (
                            start,
                            i18n::fmt_in(
                                locale,
                                Key::PanelLivePausedAt,
                                &[("track", track), ("from", &from)],
                            ),
                        ),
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
                        .child(Self::transcript_body().text_role(TextRole::Caption).child(
                            i18n::fmt_in(locale, Key::PanelLivePaused, &[("track", track)]),
                        ))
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
                        let kind = mark_label_in(locale, mark.kind);
                        let position = crate::ui::format::spoken_position_in(locale, mark.at_s);
                        let label = if mark.text.is_empty() {
                            i18n::fmt_in(
                                locale,
                                Key::PanelLiveMarkAt,
                                &[("kind", kind), ("position", &position)],
                            )
                        } else {
                            i18n::fmt_in(
                                locale,
                                Key::PanelLiveMarkText,
                                &[
                                    ("kind", kind),
                                    ("position", &position),
                                    ("text", &mark.text),
                                ],
                            )
                        };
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
            .flex_wrap()
            .gap_x(SPACE_2)
            .gap_y(kit::SPACE_HALF)
            .min_w_0()
            .py(SPACE_1)
            .text_role(TextRole::Reading)
    }

    pub(in crate::views::panel) fn transcript_time(
        time: String,
        selected: bool,
        cx: &App,
    ) -> gpui::Div {
        // Keep short clocks aligned, but let hour-long timestamps and
        // pause ranges take the space they need before the body wraps.
        crate::ui::type_scale::tabular(div())
            .min_w(gpui::rems(2.75))
            .max_w_full()
            .flex_none()
            .whitespace_normal()
            .font_family(cx.theme().mono_font_family.clone())
            .text_role(TextRole::Mono)
            .text_color(kit::row_metadata_colour(selected, cx))
            .child(time)
    }

    fn transcript_body() -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .flex_basis(gpui::rems(8.))
            .flex_grow(1.)
            .max_w_full()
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
                let mut row =
                    kit::stack()
                        .w_full()
                        .flex_none()
                        .items_stretch()
                        .child(kit::status_line(
                            SharedString::from(format!("journal-issue-{session}")),
                            kit::StatusKind::Attention,
                            i18n::fmt_in(
                                locale,
                                Key::PanelLiveJournalIssue,
                                &[("session", &session), ("issue", words)],
                            ),
                            cx,
                        ));
                if unknown {
                    let enabled = self.can_resolve_journal_issue(&session, cx);
                    let library_revision = self.library_link_revision(cx);
                    let actions = [
                        (JournalResolution::Adopt, Key::PanelJournalSave),
                        (JournalResolution::Discard, Key::ActivityDiscardConfirm),
                    ]
                    .map(|(resolution, label)| {
                        let session = session.clone();
                        let id = SharedString::from(match resolution {
                            JournalResolution::Adopt => format!("legacy-journal-save-{session}"),
                            JournalResolution::Discard => {
                                format!("legacy-journal-discard-{session}")
                            }
                        });
                        let opener = window
                            .use_keyed_state(id.clone(), cx, |_, cx| cx.focus_handle())
                            .read(cx)
                            .clone();
                        let focus = opener.clone();
                        kit::wrapping_action(
                            Button::new(id).small(),
                            i18n::t_in(locale, label),
                            kit::CONTROL_SM,
                        )
                        .when(resolution == JournalResolution::Discard, |button| {
                            button.danger().outline()
                        })
                        .track_focus(&opener)
                        .map(|button| kit::disable_action(button, !enabled, cx))
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.present_journal_resolution(
                                    session.clone(),
                                    library_revision,
                                    resolution,
                                    focus.clone(),
                                    window,
                                    cx,
                                );
                            },
                        ))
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
        let locale = i18n::locale(cx);
        let actions = self.live_row_actions(locale, turn);
        let badge = if state.naming {
            (
                kit::BadgeTone::Neutral,
                i18n::t_in(locale, Key::ReviewNaming).into(),
            )
        } else {
            let tone = match turn.status {
                LiveTurnStatus::Named => kit::BadgeTone::Strong,
                LiveTurnStatus::Suggested => kit::BadgeTone::Suggested,
                LiveTurnStatus::Voice => kit::BadgeTone::Outline,
                // Undecided lines are warning-soft with the attention mark.
                LiveTurnStatus::Unresolved => kit::BadgeTone::Attention,
                LiveTurnStatus::Preview => kit::BadgeTone::Outline,
            };
            (tone, turn_badge_in(locale, turn))
        };
        let row_selected = state.selected || state.naming;
        let head = Self::transcript_meta(
            Some(
                turn_qualifier_in(locale, turn)
                    .unwrap_or_else(|| track_label_in(locale, turn.track).to_owned()),
            ),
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
                    .gap_x(SPACE_2)
                    .gap_y(SPACE_1)
                    .ml_auto()
                    .min_w_0()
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
                        div()
                            .flex()
                            .flex_wrap()
                            .max_w_full()
                            .items_center()
                            .gap_1()
                            .child(button)
                            .when(state.selected && !busy, |el| {
                                let stroke = gpui::Keystroke::parse(item.shortcut)
                                    .expect("valid live row shortcut");
                                el.child(gpui::component::kbd::Kbd::new(stroke))
                            })
                    })),
            )
        });
        let row = self
            .transcript_row_frame(
                SharedString::from(selector.clone()),
                state,
                spoken_turn_line_in(locale, turn),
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
        let locale = i18n::locale(cx);
        let title = speaker_input_in(locale, &naming.shown);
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
                crate::ui::naming_popover::live_scope_in(locale),
            ))
            .children(suggestion.map(|name| {
                kit::wrapping_action(
                    Button::new("live-naming-accept"),
                    i18n::fmt_in(locale, Key::ReviewAcceptName, &[("name", &name)]),
                    kit::CONTROL_MD,
                )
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
                .aria_label(i18n::t_in(locale, Key::PanelLiveNameLine))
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
        let locale = i18n::locale(cx);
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
                .label(i18n::t_in(
                    locale,
                    if retry {
                        Key::PanelLiveRetryUndo
                    } else {
                        Key::ActionsUndo
                    },
                ))
                .small()
                .outline()
                .disabled(self.live_pending() || !self.daemon.read(cx).connected)
                .tooltip(i18n::t_in(locale, Key::PanelLiveUndoLine))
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
                    .child(kit::status_line(id, kind, text.text_in(locale), cx))
                    .child(undo)
                    .into_any_element(),
            );
        }
        Some(match status {
            ControlStatus::Pending => kit::status_line(
                id,
                kit::StatusKind::Pending,
                i18n::t_in(
                    locale,
                    match key.control {
                        Control::Start => Key::RecordButtonStarting,
                        Control::Discard => Key::RecordSavingDiscardingEllipsis,
                        _ => Key::PanelLiveWaitingAgent,
                    },
                ),
                cx,
            )
            .into_any_element(),
            ControlStatus::Failed(text) => {
                let text = if key.control == Control::Start
                    && let Some(refusal) = &self.start_refusal
                {
                    refusal.words_in(locale)
                } else {
                    text.text_in(locale)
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
                    text.text_in(locale),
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
                    kit::status_line(id, kit::StatusKind::Done, text.text_in(locale), cx)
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
        let locale = i18n::locale(cx);
        let open = meeting_id.to_owned();
        let delete = meeting_id.to_owned();
        let revision = Some(self.library_match_revision);
        div()
            .flex()
            .flex_wrap()
            .gap_2()
            .child(
                Button::new(SharedString::from(format!("open-meeting-{meeting_id}")))
                    .label(i18n::t_in(locale, Key::ActionsOpenMeeting))
                    .accessibility_label(i18n::fmt_in(
                        locale,
                        Key::ActivityActionOpenMeetingA11y,
                        &[("title", meeting_title_in(locale, title.as_deref()))],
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
                        .label(i18n::t_in(locale, Key::ShortcutsLabelDeleteMeeting))
                        .accessibility_label(i18n::fmt_in(
                            locale,
                            Key::PanelLiveDeleteTitle,
                            &[("title", meeting_title_in(locale, title.as_deref()))],
                        ))
                        .small()
                        .danger()
                        .outline()
                        .map(|button| {
                            crate::ui::kit::disable_with_reason(
                                button,
                                self.delete.is_some(),
                                i18n::t_in(locale, Key::PanelLiveDeleteBusy),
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
            .ml_auto()
            .flex()
            .items_center()
            .flex_none()
            .child(
                Button::new("recording-more-button")
                    .label(i18n::t(Key::MeetingMore, cx))
                    .accessibility_label(i18n::t(Key::PanelLiveMoreActions, cx))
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
        let locale = i18n::locale(cx);
        let waiting = i18n::t_in(locale, Key::PanelLiveWaitAction);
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
        self.more_menu = Some(
            kit::RowPopup::open_below(
                (self.more_bounds.clone(), gpui::base::Align::End),
                &self.more_focus,
                i18n::t_in(locale, Key::PanelLiveMoreActions),
                window,
                cx,
                |menu| {
                    // The design's recording More menu is 19 rem wide.
                    menu.width(gpui::rems(19.))
                        .item(
                            kit::MenuItem::new(i18n::t_in(locale, Key::FeedbackImportDetails))
                                .icon(IconName::SlidersHorizontal)
                                .detail(i18n::t_in(locale, Key::PanelLiveDetailsHint))
                                .id("panel-details")
                                .on_click(command(|this, _, window, cx| {
                                    this.show_details(window, cx)
                                })),
                        )
                        .item(
                            kit::MenuItem::new(i18n::t_in(locale, Key::PanelLiveCompactView))
                                .icon(IconName::Minus)
                                .id("panel-compact")
                                .on_click(command(|this, _, window, cx| {
                                    this.change_compact_mode(window, cx)
                                })),
                        )
                        .item(
                            kit::MenuItem::new(i18n::t_in(locale, Key::MenuMeetingRename))
                                .icon(IconName::Pencil)
                                .id("panel-rename")
                                .on_click(command(|this, shown, window, cx| {
                                    this.reveal_title(shown, true, window, cx);
                                })),
                        )
                        .item(
                            kit::MenuItem::new(i18n::t_in(locale, Key::PanelLiveProcess))
                                .icon(IconName::FileText)
                                .id("panel-process")
                                .detail(if busy {
                                    waiting
                                } else {
                                    i18n::t_in(locale, Key::PanelLiveProcessHint)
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
                            kit::MenuItem::new(i18n::t_in(locale, Key::PanelLiveAboutWindow))
                                .icon(IconName::Info)
                                .on_click(command(|_, _, window, cx| {
                                    Self::show_window_help(window, cx)
                                })),
                        )
                        .separator()
                        .item(
                            kit::MenuItem::new(i18n::t_in(locale, Key::PanelLiveDiscard))
                                .icon(IconName::Trash)
                                .id("panel-discard")
                                .when(busy, |item| item.detail(waiting))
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
                    i18n::t_in(locale, Key::PanelLiveHelpOpen),
                    i18n::t_in(locale, Key::PanelLiveHelpOpenBody),
                    cx,
                ))
                .child(kit::fact_row(
                    "recording-about-capture",
                    i18n::t_in(locale, Key::PanelLiveHelpClose),
                    i18n::t_in(locale, Key::PanelLiveHelpCloseBody),
                    cx,
                ))
                .child(kit::fact_row(
                    "recording-about-preview",
                    i18n::t_in(locale, Key::PanelLiveHelpPreview),
                    i18n::t_in(locale, Key::PanelLiveHelpPreviewBody),
                    cx,
                ))
                .child(kit::fact_row(
                    "recording-about-keys",
                    i18n::t_in(locale, Key::PanelLiveHelpCommands),
                    keys,
                    cx,
                ))
                .child(kit::fact_row(
                    "recording-about-transcript-keys",
                    i18n::t_in(locale, Key::PanelLiveHelpTranscript),
                    i18n::t_in(locale, Key::PanelLiveHelpTranscriptKeys),
                    cx,
                ))
                .child(kit::fact_row(
                    "recording-about-dock-keys",
                    i18n::t_in(locale, Key::PanelLiveHelpDock),
                    i18n::t_in(locale, Key::PanelLiveHelpDockKeys),
                    cx,
                ));
            dialog
                .close_button(false)
                .title(kit::dialog_title_with_close(kit::dialog_heading(
                    "recording-about-title",
                    i18n::t_in(locale, Key::PanelLiveAboutWindow),
                )))
                .width((window.rem_size() * 28.).min(window.viewport_size().width - px(24.)))
                .bg(cx.theme().popover)
                .scroll_text_body(
                    "recording-about-body",
                    i18n::t_in(locale, Key::PanelLiveHelpTitle),
                    Some(gpui::rems(11.)),
                    body,
                )
                .footer(
                    div().flex().justify_end().child(
                        Button::new("recording-about-close")
                            .label(crate::i18n::t_in(locale, crate::i18n::Key::CommonClose))
                            .outline()
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    ),
                )
        });
    }

    pub(super) fn participant_section(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let locale = i18n::locale(cx);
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
                .label(i18n::t_in(locale, Key::PanelControlsConfirm))
                .accessibility_label(i18n::fmt_in(
                    locale,
                    Key::PanelControlsConfirmName,
                    &[("name", &name)],
                ))
                .tooltip(i18n::fmt_in(
                    locale,
                    Key::PanelControlsConfirmHint,
                    &[("name", &name)],
                ))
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
            .aria_label(i18n::t_in(locale, Key::PanelControlsParticipants))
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
                            i18n::t_in(locale, Key::PanelControlsObserved),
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
                            i18n::t_in(locale, Key::PanelControlsNamedLive),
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
                            .label(i18n::t_in(locale, Key::PanelControlsRemove))
                            .accessibility_label(i18n::fmt_in(
                                locale,
                                Key::PanelControlsRemoveName,
                                &[("name", &person.name)],
                            ))
                            .small()
                            .ghost()
                            .map(|button| {
                                kit::disable_with_reason(
                                    button,
                                    roster_busy || !matched,
                                    if matched {
                                        i18n::t_in(locale, Key::PanelControlsWaitAttendance)
                                    } else {
                                        i18n::t_in(locale, Key::PanelLibraryUnavailable)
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
                                i18n::t_in(locale, Key::PanelControlsAttended),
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
                i18n::t_in(locale, Key::ImportParticipants),
            ))
            .child(
                text_line(
                    "panel-attendance-note",
                    Role::Label,
                    i18n::t_in(locale, Key::PanelControlsAttendanceNote),
                )
                .text_role(TextRole::Caption)
                .text_color(muted),
            )
            .when(!matched, |el| {
                el.child(
                    text_line(
                        "roster-library",
                        Role::Label,
                        i18n::t_in(locale, Key::PanelLibraryUnavailable),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(muted),
                )
            })
            .child(people)
            .children(self.status_for(Control::Roster, session, cx))
            .child(kit::focus_target(
                Button::new("show-participant-picker")
                    .map(|button| {
                        kit::wrapping_action(
                            button,
                            i18n::t_in(locale, Key::PanelControlsAddParticipant),
                            kit::CONTROL_SM,
                        )
                    })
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
                        i18n::t_in(locale, Key::PanelControlsPickerTitle),
                    ))
                    .child(picker.clone())
                },
            )
            .children(self.status_for(Control::Participant, session, cx))
    }

    fn auto_stop_section(
        &self,
        recording: &RecordingState,
        stopping: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let locale = i18n::locale(cx);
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
            .aria_label(i18n::t_in(locale, Key::PanelControlsAutoStop))
            .flex()
            .flex_col()
            .gap_1()
            .text_role(TextRole::Caption)
            .children(
                reader_notice_in(
                    locale,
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
                    .label(i18n::fmt_in(
                        locale,
                        Key::PanelControlsSaveAfterCall,
                        &[("app", &app.app_name)],
                    ))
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
            auto_stop_summary_in(locale, status),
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
                    let label = i18n::fmt_in(
                        locale,
                        if bound.is_some() {
                            Key::PanelControlsSwitchCall
                        } else {
                            Key::PanelControlsStopAfterCall
                        },
                        &[("app", &candidate.app_name)],
                    );
                    actions = actions.child(kit::focus_target(
                        Button::new(SharedString::from(format!("auto-stop-link-{app_id}")))
                            .map(|button| kit::wrapping_action(button, label, kit::CONTROL_MD))
                            .map(|button| {
                                crate::ui::kit::disable_with_reason(
                                    button,
                                    busy,
                                    i18n::t_in(locale, Key::PanelLiveWaitAction),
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
        // During the countdown the same feedback is already beside the alert.
        section.when(!stopping, |section| {
            section.children(self.status_for(Control::AutoStop, session, cx))
        })
    }

    fn auto_stop_alert(locale: Locale, status: &AutoStopStatus, reason: AutoStopReason) -> String {
        let reason = auto_stop_reason_in(locale, reason, status.app.as_ref());
        i18n::fmt_in(
            locale,
            Key::PanelControlsStopPending,
            &[("reason", &reason)],
        )
    }

    fn auto_stop_timer(locale: Locale, remaining: u64) -> Stateful<gpui::Div> {
        let duration = crate::ui::format::seconds_in(locale, remaining);
        timer_line(
            "auto-stop-countdown",
            i18n::t_in(locale, Key::PanelControlsSavingIn),
            crate::ui::format::spoken_seconds_in(locale, remaining),
            i18n::fmt_in(
                locale,
                Key::RecordSavingInDuration,
                &[("duration", &duration)],
            ),
        )
        .min_w_0()
        .max_w_full()
        .whitespace_normal()
    }

    fn keep_recording_button(
        &self,
        recording: &RecordingState,
        auto_stop: &AutoStopStatus,
        variant: kit::ActionVariant,
        cx: &Context<Self>,
    ) -> Stateful<gpui::Div> {
        let locale = i18n::locale(cx);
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
            i18n::t_menu_in(locale, i18n::MenuKey::MenuRecordingKeep, false),
            kit::ActionStyle {
                variant,
                size: kit::ActionSize::Small,
                disabled_reason: busy.then(|| i18n::t_in(locale, Key::PanelLiveWaitAction).into()),
                ..Default::default()
            },
            cx,
            move |this, window, cx| this.set_auto_stop(&shown, false, None, window, cx),
        )
        .when(!busy, |button| {
            button.tooltip(i18n::t_in(locale, Key::PanelControlsKeepHint))
        })
        .track_focus(&self.urgent_control)
        .debug_selector(|| "auto-stop-keep".into());
        div()
            .id(grace)
            .flex_none()
            .max_w_full()
            .child(kit::focus_target(keep_button))
    }

    /// The agent can give us just ten seconds. Keep both the timer and
    /// the action outside the scrolling transcript and Details pages.
    pub(super) fn stop_countdown_bar(
        &self,
        recording: &RecordingState,
        cx: &Context<Self>,
    ) -> Option<gpui::Div> {
        let status = recording.auto_stop.as_ref()?;
        let pending = status.pending.as_ref()?;
        let remaining = auto_stop_remaining(
            pending.remaining_s,
            self.model(cx).since_state(Instant::now()),
        );
        Some(
            div()
                .flex()
                .flex_none()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(SPACE_2)
                .p(SPACE_2)
                .border_b_1()
                .border_color(cx.theme().border)
                .child(
                    Self::auto_stop_timer(i18n::locale(cx), remaining)
                        .debug_selector(|| "auto-stop-countdown".into())
                        .text_role(TextRole::Label),
                )
                .child(self.keep_recording_button(
                    recording,
                    status,
                    kit::ActionVariant::Primary,
                    cx,
                )),
        )
    }

    fn last_known_state(locale: Locale, paused: bool, elapsed: &str) -> String {
        let state = i18n::t_in(
            locale,
            if paused {
                Key::MeterPaused
            } else {
                Key::MeterRecording
            },
        );
        i18n::fmt_in(
            locale,
            Key::PanelControlsLastKnown,
            &[("state", state), ("elapsed", elapsed)],
        )
    }

    pub(super) fn recording_visor(
        &self,
        recording: &RecordingState,
        cx: &App,
    ) -> Stateful<gpui::Div> {
        let locale = i18n::locale(cx);
        let model = self.model(cx);
        let now = Instant::now();
        let elapsed = model.elapsed_s(now);
        let paused = recording.status == RecordingStatus::Paused;
        let state = i18n::t_in(
            locale,
            if paused {
                Key::RecordStatusPaused
            } else {
                Key::RecordStatusRecording
            },
        );
        if !self.daemon.read(cx).connected {
            return visor(
                kit::Face::Failed,
                i18n::t_in(locale, Key::PanelControlsDisconnected),
                false,
                None,
                Some(Self::last_known_state(
                    locale,
                    paused,
                    &format_clock(elapsed),
                )),
                cx,
            );
        }
        let context = if paused {
            Key::PanelControlsPaused
        } else {
            let capturing =
                |track| model.track_capture(recording, track).state == TrackCaptureState::Capturing;
            match (capturing(Track::Mic), capturing(Track::System)) {
                (true, true) => Key::PanelControlsBothTracks,
                (true, false) => Key::PanelControlsMicOnly,
                (false, true) => Key::PanelControlsSystemOnly,
                (false, false) => Key::PanelControlsTracksUnavailable,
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
                    i18n::t_in(locale, Key::FeedbackGenerationElapsed),
                    crate::ui::format::spoken_position_in(locale, elapsed),
                    format_clock(elapsed),
                )
                .debug_selector(|| "visor-elapsed".into())
                .into_any_element(),
            )),
            Some(i18n::t_in(locale, context).to_owned()),
            cx,
        )
    }

    pub(super) fn idle_selection<'a>(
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
        let locale = i18n::locale(cx);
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
        let label = i18n::t_in(locale, Key::PanelLiveRecordingState);
        let spoken_elapsed = crate::ui::format::spoken_position_in(locale, elapsed);
        let summary = if connected {
            let state = i18n::t_in(
                locale,
                if paused {
                    Key::RecordStatusPaused
                } else {
                    Key::RecordStatusRecording
                },
            );
            format!("{label} · {state} · {spoken_elapsed}")
        } else {
            let disconnected = i18n::t_in(locale, Key::PanelControlsDisconnected);
            let last_known = Self::last_known_state(locale, paused, &spoken_elapsed);
            format!("{label} · {disconnected} · {last_known}")
        };
        let pill = pill_shell(cx)
            .id("recording-visor")
            .debug_selector(|| "recording-visor".into())
            .role(Role::Group)
            .aria_label(SharedString::from(summary))
            .child(kit::compact_visor_face(face, cx));

        // Grace swaps the meters for the countdown and adds Keep recording before the
        // usual controls, which stay available.
        let mut grace_center = None;
        let mut keep = None;
        if let Some(auto_stop) = pending_stop
            && let Some(pending) = &auto_stop.pending
        {
            let remaining = auto_stop_remaining(pending.remaining_s, model.since_state(now));
            keep = Some(self.keep_recording_button(
                recording,
                auto_stop,
                visor_button_variant(true),
                cx,
            ));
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
                                Self::auto_stop_alert(locale, auto_stop, pending.reason),
                            ),
                    )
                    .child(Self::auto_stop_timer(locale, remaining).text_role(TextRole::Visor)),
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
                    text_line(
                        "visor-state",
                        Role::Status,
                        i18n::t_in(locale, Key::PanelControlsDisconnected),
                    )
                    .text_role(TextRole::Visor)
                    .min_w_0()
                    .max_w_full()
                    .whitespace_normal()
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
                    text_line(
                        "visor-state",
                        Role::Status,
                        i18n::t_in(locale, Key::RecordStatusPaused),
                    )
                    .text_role(TextRole::Visor)
                    .debug_selector(|| "visor-state".into()),
                )
                .child(
                    crate::ui::type_scale::tabular(timer_line(
                        "visor-elapsed",
                        i18n::t_in(locale, Key::FeedbackGenerationElapsed),
                        spoken_elapsed,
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
                        .spoken(Role::Status, i18n::t_in(locale, Key::RecordStatusRecording)),
                )
                .child(self.compact_meters.clone())
                .child(
                    crate::ui::type_scale::tabular(timer_line(
                        "visor-elapsed",
                        i18n::t_in(locale, Key::FeedbackGenerationElapsed),
                        spoken_elapsed,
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
            Some(i18n::t_in(locale, DISCONNECTED_CONTROL))
        } else if busy {
            Some(i18n::t_in(locale, Key::PanelLiveWaitControl))
        } else {
            None
        };
        let note_disabled = if !connected {
            Some(i18n::t_in(locale, DISCONNECTED_CONTROL))
        } else if self.pending(Control::Note, Some(session)) {
            Some(i18n::t_in(locale, Key::PanelControlsSavingBookmark))
        } else {
            None
        };
        let bookmark_session = session.clone();
        let pause_session = session.clone();
        let stop_session = session.clone();
        let (pause_icon, pause_label, pause_action) = if paused {
            (
                crate::ui::icons::PLAY,
                i18n::t_in(locale, Key::RecordActionResume),
                SessionCommand::Resume,
            )
        } else {
            (
                crate::ui::icons::PAUSE,
                i18n::t_in(locale, Key::RecordActionPause),
                SessionCommand::Pause,
            )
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
                    label: i18n::t_in(locale, Key::MeetingLineBookmark),
                    tooltip: i18n::t_in(locale, Key::PanelLiveMarkMoment),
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
                    label: i18n::t_in(locale, Key::RecordActionStopAndSave),
                    tooltip: i18n::t_in(locale, Key::RecordActionStopAndSave),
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
        let locale = i18n::locale(cx);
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
                    i18n::t_in(locale, Key::PanelControlsConnecting).into()
                } else {
                    i18n::t_in(locale, Key::PanelControlsDisconnected).into()
                };
                (face, words, agent_connecting, None)
            } else if let Some(saved) = saved {
                let target = saved.meeting_id.clone();
                let revision = self.library_match_revision;
                let action = self.library_match.as_ref().map(|_| {
                    let button = kit::design_button(
                        "visor-open",
                        i18n::t_in(locale, Key::ActivityActionOpen),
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
                    .accessibility_label(i18n::fmt_in(
                        locale,
                        Key::ActivityActionOpenMeetingA11y,
                        &[("title", meeting_title_in(locale, saved.title.as_deref()))],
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
                            i18n::t_in(locale, Key::PanelControlsUnavailable),
                        )
                        .text_role(TextRole::Caption)
                        .min_w_0()
                        .max_w_full()
                        .whitespace_normal()
                        .into_any_element(),
                    );
                }
                (
                    kit::Face::Saved,
                    saved_words(locale, self.live_reviews(&saved.meeting_id).unwrap_or(0)),
                    false,
                    action,
                )
            } else if let Some(stopped) = stopped {
                use StoppedRecordingState::*;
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
                            i18n::t_in(locale, Key::ActivityBadgeAttention).to_owned(),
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
                                let percent = fraction.and_then(|value| {
                                    crate::ui::format::progress_percent_in(locale, value)
                                });
                                let words = if percent.is_some() {
                                    i18n::t_in(locale, Key::RecordSavingTranscribing)
                                } else {
                                    i18n::t_in(locale, Key::RecordSavingTranscribingEllipsis)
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
                        Some(i18n::t_in(locale, Key::PanelLiveWaitAction).into())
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
                                i18n::t_in(locale, Key::CommonTryAgain),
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
                (
                    kit::Face::Sleep,
                    i18n::t_in(locale, Key::TrayStatusNotRecording).into(),
                    false,
                    None,
                )
            };
        // Start stays in reach beside a saved or stopped recording, as a secondary action.
        let start = connected.then(|| {
            let primary = action.is_none();
            let disabled_reason = if start_pending {
                Some(i18n::t_in(locale, Key::RecordPendingStarting).into())
            } else if update_waiting {
                Some(i18n::t_in(locale, Key::RecordUpdateHeld).into())
            } else {
                None
            };
            let show_start_tooltip = disabled_reason.is_none();
            kit::focus_target(
                kit::design_button(
                    "panel-start",
                    if start_pending {
                        i18n::t_in(locale, Key::RecordButtonStarting)
                    } else {
                        i18n::t_in(locale, Key::RecordButtonStart)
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
                        i18n::t_in(locale, Key::RecordButtonStart),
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
            .aria_label(i18n::t_in(locale, Key::PanelLiveRecordingState))
            .child(kit::compact_visor_face(face, cx))
            .child(
                div()
                    .flex_basis(gpui::rems(8.))
                    .flex_grow(1.)
                    .min_w_0()
                    .max_w_full()
                    .flex()
                    .flex_wrap()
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
                            .min_w_0()
                            .max_w_full()
                            .whitespace_normal()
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

    /// The idle visor: the saved or stopped recording shown, or Not recording.
    /// `open` names the saved meeting's Open button.
    pub(super) fn new_idle_visor(&self, open: Key, cx: &Context<Self>) -> (AnyElement, bool) {
        let locale = i18n::locale(cx);
        let model = self.model(cx);
        let (saved, stopped) = self.idle_selection(model);
        if let Some(saved) = saved {
            let count = self.live_reviews(&saved.meeting_id).unwrap_or(0);
            let state = saved_words(locale, count);
            let target = saved.meeting_id.clone();
            let mut meta = if self.library_match.is_some() {
                meeting_title_in(locale, saved.title.as_deref())
            } else {
                i18n::t_in(locale, Key::PanelControlsUnavailable)
            }
            .to_owned();
            if let Some(LiveReviews::Published { named, learned, .. }) =
                self.live_reviews.get(&target)
            {
                if !named.is_empty() {
                    meta.push_str(" · ");
                    meta.push_str(&i18n::fmt_in(
                        locale,
                        Key::PanelControlsNamed,
                        &[("names", &named.join(", "))],
                    ));
                }
                if !learned.is_empty() {
                    meta.push_str(" · ");
                    meta.push_str(&i18n::fmt_in(
                        locale,
                        Key::PanelControlsLearned,
                        &[("names", &learned.join(", "))],
                    ));
                }
            }
            let revision = self.library_match_revision;
            let open_scope = SharedString::from(format!(
                "saved-controls-{}-{}-{revision}",
                saved.session_id, saved.meeting_id
            ));
            let open = Button::new("visor-open")
                .label(i18n::t_in(locale, open))
                .accessibility_label(i18n::fmt_in(
                    locale,
                    Key::ActivityActionOpenMeetingA11y,
                    &[("title", meeting_title_in(locale, saved.title.as_deref()))],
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
                    i18n::t_in(locale, Key::ActivityBadgeAttention).to_owned(),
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
                        if let Some(percent) = fraction
                            .and_then(|value| crate::ui::format::progress_percent_in(locale, value))
                        {
                            time = Some((
                                "·",
                                text_line("visor-progress", Role::Label, percent)
                                    .into_any_element(),
                            ));
                            (
                                kit::Face::Working,
                                i18n::t_in(locale, Key::RecordSavingTranscribing).into(),
                            )
                        } else {
                            (
                                kit::Face::Working,
                                i18n::t_in(locale, Key::RecordSavingTranscribingEllipsis).into(),
                            )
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
                        Some(meeting_title_in(locale, stopped.title.as_deref()).to_owned()),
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
            visor(
                kit::Face::Sleep,
                i18n::t_in(locale, Key::TrayStatusNotRecording),
                false,
                None,
                None,
                cx,
            )
            .into_any_element(),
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
            .tooltip(i18n::t(Key::PanelControlsRetryHint, cx))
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
        let locale = i18n::locale(cx);
        let label = match page {
            SettingsPage::Storage => i18n::t_in(locale, Key::RecordRecoveryStorage).to_owned(),
            SettingsPage::Recording => i18n::t_in(locale, Key::RecordRecoveryRecording).to_owned(),
            SettingsPage::SpeechModels => i18n::t_in(locale, Key::SpeechOpenSettings).to_owned(),
            _ => i18n::fmt_in(
                locale,
                Key::PanelControlsSettings,
                &[("page", page.title_in(locale))],
            ),
        };
        kit::wrapping_action(Button::new(id), label, kit::CONTROL_SM)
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
                    stop_reason_text_in(i18n::locale(cx), reason),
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
                                    .label(i18n::t(Key::CommonDismiss, cx))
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
        let locale = i18n::locale(cx);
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
                    let (text, attention) = track_capture_text_in(locale, track, capture.state);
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
                            i18n::plural_in(
                                locale,
                                i18n::PluralKey::PanelLiveDroppedFrames,
                                capture.dropped_frames,
                            ),
                        )
                        .text_color(theme.danger),
                    );
                }
                if !urgent && let Some(resumed) = capture.resumed {
                    lines.push(text_line(
                        ("capture-warning", track_ix),
                        Role::Status,
                        capture_warning_text_in(locale, resumed),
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
                            capture_warning_text_in(locale, warning),
                        )
                        .text_color(theme.danger)
                    }),
            );
        }
        lines
    }

    pub(super) fn title_editor(&self, session: &str, cx: &Context<Self>) -> Option<AnyElement> {
        let locale = i18n::locale(cx);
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
                                    .aria_label(i18n::t_in(locale, Key::MeetingHeaderTitle))
                                    .disabled(!connected),
                            ),
                        )
                        .child(
                            Button::new(SharedString::from(format!("panel-title-{session}")))
                                .label(i18n::t_in(locale, Key::MeetingEditRename))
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
        let locale = i18n::locale(cx);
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
            let title = meeting_title_in(locale, stopped.title.as_deref());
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
                .aria_label(i18n::t_in(locale, Key::PanelControlsStopped))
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
                        i18n::t(DISCARD_WAITING, cx),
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
                                    i18n::t_in(locale, Key::RecordSavingTranscribing),
                                    cx,
                                ))
                                .child(
                                    text_line(
                                        SharedString::from(format!("stopped-progress-{session}")),
                                        Role::Label,
                                        format!(
                                            "· {}",
                                            crate::ui::format::percent_in(locale, percent)
                                        ),
                                    )
                                    .text_role(TextRole::Caption),
                                ),
                        )
                        .child(kit::progress(
                            format!("stopped-progress-bar-{session}"),
                            i18n::fmt_in(
                                locale,
                                Key::PanelControlsTranscribing,
                                &[("title", title)],
                            ),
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
                                .label(i18n::t_in(locale, Key::MeetingEditRename))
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
                            .label(i18n::t_in(locale, Key::PanelLiveDiscard))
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
                .aria_label(i18n::t_in(locale, Key::PanelControlsSaved))
                .child(text_line(
                    SharedString::from(format!("saved-recording-label-{session}")),
                    Role::Label,
                    if self.library_match.is_some() {
                        meeting_title_in(locale, title.as_deref())
                    } else {
                        i18n::t_in(locale, Key::PanelControlsUnavailable)
                    }
                    .to_owned(),
                ))
                .child(kit::status_line(
                    SharedString::from(format!("saved-state-{session}")),
                    kit::StatusKind::Done,
                    i18n::t_in(locale, Key::PanelLiveSaved),
                    cx,
                ))
                .children(
                    self.live_reviews(&saved.meeting_id)
                        .filter(|count| *count > 0)
                        .map(|count| {
                            kit::status_line(
                                SharedString::from(format!("live-review-{session}")),
                                kit::StatusKind::Attention,
                                i18n::plural_in(
                                    locale,
                                    i18n::PluralKey::PanelControlsToReview,
                                    count as u64,
                                ),
                                cx,
                            )
                            .tooltip(kit::title_tooltip(
                                live_review_notice_in(locale, count).unwrap_or_default(),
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
                    .when(record, |button| {
                        button.child(kit::record_dot(true, false, cx))
                    })
                    .map(|button| kit::wrapping_action(button, label, kit::CONTROL_SM))
                    .small()
                    .when(opens_meeting, |button| {
                        let linked = notice
                            .meeting_id
                            .as_deref()
                            .and_then(|id| MeetingId::parse(id).ok());
                        let label = match &notice.notice {
                            _ if unavailable => i18n::t_in(locale, Key::CommonUntitledMeeting),
                            Some(broscribe_ipc::NoticeKind::FinalTranscript { title, .. }) => {
                                meeting_title_in(locale, title.as_deref())
                            }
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
                                .map(|title| crate::ui::format::job_meeting_title_in(locale, title))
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
    let locale = i18n::locale(cx);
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
    let alert = disk_alert_text_in(locale, disk.level).map(|alert| {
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
        .spoken(Role::Label, spoken_disk_space_in(locale, &disk))
        .text_role(TextRole::Caption)
        .child(disk_space_text_in(locale, &disk))
        .when(disk.level != DiskLevel::Ok, |el| {
            el.text_color(theme.danger)
        });
    let thresholds = warned.filter(|_| disk.level == DiskLevel::Warning).map(
        |(_, (stop_below_bytes, stop_below_s))| {
            div()
                .id(("disk-stop", 0usize))
                .spoken(
                    Role::Label,
                    disk_stop_text_in(
                        locale,
                        stop_below_bytes,
                        stop_below_s,
                        crate::ui::format::spoken_length_in,
                    ),
                )
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground)
                .child(disk_stop_text_in(
                    locale,
                    stop_below_bytes,
                    stop_below_s,
                    crate::ui::format::length_in,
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
            .child(kit::vertical_scrollbar(&state))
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

impl RecordingPanel {
    /// Drafts typed for a recording that ended before they were sent, with
    /// Clear; nothing when there are none.
    pub(super) fn unsent_drafts(&self, cx: &Context<Self>) -> Vec<AnyElement> {
        if !self.has_unsent_drafts(cx) {
            return Vec::new();
        }
        let locale = i18n::locale(cx);
        let note = self.drafts.note.read(cx).value().trim().to_owned();
        let tags = self.drafts.tag.read(cx).value().trim().to_owned();
        let participant = self.participant_query(cx).trim();
        let mut items = vec![
            crate::ui::heading(
                "unsent-drafts",
                i18n::t_in(locale, Key::PanelControlsUnsent),
            )
            .into_any_element(),
        ];
        if !note.is_empty() {
            items.push(
                text_line(
                    "unsent-note",
                    Role::Label,
                    i18n::fmt_in(locale, Key::PanelControlsNoteDraft, &[("note", &note)]),
                )
                .into_any_element(),
            );
        }
        if !tags.is_empty() {
            items.push(
                text_line(
                    "unsent-tags",
                    Role::Label,
                    i18n::fmt_in(locale, Key::PanelControlsTagsDraft, &[("tags", &tags)]),
                )
                .into_any_element(),
            );
        }
        if !participant.is_empty() {
            items.push(
                text_line(
                    "unsent-participant",
                    Role::Label,
                    i18n::fmt_in(
                        locale,
                        Key::PanelControlsSearchDraft,
                        &[("participant", participant)],
                    ),
                )
                .into_any_element(),
            );
        }
        items.push(
            Button::new("clear-unsent-drafts")
                .map(|button| {
                    kit::wrapping_action(
                        button,
                        i18n::t_in(locale, Key::PanelControlsClearDrafts),
                        kit::CONTROL_MD,
                    )
                })
                .self_start()
                .on_click(cx.listener(|this, _, window, cx| this.clear_unsent_drafts(window, cx)))
                .into_any_element(),
        );
        items
    }
}

impl Render for RecordingPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        if self.live.is_some() {
            return self.render_live(window, cx);
        }
        let locale = i18n::locale(cx);
        crate::ui::sync_window_title(window, &crate::ui::windows::title(window_title_in(locale)));
        let journal_rows = self.library_journal_rows(window, cx);
        let live_page = self.live_page(cx);
        let short = live_page
            && window.viewport_size().height - crate::ui::chrome::panel_chrome_height(window)
                < gpui::rems(30.).to_pixels(window.rem_size());
        let narrow = window.viewport_size().width <= gpui::rems(24.).to_pixels(window.rem_size());
        let (speaking_now, people, dock_keys) = (!self.compact_layout()
            && self.tab == RecordingPanelTab::Transcript)
            .then(|| self.speaking_dock(narrow, narrow, window, cx))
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
        let countdown = recording
            .as_ref()
            .filter(|_| connected && !compact)
            .and_then(|recording| self.stop_countdown_bar(recording, cx));
        let stopping = countdown.is_some();
        let scroll_details_together = details_page && (!model.stopped.is_empty() || stopping);
        let scroll_header = |upper: Stateful<gpui::Div>, fraction: f32| {
            // Keep the thumb stationary while the recording controls scroll.
            div()
                .id("panel-header-frame")
                .relative()
                .w_full()
                .flex_none()
                .flex()
                .flex_col()
                .max_h(gpui::relative(fraction))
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
                .child(kit::vertical_scrollbar(&self.header_scroll))
        };
        let header;
        let mut footer = None;
        let command_notice = self.menu_refusal.map(|reason| {
            let dismiss = Button::new("dismiss-command-notice")
                .label(i18n::t_in(locale, Key::CommonDismiss))
                .ghost()
                .on_click(cx.listener(|this, _, _, cx| {
                    this.menu_refusal = None;
                    cx.notify();
                }));
            kit::notice_line(
                "command-notice",
                kit::StatusKind::Failed,
                i18n::t_in(locale, Key::NoticeMenuRefusalTitle),
                i18n::t_in(locale, reason),
                Some(dismiss.into_any_element()),
                cx,
            )
            .flex_none()
            .debug_selector(|| "command-notice-banner".into())
        });
        let (mut attention, informational, agent_status) =
            self.attention_items(journal_rows, compact, cx);
        let mut content = div()
            .id("panel-upper")
            .debug_selector(|| "panel-upper".into())
            .role(Role::Group)
            .aria_label(i18n::t_in(locale, Key::SettingsPageRecordingTitle))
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
                            let title = crate::ui::title(
                                "recording-controls-title",
                                window_title_in(locale),
                            )
                            .when(
                                window.viewport_size().width < window.rem_size() * 13.,
                                |title| title.text_role(TextRole::Section),
                            )
                            .min_w_0()
                            .max_w_full();
                            #[cfg(test)]
                            let title = gpui::base::TestSupportExt::test_support(title);
                            title
                        })
                        .child(
                            self.compact_button(i18n::t_in(locale, Key::PanelLiveCompactView), cx),
                        ),
                )
            });
        if let Some(recording) = recording {
            let session = recording.session_id.clone();
            let paused = recording.status == RecordingStatus::Paused;
            let session_busy = self.pending(Control::Session, Some(&session));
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
                                .aria_label(i18n::t_in(locale, Key::PanelControlsTitleActions))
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
                scroll_header(upper, 0.38)
            });
            let details = self.tab == RecordingPanelTab::Details;
            content = div()
                .id(SharedString::from(format!(
                    "recording-panel-page-{session}-{paused}"
                )))
                .debug_selector(|| "recording-panel-page".into())
                .role(Role::Group)
                .aria_label(if details {
                    i18n::t_in(locale, Key::FeedbackImportDetails)
                } else {
                    i18n::t_in(locale, Key::ShortcutsGroupTranscript)
                })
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
                            .map(|button| {
                                kit::wrapping_action(
                                    button,
                                    i18n::t_in(locale, Key::PanelControlsBack),
                                    kit::CONTROL_MD,
                                )
                            })
                            .ghost()
                            .self_start()
                            .track_focus(&self.details_back_focus)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.hide_details(window, cx);
                            })),
                    ))
                    .child(
                        crate::ui::heading(
                            "panel-details-heading",
                            i18n::t_in(locale, Key::FeedbackImportDetails),
                        )
                        .debug_selector(|| "panel-details-heading".into()),
                    )
                    .child(crate::ui::subheading(
                        "panel-language-heading",
                        i18n::t_in(locale, Key::CommonLanguage),
                    ))
                    .child(kit::field(
                        "panel-language-label",
                        i18n::t_in(locale, Key::CommonLanguage),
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

                content = content.child(crate::ui::subheading(
                    "panel-tags-heading",
                    i18n::t_in(locale, Key::SearchTags),
                ));
                // Tags: chips with Remove, comma-separated additions.
                let tags_busy = self.pending(Control::Tag, Some(&session));
                let tags = self.shown_tags(cx);
                let tag_revision = self.tag_snapshots;
                content = content
                    .child(
                        div()
                            .id(SharedString::from(format!("panel-tags-{tag_revision}")))
                            .role(Role::List)
                            .aria_label(i18n::t_in(locale, Key::PanelControlsTags))
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .children(tags.into_iter().map(|tag| {
                                let remove = tag.clone();
                                let label = i18n::fmt_in(
                                    locale,
                                    Key::MeetingHeaderRemoveNamedTag,
                                    &[("tag", &tag)],
                                );
                                let target = session.clone();
                                kit::tag_chip(tag.clone(), cx).child(kit::focus_target(
                                    Button::new(format!("panel-tag-remove-{tag}"))
                                        .icon(crate::ui::icons::DISMISS)
                                        .accessibility_label(label.clone())
                                        .xsmall()
                                        .tooltip(label)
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
                                            .aria_label(i18n::t_in(
                                                locale,
                                                Key::PanelControlsTagsInput,
                                            ))
                                            .disabled(!connected),
                                    ),
                                ),
                            )
                            .child(kit::focus_target(
                                Button::new("panel-tag")
                                    .label(i18n::t_in(locale, Key::PanelControlsAddTags))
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
                        i18n::t_in(locale, Key::PanelControlsAutoStop),
                    ))
                    .child(self.auto_stop_section(&recording, stopping, cx))
                    .child(
                        crate::ui::subheading(
                            "panel-capture-heading",
                            i18n::t_in(locale, Key::ShellSidebarSectionCapture),
                        )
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
                        crate::ui::subheading(
                            "panel-other-heading",
                            i18n::t_in(locale, Key::PanelControlsOther),
                        )
                        .anchor_scroll(Some(self.other_recordings_anchor.clone())),
                    );
            } else if !compact {
                content = content
                    .child(self.transcript_card(
                        &session,
                        short,
                        (rendered_revision, rendered_library),
                        dock_keys,
                        speaking_now,
                        window,
                        cx,
                    ))
                    .children(people.map(|people| {
                        kit::focus_target(div().id("live-people-section").flex_none().child(people))
                    }))
                    .when(connected, |el| {
                        el.children(self.docked_line_picker(window, cx))
                    })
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
                                    i18n::t_in(locale, Key::RecordUpdateHeld),
                                    cx,
                                ))
                                .child(
                                    Button::new("panel-open-updates")
                                        .map(|button| {
                                            kit::wrapping_action(
                                                button,
                                                i18n::t_in(locale, Key::RecordRecoveryUpdates),
                                                kit::CONTROL_SM,
                                            )
                                        })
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
                let (visor, has_primary) = self.new_idle_visor(Key::ActionsOpenMeeting, cx);
                let start_pending =
                    self.pending(Control::Start, None) || daemon.record_start_pending();
                let update_waiting = crate::menu::update_waiting(cx);
                let start_words = if start_pending {
                    i18n::t_in(locale, Key::RecordButtonStarting)
                } else {
                    i18n::t_in(locale, Key::RecordButtonStart)
                };
                let idle = model.stopped.is_empty() && model.saved.is_empty();
                content = content
                    .child(visor)
                    .when(idle && model.detection_enabled, |el| {
                        el.child(text_line(
                            "panel-idle-detection",
                            Role::Label,
                            i18n::t_in(locale, Key::PanelControlsIdleDetection),
                        ))
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(
                                Button::new("panel-start")
                                    .track_focus(&self.first_control)
                                    // The record dot sits before the words.
                                    .child(kit::record_dot(
                                        !has_primary,
                                        start_pending || update_waiting,
                                        cx,
                                    ))
                                    .map(|button| {
                                        kit::wrapping_action(button, start_words, kit::CONTROL_MD)
                                    })
                                    .when(has_primary, |button| button.outline())
                                    .when(!has_primary, |button| {
                                        kit::primary(button, start_pending || update_waiting, cx)
                                    })
                                    .tooltip_with_action(
                                        i18n::t_in(locale, Key::RecordButtonStart),
                                        &crate::menu::BeginRecording,
                                        None,
                                    )
                                    .disabled(start_pending || update_waiting)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.start_recording(window, cx)
                                    })),
                            )
                            .child(
                                Button::new("panel-library")
                                    .map(|button| {
                                        kit::wrapping_action(
                                            button,
                                            i18n::t_in(locale, Key::PanelControlsOpenLibrary),
                                            kit::CONTROL_MD,
                                        )
                                    })
                                    .ghost()
                                    .on_click(cx.listener(|this, _, _, cx| this.open_library(cx))),
                            ),
                    )
                    .when(update_waiting, |el| {
                        el.child(kit::status_line(
                            "panel-update-hold",
                            kit::StatusKind::Attention,
                            i18n::t_in(locale, Key::RecordUpdateHeld),
                            cx,
                        ))
                        .child(
                            Button::new("panel-open-updates")
                                .map(|button| {
                                    kit::wrapping_action(
                                        button,
                                        i18n::t_in(locale, Key::RecordRecoveryUpdates),
                                        kit::CONTROL_MD,
                                    )
                                })
                                .outline()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |_, cx| {
                                        cx.emit(crate::state::AppEvent::OpenSettings(Some(
                                            crate::state::SettingsPage::Updates,
                                        )))
                                    });
                                })),
                        )
                    })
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
                        i18n::t_in(locale, Key::PanelControlsConnecting)
                    } else {
                        i18n::t_in(locale, Key::PanelControlsDisconnected)
                    },
                    false,
                    None,
                    None,
                    cx,
                ));
            }
            let upper = content
                .flex_none()
                .when(!compact, |el| el.border_b_1().border_color(theme.border));
            // Leave room for warnings and saved recordings when the idle
            // controls wrap on a narrow panel. Compact has its own scroller.
            header = Some(if !compact && narrow {
                scroll_header(upper, if attention.is_empty() { 0.8 } else { 0.5 })
            } else {
                upper
            });
            content = div()
                .id("panel-idle-body")
                .w_full()
                .px_4()
                .py_2()
                .flex()
                .flex_col()
                .gap_2()
                .child(crate::ui::heading(
                    "panel-recordings",
                    i18n::t_in(locale, Key::PanelControlsRecordings),
                ))
                .when(model.stopped.is_empty() && model.saved.is_empty(), |el| {
                    el.child(text_line(
                        "panel-empty",
                        Role::Label,
                        i18n::t_in(locale, Key::PanelControlsEmpty),
                    ))
                });
        }
        if !compact && !active {
            content = content.children(self.unsent_drafts(cx));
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
            .aria_label(window_title_in(locale))
            .children(countdown)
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
                .aria_label(i18n::t_in(locale, Key::ActivityBadgeAttention))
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
                    crate::ui::heading(
                        "panel-attention-heading",
                        i18n::t_in(locale, Key::ActivityBadgeAttention),
                    )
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
            // While the timer is pinned, put its explanation first.
            let (before, after) = if stopping {
                (attention, None)
            } else {
                (None, attention)
            };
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
                            .children(before.map(kit::focus_target))
                            .children(header.map(kit::focus_target))
                            .children(after.map(kit::focus_target))
                            .children(content)
                            .children(scrolling_footer.map(kit::focus_context)),
                    )
                    .child(kit::vertical_scrollbar(scroll)),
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
                            .child(kit::vertical_scrollbar(&self.details_scroll))
                            .into_any_element()
                    } else {
                        content.into_any_element()
                    }
                }))
        }
        .children(footer);
        crate::ui::chrome::framed_panel(window_title_in(locale), root, window).into_any_element()
    }
}
