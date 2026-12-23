//! The Live view (D13): the recording panel drawn in the main window.
//!
//! - It is a second surface of the same recording, never a copy: the
//!   agent's state, the `record.live` turns and the meters stay in the shared
//!   `DaemonClient`, and every control goes through the panel's own request
//!   fences and statuses. Leaving the view, or closing the main window, never
//!   stops capture; Floating controls and Compact show the same session.
//! - Idle, the header holds the meeting title and spoken language the next
//!   recording starts with; the visor says whether recording can start and
//!   why not; the body shows the next calendar event only when the agenda has
//!   one, then the privacy note.
//! - Capturing, the visor holds the meters, Bookmark, Pause / Resume and Stop
//!   and save (no shortcut). The transcript card, the note field and the right
//!   rail (Speaking now, People in this call, Bookmarks) follow. Below 65 rem
//!   the rail hides and the people move to a strip under the transcript (D9).
//! - Nothing here animates or redraws by itself: the panel's clock ticks once
//!   a second only while the view is the route and something counts.

use broscribe_integrations::calendar::upcoming::{UpcomingCalendar, UpcomingEvent};
use gpui::assets::IconName;
use gpui::{FocusHandle, Task, rems};

use super::render::visor;
use super::*;
use crate::ui::select::AUTO_LANGUAGE_TAG;
use kit::{SPACE_1, SPACE_2, SPACE_3};

/// The width below which the rail hides, as the sidebar's icon rail (D9).
const LIVE_RAIL_BREAKPOINT_REMS: f32 = 65.;
/// How often the next calendar event is read again while the view is shown.
const CALENDAR_REFRESH: Duration = Duration::from_secs(30);

/// What only the Live view keeps: the next recording's title and language,
/// the next calendar event, and whether the view is the route.
pub(in crate::views::panel) struct LiveSurface {
    title: Entity<InputState>,
    /// The calendar title (trimmed) last written into `title`: a draft that
    /// differs is the user's, and a new event never replaces it.
    title_seed: String,
    /// The spoken language chosen for the next recording; `None` follows
    /// the configured default, `Some("")` is Automatic.
    language: Option<String>,
    next: Option<UpcomingEvent>,
    calendar_read: Option<Task<()>>,
    calendar_tick: Option<Task<()>>,
    /// Whether the agent was connected when the calendar was last followed:
    /// a reconnection reads it again at once.
    calendar_online: bool,
    /// Discard's own focus: Escape in the title field never lands on it.
    discard_focus: FocusHandle,
    pub(in crate::views::panel) presented: bool,
}

impl LiveSurface {
    pub(in crate::views::panel) fn new(
        window: &mut Window,
        cx: &mut Context<RecordingPanel>,
    ) -> Self {
        let title =
            cx.new(|cx| InputState::new(window, cx).placeholder(i18n::t(Key::PanelTitleInput, cx)));
        Self {
            title,
            title_seed: String::new(),
            language: None,
            next: None,
            calendar_read: None,
            calendar_tick: None,
            calendar_online: false,
            discard_focus: cx.focus_handle(),
            presented: false,
        }
    }

    /// The next recording's title field.
    pub(in crate::views::panel) fn title_input(&self) -> &Entity<InputState> {
        &self.title
    }

    /// The title the next recording starts with.
    #[cfg(test)]
    pub(in crate::views::panel) fn title_draft(&self, cx: &App) -> String {
        self.title.read(cx).value().to_string()
    }

    /// Whether the next calendar event is being followed (read now and
    /// every 30 s).
    #[cfg(test)]
    pub(in crate::views::panel) fn calendar_polling(&self) -> bool {
        self.calendar_tick.is_some()
    }

    #[cfg(test)]
    pub(in crate::views::panel) fn discard_focus(&self) -> &FocusHandle {
        &self.discard_focus
    }

    /// The spoken language chosen for the next recording.
    #[cfg(test)]
    pub(in crate::views::panel) fn language_draft(&self) -> Option<&str> {
        self.language.as_deref()
    }

    #[cfg(test)]
    pub(in crate::views::panel) fn choose_language(&mut self, language: &str) {
        self.language = Some(language.to_owned());
    }
}

impl RecordingPanel {
    /// Whether the Live view follows the next calendar event.
    #[cfg(test)]
    pub(crate) fn live_calendar_polling(&self) -> bool {
        self.live
            .as_ref()
            .is_some_and(LiveSurface::calendar_polling)
    }

    /// Whether this panel sent (or is sending) a start.
    #[cfg(test)]
    pub(crate) fn start_requested(&self) -> bool {
        self.controls
            .contains_key(&ControlKey::new(Control::Start, None))
    }

    /// The Live view's title field for the next recording.
    #[cfg(test)]
    pub(crate) fn live_title_input(&self) -> Option<Entity<InputState>> {
        self.live.as_ref().map(|live| live.title.clone())
    }
}

/// The main windows' Live views, so Quit and Uninstall find their drafts.
#[derive(Default)]
struct LivePanels(Vec<(gpui::AnyWindowHandle, WeakEntity<RecordingPanel>)>);

impl gpui::Global for LivePanels {}

/// Every Live view still open, with its window.
pub(in crate::views::panel) fn live_panels(
    cx: &App,
) -> Vec<(gpui::AnyWindowHandle, Entity<RecordingPanel>)> {
    cx.try_global::<LivePanels>()
        .map(|panels| {
            panels
                .0
                .iter()
                .filter_map(|(window, panel)| Some((*window, panel.upgrade()?)))
                .collect()
        })
        .unwrap_or_default()
}

/// "14:00 · 30 min · Ana, Ben, Cleo · App" for the next calendar event.
fn event_line(locale: Locale, event: &UpcomingEvent) -> String {
    let start = event.start.fixed_offset();
    let mut parts = vec![crate::ui::format::local_time_in(locale, &start)];
    let seconds = (event.end - event.start).num_seconds();
    if seconds > 0 {
        parts.push(crate::ui::format::length_in(locale, seconds as f64));
    }
    let names: Vec<&str> = event
        .attendees
        .iter()
        .filter(|attendee| !attendee.attendee.is_self)
        .filter_map(|attendee| {
            attendee
                .attendee
                .name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
        })
        .take(3)
        .collect();
    if !names.is_empty() {
        parts.push(names.join(", "));
    }
    parts.extend(event.app.clone().filter(|app| !app.trim().is_empty()));
    parts.join(" · ")
}

fn event_title(event: &UpcomingEvent) -> Option<&str> {
    event
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
}

impl RecordingPanel {
    /// The panel as the main window's Live view. It never closes, resizes or
    /// retitles its window, and it starts hidden until [`Self::present_live`].
    pub(crate) fn embedded(
        daemon: Entity<DaemonClient>,
        notifications: Entity<NotificationHost>,
        state: Entity<AppState>,
        agent: Entity<AgentStarter>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let panel = Self::build(daemon, notifications, state, agent, true, window, cx);
        let entry = (window.window_handle(), cx.entity().downgrade());
        let panels = &mut cx.default_global::<LivePanels>().0;
        panels.retain(|(_, panel)| panel.upgrade().is_some());
        panels.push(entry);
        panel
    }

    /// The Live view became, or stopped being, the route: only then does
    /// it tick and read the calendar.
    pub(crate) fn present_live(
        &mut self,
        presented: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if live.presented == presented {
            return;
        }
        live.presented = presented;
        self.visible = presented && window.is_visible();
        self.sync_ticker(cx);
        self.sync_live_calendar(window, cx);
        cx.notify();
    }

    /// The next calendar event matters only while the Live view is shown
    /// and nothing is recording.
    fn live_calendar_wanted(&self, cx: &App) -> bool {
        self.visible
            && self.model(cx).recording.is_none()
            && self.live.as_ref().is_some_and(|live| live.presented)
    }

    /// Follows the next calendar event while it matters: read at once, then
    /// every 30 s; read again at once when the agent reconnects without an
    /// event shown. Otherwise nothing is read.
    pub(in crate::views::panel) fn sync_live_calendar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let wanted = self.live_calendar_wanted(cx);
        let connected = self.daemon.read(cx).connected;
        let Some(live) = self.live.as_mut() else {
            return;
        };
        let reconnected = connected && !live.calendar_online;
        live.calendar_online = connected;
        if !wanted {
            live.calendar_tick = None;
            live.calendar_read = None;
            return;
        }
        if live.calendar_tick.is_some() {
            if reconnected {
                self.refresh_live_calendar(window, cx);
            }
            return;
        }
        live.calendar_tick = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(CALENDAR_REFRESH).await;
                if this
                    .update_in(cx, |this, window, cx| {
                        this.refresh_live_calendar(window, cx)
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
        self.refresh_live_calendar(window, cx);
    }

    /// Reads the next calendar event (the first that has not ended) from the
    /// agent's calendar snapshot. Without the agent there is none to show.
    fn refresh_live_calendar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.live_calendar_wanted(cx) {
            return;
        }
        let daemon = self.daemon.read(cx);
        let connected = daemon.connected;
        let Some(live) = self.live.as_ref() else {
            return;
        };
        if live.calendar_read.is_some() {
            return;
        }
        if !connected {
            self.set_next_event(None, window, cx);
            return;
        }
        let root = self.state.read(cx).library().root().to_owned();
        let read = daemon.request(
            Call::CalendarUpcoming {
                include_active: true,
                include_today: false,
                limit: 1,
                library: Some(root),
            },
            cx,
        );
        let task = cx.spawn_in(window, async move |this, cx| {
            let value = read.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(live) = this.live.as_mut() {
                    live.calendar_read = None;
                }
                let now = chrono::Utc::now();
                let next = value
                    .ok()
                    .and_then(|value| serde_json::from_value::<UpcomingCalendar>(value).ok())
                    .and_then(|calendar| calendar.events.into_iter().find(|e| e.end > now));
                this.set_next_event(next, window, cx);
            });
        });
        if let Some(live) = self.live.as_mut() {
            live.calendar_read = Some(task);
        }
    }

    /// Shows `next` and offers its title for the next recording, unless the
    /// user typed their own.
    pub(in crate::views::panel) fn set_next_event(
        &mut self,
        next: Option<UpcomingEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        if live.next == next {
            return;
        }
        let seed = next
            .as_ref()
            .and_then(event_title)
            .unwrap_or_default()
            .trim()
            .to_owned();
        let draft = live.title.read(cx).value().trim().to_owned();
        if draft == live.title_seed && seed != live.title_seed {
            live.title
                .update(cx, |input, cx| input.set_value(seed.clone(), window, cx));
            live.title_seed = seed;
        }
        live.next = next;
        cx.notify();
    }

    /// Starts a recording with the title and language shown in the header.
    /// Automatic is sent as `auto`, which overrides a configured default
    /// language at start.
    pub(in crate::views::panel) fn start_live(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(live) = self.live.as_ref() else {
            return;
        };
        let typed = live.title.read(cx).value().to_string();
        let chosen = live.language.clone();
        let title = typed.trim().to_owned();
        let language = chosen.as_deref().map(|tag| {
            if tag.is_empty() {
                AUTO_LANGUAGE_TAG.to_owned()
            } else {
                tag.to_owned()
            }
        });
        let params = broscribe_ipc::RecordStartParams {
            title_detected: !title.is_empty() && title == live.title_seed,
            title: (!title.is_empty()).then_some(title),
            language,
            ..Default::default()
        };
        self.start_recording_with(params, window, cx, move |this, _, window, cx| {
            // The next recording starts from the defaults again; only what
            // was submitted is cleared.
            let Some(live) = this.live.as_mut() else {
                return;
            };
            if live.language == chosen {
                live.language = None;
            }
            if *live.title.read(cx).value() == *typed {
                live.title_seed.clear();
                live.next = None;
                live.title
                    .update(cx, |input, cx| input.set_value("", window, cx));
            }
        });
    }

    /// A title typed for the next recording (not the calendar's).
    pub(in crate::views::panel) fn live_title_edited(&self, cx: &App) -> bool {
        self.live.as_ref().is_some_and(|live| {
            let draft = live.title.read(cx).value().trim().to_owned();
            !draft.is_empty() && draft != live.title_seed
        })
    }

    /// Puts the calendar's title back in place of a typed one.
    pub(in crate::views::panel) fn reset_live_title(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(live) = self.live.as_ref() {
            let seed = live.title_seed.clone();
            live.title
                .update(cx, |input, cx| input.set_value(seed, window, cx));
        }
    }

    /// Start recording from the keyboard or menu while the Live view is
    /// shown: the same start as its button, with its title and language.
    /// `false` when the view can't take it (recording, or no Live view).
    pub(crate) fn live_begin_recording(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.live.is_none()
            || self.model(cx).recording.is_some()
            || self.start_disabled_reason(cx).is_some()
        {
            return false;
        }
        self.start_live(window, cx);
        true
    }

    /// Bookmark from the keyboard or menu while the Live view is shown: the
    /// same as its visor button, which leaves the note draft alone.
    pub(crate) fn live_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(session) = self.model(cx).active_session().map(str::to_owned) else {
            return false;
        };
        if self.live.is_none() || !self.daemon.read(cx).connected {
            return false;
        }
        self.bookmark_for(&session, true, window, cx);
        true
    }

    /// The configured default language, or "" for Automatic.
    fn idle_language<'a>(&self, cx: &'a App) -> &'a str {
        self.state
            .read(cx)
            .config()
            .default_language
            .as_deref()
            .filter(|code| *code != AUTO_LANGUAGE_TAG)
            .unwrap_or_default()
    }

    fn start_disabled_reason(&self, cx: &App) -> Option<SharedString> {
        let daemon = self.daemon.read(cx);
        let reason = if !daemon.connected {
            Key::PanelLiveDisconnected
        } else if crate::menu::update_waiting(cx) {
            Key::RecordUpdateHeld
        } else if self.pending(Control::Start, None) || daemon.record_start_pending() {
            Key::RecordPendingStarting
        } else {
            return None;
        };
        Some(i18n::t(reason, cx).into())
    }

    /// Start recording: on the visor it uses the visor's buttons, below it
    /// (after a recording) the desk's.
    fn live_start_button(&self, primary: bool, on_visor: bool, cx: &Context<Self>) -> Button {
        let disabled_reason = self.start_disabled_reason(cx);
        let starting =
            self.pending(Control::Start, None) || self.daemon.read(cx).record_start_pending();
        let show_tooltip = disabled_reason.is_none();
        kit::design_button(
            "live-start",
            i18n::t(
                if starting {
                    Key::RecordButtonStarting
                } else {
                    Key::RecordButtonStart
                },
                cx,
            ),
            kit::ActionStyle {
                // A held Start is a plain outline: a disabled visor button
                // would show no focus ring.
                variant: match (show_tooltip, primary, on_visor) {
                    (false, _, _) | (true, false, false) => kit::ActionVariant::Outline,
                    (true, true, true) => kit::ActionVariant::VisorPrimary,
                    (true, false, true) => kit::ActionVariant::Visor,
                    (true, true, false) => kit::ActionVariant::Primary,
                },
                disabled_reason,
                ..Default::default()
            },
            cx,
            |this, window, cx| this.start_live(window, cx),
        )
        .debug_selector(|| "live-start".into())
        .when(show_tooltip, |button| {
            button.tooltip_with_action(
                i18n::t(Key::RecordButtonStart, cx),
                &crate::menu::BeginRecording,
                None,
            )
        })
    }

    fn live_language_picker(&self, cx: &Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let label = i18n::t_in(locale, Key::LiveSpokenLanguage);
        let connected = self.daemon.read(cx).connected;
        let picker = match self.model(cx).recording.as_ref() {
            Some(recording) => {
                let session = recording.session_id.clone();
                let selected = self.shown_language(cx);
                let shown = selected.to_owned();
                let target = session.clone();
                crate::ui::select::Picker::languages(
                    SharedString::from(format!("live-language-{session}")),
                    label,
                    &self.preferred_languages,
                    selected,
                    cx,
                    move |this, value, window, cx| {
                        this.set_language(&target, &shown, value, window, cx);
                    },
                )
                .disabled(!connected || self.pending(Control::Language, Some(&session)))
            }
            None => {
                let selected = self
                    .live
                    .as_ref()
                    .and_then(|live| live.language.as_deref())
                    .unwrap_or_else(|| self.idle_language(cx));
                crate::ui::select::Picker::languages(
                    "live-language-idle",
                    label,
                    &self.preferred_languages,
                    selected,
                    cx,
                    |this, value, _, cx| {
                        if let Some(live) = this.live.as_mut() {
                            live.language = Some(value.to_owned());
                            cx.notify();
                        }
                    },
                )
            }
        };
        let muted = cx.theme().muted_foreground;
        div()
            .id("live-language")
            .debug_selector(|| "live-language".into())
            .flex()
            .flex_wrap()
            .items_center()
            .gap(SPACE_2)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(SPACE_1)
                    .text_color(muted)
                    .child(crate::ui::icons::icon(IconName::Globe))
                    .child(
                        text_line("live-language-label", Role::Label, label)
                            .text_role(TextRole::Caption)
                            .whitespace_nowrap(),
                    ),
            )
            .child(div().w(rems(12.)).max_w_full().child(picker))
    }

    fn live_header(&self, cx: &Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let model = self.model(cx);
        let recording = model.recording.clone();
        let muted = cx.theme().muted_foreground;
        let title = match &recording {
            Some(recording) => div()
                .flex_basis(rems(16.))
                .flex_grow(1.)
                .min_w_0()
                .max_w(rems(36.))
                .child(self.active_title(recording, cx))
                .into_any_element(),
            None => {
                let live = self.live.as_ref();
                let caption = live.and_then(|live| live.next.as_ref()).map(|event| {
                    let mut words = i18n::fmt_in(
                        locale,
                        Key::LiveStartsAt,
                        &[(
                            "time",
                            &crate::ui::format::local_time_in(locale, &event.start.fixed_offset()),
                        )],
                    );
                    if let Some(app) = event.app.as_deref().filter(|app| !app.trim().is_empty()) {
                        words.push_str(" · ");
                        words.push_str(app);
                    }
                    text_line("live-header-caption", Role::Label, words)
                        .text_role(TextRole::Caption)
                        .text_color(muted)
                });
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(SPACE_3)
                    .gap_y(SPACE_1)
                    .flex_basis(rems(16.))
                    .flex_grow(1.)
                    .min_w_0()
                    .children(live.map(|live| {
                        div().w(rems(18.)).max_w_full().child(kit::focus_target(
                            Input::new(&live.title)
                                .aria_label(i18n::t_in(locale, Key::MeetingHeaderTitle)),
                        ))
                    }))
                    .children(caption)
                    .into_any_element()
            }
        };
        let floating = recording.as_ref().map(|_| {
            div()
                .flex()
                .flex_wrap()
                .gap(SPACE_1)
                .child(kit::focus_target(
                    kit::design_button(
                        "live-floating-controls",
                        i18n::t_in(locale, Key::LiveFloatingControls),
                        kit::ActionStyle {
                            variant: kit::ActionVariant::Ghost,
                            before: Some(IconName::ExternalLink),
                            ..Default::default()
                        },
                        cx,
                        |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::menu::ShowFullRecordingControls),
                                cx,
                            );
                        },
                    )
                    .debug_selector(|| "live-floating-controls".into())
                    .tooltip(i18n::t_in(locale, Key::LiveFloatingHint)),
                ))
                .child(kit::focus_target(
                    kit::design_button(
                        "live-compact",
                        i18n::t_in(locale, Key::LiveCompact),
                        kit::ActionStyle {
                            variant: kit::ActionVariant::Ghost,
                            before: Some(IconName::Minimize),
                            ..Default::default()
                        },
                        cx,
                        |_, window, cx| {
                            window.dispatch_action(
                                Box::new(crate::menu::ShowCompactRecordingControls),
                                cx,
                            );
                        },
                    )
                    .debug_selector(|| "live-compact".into())
                    .tooltip(i18n::t_in(locale, Key::LiveCompactHint)),
                ))
        });
        div()
            .id("live-header")
            .debug_selector(|| "live-header".into())
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(SPACE_3)
            .gap_y(SPACE_2)
            .min_h(rems(3.25))
            .px_4()
            .py(SPACE_2)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(title)
            .child(self.live_language_picker(cx))
            .children(floating)
            .children(
                recording
                    .as_ref()
                    .and_then(|recording| {
                        self.status_for(Control::Language, &recording.session_id, cx)
                    })
                    .map(|status| div().w_full().child(status)),
            )
    }

    /// The visor: the capture with its controls, or whether one can start.
    fn live_visor(&self, cx: &Context<Self>) -> AnyElement {
        let locale = i18n::locale(cx);
        let daemon = self.daemon.read(cx);
        let connected = daemon.connected;
        let model = &daemon.panel;
        if let Some(recording) = model.recording.clone() {
            let session = recording.session_id.clone();
            return kit::stack()
                .w_full()
                .child(
                    self.recording_visor(&recording, cx)
                        .when(connected, |visor| {
                            visor.child(div().flex_none().child(self.compact_meters.clone()))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(SPACE_2)
                                .ml_auto()
                                .child(kit::focus_target(
                                    self.bookmark_button(&session, connected, true, cx),
                                ))
                                .child(self.capture_controls(&recording, cx)),
                        ),
                )
                .children(self.status_for(Control::Session, &session, cx))
                .children(self.status_for(Control::Discard, &session, cx))
                .children(self.status_for(Control::Note, &session, cx))
                .into_any_element();
        }
        if !connected {
            let connecting = matches!(
                AgentStartStatus::unavailable(daemon, self.agent.read(cx).status()),
                Some(AgentStartStatus::Connecting)
            );
            return visor(
                if connecting {
                    kit::Face::Waiting
                } else {
                    kit::Face::Failed
                },
                i18n::t_in(
                    locale,
                    if connecting {
                        Key::PanelControlsConnecting
                    } else {
                        Key::PanelControlsDisconnected
                    },
                ),
                false,
                None,
                None,
                cx,
            )
            .child(kit::focus_target(self.live_start_button(true, true, cx)))
            .into_any_element();
        }
        let (saved, stopped) = self.idle_selection(model);
        let shown_here = |session: &str| self.last_shown_session.as_deref() == Some(session);
        let after_recording =
            stopped.is_some() || saved.is_some_and(|saved| shown_here(&saved.session_id));
        if after_recording {
            let (visor, has_primary) = self.new_idle_visor(Key::LiveOpenInLibrary, cx);
            let saved_won = saved.is_some_and(|saved| shown_here(&saved.session_id));
            let fraction = (!saved_won)
                .then_some(stopped)
                .flatten()
                .and_then(|stopped| match stopped.state {
                    StoppedRecordingState::Running { fraction } => fraction,
                    _ => None,
                });
            return kit::stack()
                .w_full()
                .child(visor)
                .children(fraction.map(|fraction| {
                    kit::progress(
                        "live-saving-progress",
                        i18n::t_in(locale, Key::RecordSavingTranscribing),
                        fraction as f32,
                    )
                }))
                .child(kit::focus_target(self.live_start_button(
                    !has_primary,
                    false,
                    cx,
                )))
                .into_any_element();
        }
        let access = model.access;
        let ready = access.microphone == broscribe_ipc::protocol::CapturePermission::Granted
            && access.system_audio == broscribe_ipc::protocol::CapturePermission::Granted;
        visor(
            kit::Face::Ready,
            i18n::t_in(locale, Key::VisorReady),
            false,
            None,
            ready.then(|| i18n::t_in(locale, Key::LiveReadyDetail).to_owned()),
            cx,
        )
        .child(kit::focus_target(self.live_start_button(true, true, cx)))
        .into_any_element()
    }

    /// The idle body: what needs attention, the next calendar event when
    /// there is one, and the privacy note.
    fn live_idle_body(&self, attention: Vec<AnyElement>, cx: &Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let muted = cx.theme().muted_foreground;
        let next = self
            .live
            .as_ref()
            .and_then(|live| live.next.as_ref())
            .map(|event| {
                let title = event_title(event)
                    .unwrap_or_else(|| i18n::t_in(locale, Key::TodayCalendarUntitled))
                    .to_owned();
                div()
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .child(
                        crate::ui::subheading(
                            "live-next-heading",
                            i18n::t_in(locale, Key::LiveNextMeeting),
                        )
                        .text_role(TextRole::Caption)
                        .text_color(muted),
                    )
                    .child(
                        kit::desk_card("live-next-event", cx)
                            .debug_selector(|| "live-next-event".into())
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(SPACE_3)
                            .p(kit::SPACE_4)
                            .child(crate::ui::icons::icon(IconName::Calendar))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_basis(rems(12.))
                                    .flex_grow(1.)
                                    .min_w_0()
                                    .child(
                                        text_line("live-next-title", Role::Heading, title)
                                            .aria_level(3)
                                            .text_role(TextRole::Subheading)
                                            .whitespace_normal(),
                                    )
                                    .child(
                                        text_line(
                                            "live-next-line",
                                            Role::Label,
                                            event_line(locale, event),
                                        )
                                        .text_role(TextRole::Caption)
                                        .text_color(muted)
                                        .whitespace_normal(),
                                    ),
                            )
                            .child(kit::focus_target(
                                kit::design_button(
                                    "live-record-this",
                                    i18n::t_in(locale, Key::LiveRecordThis),
                                    kit::ActionStyle {
                                        disabled_reason: self.start_disabled_reason(cx),
                                        ..Default::default()
                                    },
                                    cx,
                                    |this, window, cx| this.start_live(window, cx),
                                )
                                .debug_selector(|| "live-record-this".into()),
                            )),
                    )
            });
        div()
            .id("live-idle")
            .debug_selector(|| "live-idle".into())
            .w_full()
            .max_w(rems(36.))
            .mx_auto()
            .px_4()
            .py(kit::SPACE_6)
            .flex()
            .flex_col()
            .gap(kit::SPACE_4)
            .children((!attention.is_empty()).then(|| live_attention(attention, cx)))
            .children({
                // Drafts left from the recording that ended, so the next
                // start never drops them unseen.
                let drafts = self.unsent_drafts(cx);
                (!drafts.is_empty()).then(|| {
                    div()
                        .id("live-unsent")
                        .debug_selector(|| "live-unsent".into())
                        .flex()
                        .flex_col()
                        .gap(SPACE_2)
                        .children(drafts)
                })
            })
            .children(next)
            .children({
                // Stopped and saved recordings with their own results, and
                // results about recordings the agent no longer lists.
                let rows: Vec<AnyElement> = self
                    .stopped_rows(cx)
                    .into_iter()
                    .map(|row| kit::focus_target(row).into_any_element())
                    .chain(self.unlisted_statuses(cx))
                    .collect();
                (!rows.is_empty()).then(|| {
                    div()
                        .id("live-recordings")
                        .debug_selector(|| "live-recordings".into())
                        .flex()
                        .flex_col()
                        .gap(SPACE_2)
                        .child(
                            crate::ui::heading(
                                "live-recordings-heading",
                                i18n::t_in(locale, Key::PanelControlsRecordings),
                            )
                            .text_role(TextRole::Label),
                        )
                        .children(rows)
                })
            })
            .child(
                text_line(
                    "live-privacy",
                    Role::Label,
                    i18n::t_in(locale, Key::LivePrivacy),
                )
                .debug_selector(|| "live-privacy".into())
                .text_role(TextRole::Caption)
                .text_color(muted)
                .whitespace_normal(),
            )
    }

    /// The rail's bookmarks, in recording order.
    fn live_bookmarks(&self, cx: &Context<Self>) -> impl IntoElement {
        use broscribe_ipc::protocol::RecordingMarkKind;
        let locale = i18n::locale(cx);
        let muted = cx.theme().muted_foreground;
        let model = self.model(cx);
        let marks: Vec<_> = model
            .recording
            .iter()
            .flat_map(|recording| recording.marks.iter())
            .filter(|mark| mark.kind == RecordingMarkKind::Bookmark)
            .map(|mark| {
                let kept = model.keeps_line_at(mark.at_s);
                (mark.number, mark.at_s, mark.text.clone(), kept)
            })
            .collect();
        let title = i18n::t_in(locale, Key::LiveBookmarks);
        div()
            .id("live-bookmarks")
            .debug_selector(|| "live-bookmarks".into())
            .flex()
            .flex_col()
            .gap(SPACE_1)
            .child(
                crate::ui::subheading("live-bookmarks-heading", title)
                    .text_role(TextRole::Caption)
                    .font_weight(gpui::FontWeight::SEMIBOLD),
            )
            .when(marks.is_empty(), |el| {
                el.child(
                    text_line(
                        "live-bookmarks-empty",
                        Role::Label,
                        i18n::t_in(locale, Key::LiveNoBookmarks),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(muted)
                    .whitespace_normal(),
                )
            })
            .when(!marks.is_empty(), |el| {
                el.child(
                    div()
                        .id("live-bookmark-list")
                        .role(Role::List)
                        .aria_label(title)
                        .flex()
                        .flex_col()
                        .gap(SPACE_1)
                        .children(marks.into_iter().map(|(number, at_s, text, kept)| {
                            let label = if text.trim().is_empty() {
                                i18n::t_in(locale, Key::MeetingLineBookmark).to_owned()
                            } else {
                                text
                            };
                            let spoken = i18n::fmt_in(
                                locale,
                                Key::PanelLiveMarkText,
                                &[
                                    ("kind", i18n::t_in(locale, Key::MeetingLineBookmark)),
                                    ("position", &spoken_position_in(locale, at_s)),
                                    ("text", &label),
                                ],
                            );
                            div()
                                .id(("live-bookmark-row", number as usize))
                                .role(Role::ListItem)
                                .child(kit::focus_target(
                                    crate::ui::type_scale::tabular(kit::design_button(
                                        ("live-bookmark", number as usize),
                                        format!("{} · {label}", format_clock(at_s)),
                                        kit::ActionStyle {
                                            variant: kit::ActionVariant::Ghost,
                                            size: kit::ActionSize::Small,
                                            disabled_reason: (!kept).then(|| {
                                                i18n::t_in(locale, Key::LiveBookmarkGone).into()
                                            }),
                                            ..Default::default()
                                        },
                                        cx,
                                        move |this, window, cx| {
                                            this.show_live_mark(number, window, cx)
                                        },
                                    ))
                                    .justify_start()
                                    .accessibility_label(spoken)
                                    .when(kept, |button| {
                                        button.tooltip(i18n::t_in(
                                            locale,
                                            Key::MeetingVoiceShowTranscript,
                                        ))
                                    })
                                    .debug_selector(move || format!("live-bookmark-{number}")),
                                ))
                        })),
                )
            })
    }

    /// "Note at 00:35", the note field and Add note.
    fn live_note_row(&self, session: &str, cx: &Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let connected = self.daemon.read(cx).connected;
        let elapsed = self.model(cx).elapsed_s(Instant::now());
        let at = i18n::fmt_in(
            locale,
            Key::PanelLiveNoteAt,
            &[("time", &format_clock(elapsed))],
        );
        let empty = self.drafts.note.read(cx).value().trim().is_empty();
        let target = session.to_owned();
        div()
            .id("live-note-row")
            .debug_selector(|| "live-note-row".into())
            .role(Role::Group)
            .aria_label(i18n::t_in(locale, Key::PanelLiveNotesBookmarks))
            .flex_none()
            .flex()
            .flex_col()
            .gap(SPACE_1)
            .px_4()
            .py(SPACE_2)
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                text_line("live-note-time", Role::Label, at.clone())
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(SPACE_2)
                    .child(
                        div()
                            .debug_selector(|| "live-note-field".into())
                            .flex_1()
                            .flex_basis(rems(10.))
                            .min_w_0()
                            .child(kit::focus_target(
                                Input::new(&self.drafts.note)
                                    .aria_label(at)
                                    .disabled(!connected),
                            )),
                    )
                    .child(kit::focus_target(
                        kit::design_button(
                            "live-add-note",
                            i18n::t_in(locale, Key::LiveAddNote),
                            kit::ActionStyle {
                                disabled_reason: (!connected)
                                    .then(|| i18n::t_in(locale, Key::PanelLiveDisconnected).into()),
                                ..Default::default()
                            },
                            cx,
                            move |this, window, cx| this.submit_note(&target, window, cx),
                        )
                        .debug_selector(|| "live-add-note".into())
                        .when(connected, |button| {
                            kit::disable_action(
                                button,
                                empty || self.pending(Control::Note, Some(session)),
                                cx,
                            )
                        }),
                    ))
                    .child(kit::focus_target(self.live_discard_button(session, cx))),
            )
    }

    /// Discard asks first and says capture continues until confirmed.
    fn live_discard_button(&self, session: &str, cx: &Context<Self>) -> Button {
        let locale = i18n::locale(cx);
        let connected = self.daemon.read(cx).connected;
        let busy = self.pending(Control::Discard, Some(session));
        let target = session.to_owned();
        kit::design_button(
            "live-discard",
            i18n::t_in(locale, Key::PanelLiveDiscard),
            kit::ActionStyle {
                variant: kit::ActionVariant::Ghost,
                before: Some(IconName::Trash),
                disabled_reason: if !connected {
                    Some(i18n::t_in(locale, Key::PanelLiveDisconnected).into())
                } else if busy {
                    Some(i18n::t_in(locale, Key::PanelLiveWaitAction).into())
                } else {
                    None
                },
                ..Default::default()
            },
            cx,
            move |this, window, cx| {
                if this.discard_confirm.is_none()
                    && this.model(cx).discardable(&target)
                    && let Some(opener) = this.live.as_ref().map(|live| live.discard_focus.clone())
                {
                    this.present_discard(target.clone(), opener, window, cx);
                    cx.notify();
                }
            },
        )
        .debug_selector(|| "live-discard".into())
        .when_some(self.live.as_ref(), |button, live| {
            button.track_focus(&live.discard_focus)
        })
    }

    /// The Live view, drawn in place of the recording window's layout.
    pub(super) fn render_live(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let locale = i18n::locale(cx);
        let journal_rows = self.library_journal_rows(window, cx);
        let wide = window.viewport_size().width / window.rem_size() >= LIVE_RAIL_BREAKPOINT_REMS;
        let capturing = self.model(cx).recording.is_some();
        // Stacked in the rail; wrapped in the strip under the transcript.
        let dock = capturing
            .then(|| self.speaking_dock(wide, false, window, cx))
            .flatten();
        let (mut attention, informational, _) = self.attention_items(journal_rows, false, cx);
        let connected = self.daemon.read(cx).connected;
        if !capturing && connected && crate::menu::update_waiting(cx) {
            attention.push(
                kit::stack()
                    .child(kit::status_line(
                        "live-update-hold",
                        kit::StatusKind::Attention,
                        i18n::t_in(locale, Key::RecordUpdateHeld),
                        cx,
                    ))
                    .child(kit::focus_target(kit::design_button(
                        "live-open-updates",
                        i18n::t_in(locale, Key::RecordRecoveryUpdates),
                        kit::ActionStyle::default(),
                        cx,
                        |this, _, cx| {
                            this.state.update(cx, |_, cx| {
                                cx.emit(AppEvent::OpenSettings(Some(SettingsPage::Updates)));
                            });
                        },
                    )))
                    .into_any_element(),
            );
        }
        if let Some(recording) = self.model(cx).recording.clone().filter(|_| connected) {
            // What a track lost, with its explanation and recovery.
            let problems = self.track_problems(&recording, cx);
            attention.splice(0..0, problems);
        }
        if !capturing {
            attention.extend(self.status_line(&ControlKey::new(Control::Start, None), cx));
            attention.extend(self.start_refusal.as_ref().and_then(|refusal| {
                kit::start_recovery_button("live-start-recovery", refusal, &self.state, cx)
                    .map(IntoElement::into_any_element)
            }));
            attention.extend(informational);
        }
        let countdown = self
            .model(cx)
            .recording
            .clone()
            .filter(|_| connected)
            .and_then(|recording| self.stop_countdown_bar(&recording, cx));
        let header = self.live_header(cx);
        let visor = self.live_visor(cx);
        let body = match self.model(cx).recording.clone() {
            Some(recording) => {
                let session = recording.session_id.clone();
                let rendered = (
                    self.model(cx).rows_revision(),
                    self.library_link_revision(cx),
                );
                let (now, people, keys) = dock.map_or_else(
                    || (None, None, dock_view::DockKeys::default()),
                    |dock| (Some(dock.now), Some(dock.people), dock.keys),
                );
                let card = self.transcript_card(&session, false, rendered, keys, None, window, cx);
                // Speaking now and the people sit in the rail, or under the
                // transcript when the rail is hidden.
                let (strip, (now, people)) = if wide {
                    ((None, None), (now, people))
                } else {
                    ((now, people), (None, None))
                };
                let main = div()
                    .id("live-main")
                    .debug_selector(|| "live-main".into())
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .px_4()
                    .pt(SPACE_2)
                    .children((!attention.is_empty()).then(|| live_attention(attention, cx)))
                    .child(card)
                    .children(strip.0)
                    .children(strip.1.map(|people| {
                        kit::focus_target(
                            div()
                                .id("live-people-strip")
                                .debug_selector(|| "live-people-strip".into())
                                .flex_none()
                                .child(people),
                        )
                    }))
                    .when(connected, |el| {
                        el.children(self.docked_line_picker(window, cx))
                    })
                    .children(self.transcript_menu_layer(window));
                let rail = wide.then(|| {
                    div()
                        .id("live-rail")
                        .debug_selector(|| "live-rail".into())
                        .role(Role::Group)
                        .aria_label(i18n::t_in(locale, Key::PanelDockPeople))
                        .w(rems(17.))
                        .flex_none()
                        .flex()
                        .flex_col()
                        .gap(kit::SPACE_4)
                        .px(SPACE_2)
                        .py(SPACE_2)
                        .border_l_1()
                        .border_color(cx.theme().border)
                        .children(now)
                        .children(people.map(|people| {
                            kit::focus_target(div().id("live-rail-people").child(people))
                        }))
                        .child(div().px(SPACE_2).child(self.live_bookmarks(cx)))
                });
                div()
                    .id("live-body")
                    .debug_selector(|| "live-body".into())
                    .w_full()
                    .flex_grow(1.)
                    .flex_shrink(0.)
                    .min_h(rems(16.))
                    .flex()
                    .flex_col()
                    .child(div().flex_1().min_h_0().flex().child(main).children(rail))
                    .child(self.live_note_row(&session, cx))
                    .into_any_element()
            }
            None => self.live_idle_body(attention, cx).into_any_element(),
        };
        div()
            .id("live-view")
            .debug_selector(|| "live-view".into())
            .role(Role::Group)
            .aria_label(i18n::t_in(locale, Key::NavLive))
            .size_full()
            .min_h_0()
            .flex()
            .flex_col()
            .text_role(TextRole::Body)
            .text_color(cx.theme().foreground)
            .children(countdown)
            .child(header)
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        kit::scroll_y("live-page")
                            .track_scroll(&self.live_scroll)
                            .debug_selector(|| "live-page".into())
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex_none()
                                    .px_4()
                                    .pt(SPACE_3)
                                    .pb(SPACE_2)
                                    .child(visor),
                            )
                            .child(body),
                    )
                    .child(kit::vertical_scrollbar(&self.live_scroll)),
            )
            .into_any_element()
    }
}

/// What needs attention, as one labelled group.
fn live_attention(items: Vec<AnyElement>, cx: &App) -> impl IntoElement {
    div()
        .id("live-attention")
        .debug_selector(|| "live-attention".into())
        .role(Role::Group)
        .aria_label(i18n::t(Key::ActivityBadgeAttention, cx))
        .flex_none()
        .flex()
        .flex_col()
        .gap(SPACE_2)
        .child(
            crate::ui::heading(
                "live-attention-heading",
                i18n::t(Key::ActivityBadgeAttention, cx),
            )
            .text_role(TextRole::Label),
        )
        .children(items.into_iter().map(kit::focus_target))
}
