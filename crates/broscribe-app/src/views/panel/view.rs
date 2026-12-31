//! Recording panel state, focus and actions. The render module consumes these
//! without owning the agent requests or their fences.

pub(super) mod live;
mod render;
pub(super) use render::{CompactLiveMeters, TranscriptView};

use super::*;
use crate::launch::AgentStartStatus;
use crate::state::{AppEvent, SettingsPage};
use crate::ui::Spoken as _;
use crate::ui::kit::Switch;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use broscribe_ipc::JournalResolution;
use broscribe_ipc::recording_words::{
    JOURNAL_LIBRARY_UNKNOWN, JOURNAL_OPEN_CHUNK_MISSING, journal_library_issue,
    visible_meeting_title,
};
use gpui::Focusable as _;
use gpui::base::ElementExt as _;
use gpui::component::Sizable as _;
use gpui::component::WindowExt as _;

fn format_partial_preview_summary(locale: Locale, value: &serde_json::Value) -> String {
    let mut parts = Vec::new();
    if let Some(gaps) = value["missing_chunks"].as_array() {
        for gap in gaps {
            let track = i18n::t_in(
                locale,
                match gap["track"].as_str() {
                    Some("mic") => Key::PanelJournalTrackMic,
                    Some("system") => Key::PanelJournalTrackSystem,
                    _ => Key::PanelJournalTrackAudio,
                },
            );
            let at_s = format!("{:.1}", gap["at_s"].as_f64().unwrap_or(0.0));
            let line = match gap["known_min_duration_s"].as_f64() {
                Some(min_s) => {
                    let min_s = format!("{min_s:.1}");
                    i18n::fmt_in(
                        locale,
                        Key::PanelJournalMissingGapMin,
                        &[("track", track), ("at", &at_s), ("min", &min_s)],
                    )
                }
                None => i18n::fmt_in(
                    locale,
                    Key::PanelJournalMissingGapUnknown,
                    &[("track", track), ("at", &at_s)],
                ),
            };
            parts.push(line);
        }
    }
    if parts.is_empty() {
        i18n::t_in(locale, Key::PanelJournalMissingGeneric).into()
    } else {
        parts.join(" ")
    }
}

fn meeting_title_in(locale: Locale, title: Option<&str>) -> &str {
    visible_meeting_title(title, true)
        .unwrap_or_else(|| i18n::t_in(locale, Key::CommonUntitledMeeting))
}

fn stop_reason_text_in(locale: Locale, reason: &str) -> &'static str {
    let (code, _) = broscribe_ipc::recording_words::stop_notice(reason);
    i18n::t_in(locale, crate::notify::stop_reason_key(code))
}

fn mark_label_in(locale: Locale, kind: broscribe_ipc::protocol::RecordingMarkKind) -> &'static str {
    use broscribe_ipc::protocol::RecordingMarkKind;
    i18n::t_in(
        locale,
        match kind {
            RecordingMarkKind::Note => Key::MeetingLineNote,
            RecordingMarkKind::Bookmark => Key::MeetingLineBookmark,
        },
    )
}

/// "Bookmark at 2 seconds", with its text when it has one.
fn spoken_mark_in(locale: Locale, mark: &broscribe_ipc::protocol::RecordingMark) -> String {
    let kind = mark_label_in(locale, mark.kind);
    let position = spoken_position_in(locale, mark.at_s);
    if mark.text.trim().is_empty() {
        let key = Key::PanelLiveMarkAt;
        return i18n::fmt_in(locale, key, &[("kind", kind), ("position", &position)]);
    }
    i18n::fmt_in(
        locale,
        Key::PanelLiveMarkText,
        &[
            ("kind", kind),
            ("position", &position),
            ("text", &mark.text),
        ],
    )
}

fn speaker_input_in(locale: Locale, shown: &ShownTurn) -> String {
    i18n::fmt_in(
        locale,
        Key::PanelLiveNameSpeaker,
        &[
            ("time", &format_clock(shown.start_s)),
            ("track", track_label_in(locale, shown.track)),
        ],
    )
}

pub(super) enum ExclusionError {
    Apply(Key),
    Save(broscribe_core::Error),
}

impl ExclusionError {
    fn text_in(&self, locale: Locale) -> String {
        match self {
            Self::Apply(key) => i18n::t_in(locale, *key).into(),
            Self::Save(error) => failure_text(
                i18n::t_in(locale, Key::SettingsSaveFailed),
                &crate::jobs::core_user_text_in(locale, error),
                "",
            ),
        }
    }
}

struct LiveRowAction {
    action: LiveAction,
    id: &'static str,
    label: &'static str,
    shortcut: &'static str,
    description: String,
}

pub(crate) struct DiscardItemIds {
    pub(crate) audio: &'static str,
    pub(crate) transcript: &'static str,
    pub(crate) samples: &'static str,
    pub(crate) people: &'static str,
    pub(crate) frozen: &'static str,
}

pub(crate) fn populate_discard_items(
    spec: &mut kit::ConfirmSpec,
    frozen: Option<&std::path::Path>,
    locale: crate::i18n::Locale,
    ids: DiscardItemIds,
) {
    use crate::i18n::{self, Key};
    use kit::confirm_line as line;
    spec.goes = vec![
        line(
            ids.transcript,
            i18n::t_in(locale, Key::ActivityDiscardItemTranscript),
        ),
        line(
            ids.samples,
            i18n::t_in(locale, Key::ActivityDiscardItemSamples),
        ),
    ];
    spec.stays = vec![line(
        ids.people,
        i18n::t_in(locale, Key::ActivityDiscardItemPeople),
    )];
    if let Some(folder) = frozen {
        let folder = folder.display().to_string();
        spec.stays.insert(
            0,
            line(
                ids.frozen,
                i18n::fmt_in(
                    locale,
                    Key::ActivityDiscardItemFrozenAudio,
                    &[("folder", &folder)],
                ),
            ),
        );
    } else {
        spec.goes.insert(
            0,
            line(ids.audio, i18n::t_in(locale, Key::ActivityDiscardItemAudio)),
        );
    }
}

const PANEL_DISCARD_IDS: DiscardItemIds = DiscardItemIds {
    audio: "discard-audio",
    transcript: "discard-disclosure",
    samples: "discard-voice-samples",
    people: "discard-people",
    frozen: "discard-frozen-audio",
};

fn discard_spec(
    active: bool,
    frozen: Option<&std::path::Path>,
    locale: crate::i18n::Locale,
) -> kit::ConfirmSpec {
    use crate::i18n::{self, Key};
    let mut spec = kit::ConfirmSpec::new(
        kit::confirm_line(
            "discard-confirmation",
            i18n::t_in(locale, Key::ActivityDiscardTitlePlain),
        ),
        "discard-body",
        "discard-footer",
        "discard-cancel",
        kit::confirm_line(
            "discard-confirm",
            i18n::t_in(locale, Key::ActivityDiscardConfirm),
        ),
    );
    spec.warning = Some(if active {
        kit::confirm_line(
            "discard-warning",
            i18n::t_in(locale, Key::ActivityDiscardWarningActive),
        )
    } else {
        kit::confirm_line(
            "discard-processing",
            i18n::t_in(locale, Key::ActivityDiscardWarningProcessing),
        )
    });
    populate_discard_items(&mut spec, frozen, locale, PANEL_DISCARD_IDS);
    spec
}

/// A fresh pair of fields for each recording. Input events keep the
/// session of the fields that emitted them.
pub(super) struct DraftInputs {
    pub(super) note: Entity<InputState>,
    pub(super) tag: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl DraftInputs {
    fn new(session: Option<&str>, window: &mut Window, cx: &mut Context<RecordingPanel>) -> Self {
        let note =
            cx.new(|cx| InputState::new(window, cx).placeholder(i18n::t(Key::PanelNoteInput, cx)));
        let tag =
            cx.new(|cx| InputState::new(window, cx).placeholder(i18n::t(Key::PanelTagInput, cx)));
        let subscriptions = if let Some(session) = session {
            type SubmitDraft =
                fn(&mut RecordingPanel, &str, &mut Window, &mut Context<RecordingPanel>);
            let fields: [(_, SubmitDraft); 2] = [
                (&note, RecordingPanel::submit_note),
                (&tag, RecordingPanel::submit_tags),
            ];
            fields
                .into_iter()
                .map(|(input, submit)| {
                    let session = session.to_owned();
                    cx.subscribe_in(
                        input,
                        window,
                        move |this, _, ev: &InputEvent, window, cx| match ev {
                            InputEvent::PressEnter { .. } => submit(this, &session, window, cx),
                            InputEvent::Change => cx.notify(),
                            _ => {}
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };
        Self {
            note,
            tag,
            _subscriptions: subscriptions,
        }
    }
}

/// Cached canonical verification outcome for a specific `(open_root, reported)`
/// pair so hot-path render frames and Activity ticks avoid calling
/// `Path::canonicalize()` on GPUI's UI thread in both matched and mismatched
/// steady states. Sensitive actions revalidate live, and `Event::State` triggers
/// a coalesced background revalidation so symlink retargets or directory moves
/// are caught off the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct LibraryMatch {
    pub(super) open_root: std::path::PathBuf,
    pub(super) reported: std::path::PathBuf,
    /// Canonical directory when `open_root` and `reported` match; `None` when
    /// mismatched or inaccessible.
    pub(super) canonical: Option<std::path::PathBuf>,
}

impl RecordingPanel {
    fn grace_pending(&self, cx: &App) -> bool {
        self.daemon.read(cx).connected
            && self
                .model(cx)
                .recording
                .as_ref()
                .is_some_and(|recording| recording.auto_stop.pending.is_some())
    }

    pub(super) fn has_urgent_action(&self, cx: &App) -> bool {
        self.grace_pending(cx)
            || self
                .notifications
                .read(cx)
                .panel_notices()
                .any(|notice| notice.is_recording_prompt())
    }

    pub(super) fn new(
        daemon: Entity<DaemonClient>,
        notifications: Entity<NotificationHost>,
        state: Entity<AppState>,
        agent: Entity<AgentStarter>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(daemon, notifications, state, agent, false, window, cx)
    }

    /// The recording controls window's panel, or (`embedded`) the main
    /// window's Live view, which starts hidden until it is the route.
    pub(super) fn build(
        daemon: Entity<DaemonClient>,
        notifications: Entity<NotificationHost>,
        state: Entity<AppState>,
        agent: Entity<AgentStarter>,
        embedded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let drafts = DraftInputs::new(None, window, cx);
        let activity = state.read(cx).activity().clone();
        let mut subscriptions = vec![
            crate::views::update::UpdateNotices::observe_hold(cx),
            cx.observe_global_in::<i18n::ActiveLocale>(window, |this, window, cx| {
                this.relabel(window, cx);
            }),
            cx.observe_in(&daemon, window, |this, _, window, cx| {
                this.daemon_notified(window, cx)
            }),
            cx.subscribe_in(
                &daemon,
                window,
                |this, _, event: &crate::daemon::DaemonEvent, window, cx| {
                    use crate::daemon::DaemonEvent;
                    if matches!(
                        event,
                        DaemonEvent::Received(Event::State(_)) | DaemonEvent::Disconnected
                    ) {
                        this.on_daemon_library_event(event, window, cx);
                    }
                },
            ),
            cx.observe(&notifications, |_, _, cx| cx.notify()),
            cx.observe(&agent, |_, _, cx| cx.notify()),
            cx.observe_in(&activity, window, |this, _, window, cx| {
                this.sync_library_match(window, cx);
                cx.notify();
            }),
            cx.observe_in(&state, window, |this, _, window, cx| {
                let state = this.state.read(cx);
                let config = state.config();
                let reminder = config.consent_reminder;
                let excluded = config.app.hide_controls_from_screen_sharing;
                let effective_languages = config.effective_preferred_languages();
                let local_job_running = Self::local_worker_running(state);
                this.sync_live_reviews(cx);
                this.sync_roster(cx);
                this.sync_dock_people(cx);
                let mut notify = false;
                if this.consent_reminder != reminder {
                    this.consent_reminder = reminder;
                    notify = true;
                }
                if this.preferred_languages != effective_languages {
                    this.preferred_languages = effective_languages;
                    notify = true;
                }
                if this.local_worker_job_running != local_job_running {
                    this.local_worker_job_running = local_job_running;
                    notify = true;
                }
                if notify {
                    cx.notify();
                }
                if this.exclusion_setting != excluded {
                    this.exclusion_setting = excluded;
                    this.apply_capture_exclusion(excluded, window, cx);
                }
            }),
            cx.observe_window_visibility(window, |this, visibility, window, cx| {
                // The Live view counts as shown only while it is the route.
                let visible =
                    visibility.is_visible() && this.live.as_ref().is_none_or(|live| live.presented);
                if this.visible != visible {
                    this.visible = visible;
                    this.sync_ticker(cx);
                    this.sync_live_calendar(window, cx);
                    if visible {
                        this.sync_live_reviews(cx);
                        this.sync_roster(cx);
                        this.sync_dock_people(cx);
                        cx.notify();
                    }
                }
            }),
        ];
        // The main window already follows its own activation for the Live
        // view.
        if !embedded {
            subscriptions.push(cx.observe_window_activation(window, |this, window, cx| {
                crate::menu::window_activation_changed(cx);
                if window.is_window_active() {
                    crate::ui::reload_config(&this.state, cx);
                    this.daemon.read(cx).refresh_capture_access(cx);
                    this.agent.update(cx, |agent, cx| agent.refresh_service(cx));
                }
            }));
        }
        let transcript_view = {
            let panel = cx.entity().downgrade();
            cx.new(|_| TranscriptView::new(panel))
        };
        let details_scroll = gpui::ScrollHandle::new();
        let live_scroll = gpui::ScrollHandle::new();
        let preferred_languages = state.read(cx).config().effective_preferred_languages();
        let exclusion_setting = state
            .read(cx)
            .config()
            .app
            .hide_controls_from_screen_sharing;
        // The compact pill's bars, or the Live visor's labelled ones.
        let compact_meters = {
            let meters = daemon.read(cx).meters().clone();
            cx.new(|cx| {
                if embedded {
                    CompactLiveMeters::labelled(meters, cx)
                } else {
                    CompactLiveMeters::new(meters, cx)
                }
            })
        };
        let live = embedded.then(|| live::LiveSurface::new(window, cx));
        let local_worker_job_running = Self::local_worker_running(state.read(cx));
        let mut this = Self {
            tab: RecordingPanelTab::default(),
            compact: false,
            temporarily_expanded: false,
            compact_height: None,
            expanded_height: window.viewport_size().height,
            compact_focus: cx.focus_handle(),
            compact_meters,
            other_recordings_anchor: gpui::ScrollAnchor::for_handle(details_scroll.clone()),
            notice_anchor: gpui::ScrollAnchor::for_handle(details_scroll.clone()),
            details_scroll,
            header_scroll: gpui::ScrollHandle::new(),
            live_scroll,
            first_control: cx.focus_handle(),
            details_focus: cx.focus_handle(),
            details_back_focus: cx.focus_handle(),
            last_shown_session: None,
            old_notes: Vec::new(),
            old_notes_copied: false,
            urgent_control: cx.focus_handle(),
            following_visible: true,
            start_refusal: None,
            stop_reason_dismissed: None,
            notice_target: None,
            notice_focus: cx.focus_handle(),
            consent_dismissed: None,
            agent,
            preferred_languages,
            titles: BTreeMap::new(),
            drafts,
            picker: None,
            roster_open: false,
            dock_attendance: None,
            dock_add_focus: cx.focus_handle(),
            roster_focus: cx.focus_handle(),
            _subscriptions: subscriptions,
            consent_reminder: state.read(cx).config().consent_reminder,
            daemon,
            notifications,
            state,
            confirmed: BTreeMap::new(),
            selected_person: None,
            roster_key: (None, Vec::new(), 0),
            controls: BTreeMap::new(),
            generation: 0,
            session_key: None,
            tags: None,
            snapshot_tags: None,
            tag_snapshots: 0,
            discard_confirm: None,
            discard_modal: false,
            more_menu: None,
            more_bounds: Rc::default(),
            more_focus: cx.focus_handle(),
            delete: None,
            library_match: None,
            library_match_revision: 0,
            library_recheck: None,
            library_recheck_pending: false,
            local_worker_job_running,
            live_naming: None,
            dock_target: dock::DockTarget::SpeakingNow,
            dock_order: (None, Vec::new()),
            dock_known: Rc::default(),
            dock_people_block: Some(Key::ReviewPickerLoading),
            dock_known_revision: None,
            dock_view_cache: None,
            dock_focus: cx.focus_handle(),
            live_status_turn: None,
            live_name_undo: None,
            live_batch: VecDeque::new(),
            live_revision: 0,
            transcript: Self::following_list(cx),
            transcript_focus: cx.focus_handle(),
            transcript_page: Default::default(),
            transcript_selected: None,
            reveal_transcript_selection: false,
            transcript_menu: None,
            transcript_view,
            transcript_rows: Vec::new(),
            transcript_key: None,
            naming_followed: None,
            capture_ended: None,
            keep_after_capture: false,
            watching_stop: None,
            live_reviews: BTreeMap::new(),
            live_review_revision: None,
            seen_revision: None,
            visible: !embedded && window.is_visible(),
            _overlay: None,
            platform_overlay: None,
            exclusion_setting,
            exclusion_applied: None,
            exclusion_pending: false,
            exclusion_error: None,
            overlay_warning: false,
            overlay_note: false,
            menu_refusal: None,
            live,
            ticker: None,
            #[cfg(test)]
            renders: 0,
        };
        let focus = this.transcript_focus.clone();
        this._subscriptions.extend([
            crate::ui::kit::on_keyboard_focus(&focus, window, cx, |this, _, cx| {
                // The card takes focus showing its selected line: Enter and
                // the number keys act on it, which must not happen out of
                // view (round 14, council R14B-1).
                if let Some(index) = this
                    .transcript_selected
                    .as_ref()
                    .and_then(|key| this.transcript_rows.iter().position(|row| &row.key == key))
                {
                    this.reveal_transcript_row(index, cx);
                }
                this.refresh_transcript_view(cx)
            }),
            cx.on_focus_out(&focus, window, |this, _, _, cx| {
                this.refresh_transcript_view(cx)
            }),
        ]);
        // Any change of the panel (an answer, a closed confirmation, a
        // cleared draft) may change the transcript's rows, and may end the
        // user's use of it after the capture.
        let panel = cx.entity();
        this._subscriptions
            .push(cx.observe_in(&panel, window, |this, _, window, cx| {
                this.sync_transcript(cx);
                this.close_if_capture_ended(window, cx)
            }));
        this.sync_library_match(window, cx);
        this.daemon_changed(window, cx);
        this.sync_transcript(cx);
        this
    }

    fn local_worker_running(state: &AppState) -> bool {
        state
            .jobs()
            .active
            .iter()
            .any(|job| job.source == crate::jobs::JobSource::LocalWorker)
    }

    pub(super) fn any_job_running(&self, cx: &App) -> bool {
        if self.model(cx).job_running {
            return true;
        }
        let same_library = self.is_library_matched()
            || self
                .state
                .read(cx)
                .activity()
                .read(cx)
                .daemon_activity()
                .is_some();
        same_library && self.local_worker_job_running
    }

    pub(super) fn model<'a>(&self, cx: &'a App) -> &'a PanelModel {
        &self.daemon.read(cx).panel
    }

    pub(super) fn set_platform_overlay(
        &mut self,
        overlay: Rc<dyn RecordingOverlay>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.exclusion_applied = overlay.capture_exclusion_supported().then_some(false);
        self.platform_overlay = Some(overlay);
        if self.exclusion_setting {
            self.apply_capture_exclusion(true, window, cx);
        }
    }

    fn apply_capture_exclusion(
        &mut self,
        excluded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(overlay) = &self.platform_overlay else {
            return false;
        };
        if self.exclusion_applied == Some(excluded) {
            return true;
        }
        if self.exclusion_applied.is_none() {
            return false;
        }
        match overlay.set_capture_excluded(&*window, excluded) {
            Ok(CaptureExclusion::Applied) => {
                self.exclusion_applied = Some(excluded);
                self.exclusion_error = None;
            }
            Ok(CaptureExclusion::Unsupported) => self.exclusion_applied = None,
            Err(error) => {
                tracing::warn!(code = error.code(), "setting screen-sharing exclusion");
                self.exclusion_error = Some(ExclusionError::Apply(if excluded {
                    Key::PanelShareHideFailed
                } else {
                    Key::PanelShareShowFailed
                }));
            }
        }
        cx.notify();
        self.exclusion_applied == Some(excluded)
    }

    fn change_capture_exclusion(
        &mut self,
        excluded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.exclusion_pending || !self.apply_capture_exclusion(excluded, window, cx) {
            return;
        }
        self.exclusion_pending = true;
        let save = crate::views::settings::try_update_config_result(
            &self.state,
            move |config| {
                config.app.hide_controls_from_screen_sharing = excluded;
                Ok(())
            },
            cx,
        );
        cx.spawn(async move |panel, cx| {
            let saved = save.await;
            let _ = panel.update(cx, |panel, cx| {
                panel.exclusion_pending = false;
                panel.exclusion_error = saved.err().map(ExclusionError::Save);
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn compact_layout(&self) -> bool {
        self.compact && !self.temporarily_expanded
    }

    /// The Live view's Compact (`true`) and Floating controls (`false`):
    /// the panel shows that layout.
    pub(super) fn set_compact(
        &mut self,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.compact_layout() != compact {
            self.change_compact_mode(window, cx);
        } else if !compact && self.compact {
            // Expanded for a moment from compact: stay expanded.
            self.compact = false;
            self.temporarily_expanded = false;
            cx.notify();
        }
    }

    fn change_compact_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_dock_attendance(window, cx);
        self.compact = !self.compact_layout();
        self.temporarily_expanded = false;
        self.more_menu = None;
        let focus = if self.compact {
            self.compact_focus.clone()
        } else if self.model(cx).active_session().is_some() {
            self.more_focus.clone()
        } else {
            self.compact_focus.clone()
        };
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    fn show_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_dock_attendance(window, cx);
        self.temporarily_expanded = true;
        self.more_menu = None;
        self.tab = RecordingPanelTab::Details;
        self.details_scroll.set_offset(gpui::point(px(0.), px(0.)));
        let focus = self.details_back_focus.clone();
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    fn hide_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.tab = RecordingPanelTab::Transcript;
        self.more_focus.focus(window, cx);
        cx.notify();
    }

    fn size_for_layout(&mut self, height: Pixels, window: &mut Window, cx: &App) {
        let viewport = window.viewport_size();
        let minimum = px(crate::ui_state::PANEL_MIN.1);
        let target = if self.compact_layout() {
            if self.compact_height.is_none() {
                self.expanded_height = viewport.height.max(minimum);
            }
            let available = window.display(cx).map_or(px(PANEL_SIZE.1), |display| {
                // Leave room for server-side decorations.
                display.visible_bounds().size.height - px(40.)
            });
            let target = height
                .min(available)
                .min(self.expanded_height)
                .max(px(COMPACT_MIN_HEIGHT))
                .ceil();
            if self.compact_height.replace(target) == Some(target) {
                return;
            }
            target
        } else if self.compact_height.take().is_some() {
            self.expanded_height
        } else if viewport.height < minimum {
            minimum
        } else {
            return;
        };
        // An earlier resize can still be in flight when the layout changes back.
        window.resize(size(viewport.width, target));
    }

    fn return_overlay_focus(&self, window: &Window) -> bool {
        self.platform_overlay
            .as_deref()
            .is_some_and(|overlay| return_overlay_focus(overlay, window))
    }

    /// A transcript list that follows the newest line.
    fn following_list(cx: &Context<Self>) -> ListState {
        // Every row is measured once, not only those in view: rows that
        // arrive while the user reads earlier lines count in the scroll
        // extent. Measured rows are kept; only new or changed rows are
        // measured again (see `sync_rows`).
        let list =
            crate::ui::kit::list_state(ListAlignment::Top, px(TRANSCRIPT_OVERDRAW)).measure_all();
        list.set_follow_mode(FollowMode::Tail);
        let panel = cx.weak_entity();
        list.set_scroll_handler(move |_, _, cx| {
            let panel = panel.clone();
            cx.defer(move |cx| {
                let _ = panel.update(cx, |panel, cx| {
                    let following = panel.transcript.is_following_tail();
                    if panel.following_visible != following {
                        panel.following_visible = following;
                        cx.notify();
                    }
                });
            });
        });
        list
    }

    /// The user asked for the panel: after the capture it showed ended, it
    /// stays open until they close it.
    pub fn keep_open(&mut self) {
        self.keep_after_capture = true;
        self.capture_ended = None;
    }

    /// Closes the panel once the capture it showed has ended (the agent
    /// lists it as stopped or saved, never a disconnect or an unknown state)
    /// and the user is not using the panel. Final processing, notifications
    /// and recovery stay with the agent and the app; the menu or a
    /// notification opens the panel again.
    fn close_if_capture_ended(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The Live view lives in the main window, which it never closes.
        if self.live.is_some() {
            return;
        }
        let Some(ended) = &self.capture_ended else {
            return;
        };
        let model = self.model(cx);
        let listed = model.active_session().is_none()
            && (model.stopped.iter().any(|s| s.session_id == ended.session)
                || model.saved.iter().any(|s| s.session_id == ended.session));
        if !listed
            || self.keep_after_capture
            || self.watching_stop.as_ref() == Some(&ended.session)
            || self.in_use(ended.generation, cx)
            || (window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx))
        {
            return;
        }
        let session = ended.session.clone();
        self.capture_ended = None;
        let panel = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            if let Some(panel) = panel.upgrade()
                && panel.read(cx).last_shown_session.as_ref() == Some(&session)
                && panel.read(cx).model(cx).active_session().is_none()
            {
                crate::ui::windows::close_window_checked(window, cx);
            }
        });
    }

    /// Whether the user is still using the panel: a request in flight, a
    /// control used since generation `since`, a failed rename, discard or
    /// retry to read, an open confirmation, an unsaved title, or a
    /// notification shown here.
    fn in_use(&self, since: u64, cx: &App) -> bool {
        let controls = self.controls.iter().any(|(key, state)| {
            state.status == ControlStatus::Pending
                || state.generation > since
                || (matches!(
                    key.control,
                    Control::Title | Control::Discard | Control::Retry
                ) && matches!(state.status, ControlStatus::Failed(_)))
        });
        controls
            || self.has_unsaved_edits(cx)
            || self.discard_confirm.is_some()
            || self.delete.is_some()
            || self.notifications.read(cx).panel_notices().next().is_some()
    }

    pub(crate) fn has_unsaved_edits(&self, cx: &App) -> bool {
        self.has_unsent_drafts(cx)
            || !self.old_notes.is_empty()
            || self.titles.values().any(|editor| {
                editor.input.read(cx).value().trim() != editor.seen.as_deref().unwrap_or("")
            })
            || self.live_title_edited(cx)
    }

    pub(crate) fn confirm_draft_close(
        &self,
        action: Key,
        window: &mut Window,
        cx: &mut Context<Self>,
        on_discard: impl Fn(&mut Window, &mut App) + Clone + 'static,
    ) {
        let opener = window
            .focused(cx)
            .unwrap_or_else(|| self.drafts.note.read(cx).focus_handle(cx));
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let mut spec = kit::ConfirmSpec::new(
                    kit::confirm_line("panel-close-title", i18n::t(Key::PanelDiscardTitle, cx)),
                    "panel-close",
                    "panel-close-actions",
                    "panel-close-cancel",
                    kit::confirm_line("panel-close-discard", i18n::t(action, cx)),
                );
                spec.goes.push(kit::confirm_line(
                    "panel-close-drafts",
                    i18n::t(Key::PanelDiscardItems, cx),
                ));
                Some(spec)
            },
            |_, _| true,
            move |window, cx| {
                window.defer(cx, on_discard.clone());
                true
            },
        );
    }

    fn has_unsent_drafts(&self, cx: &App) -> bool {
        !self.drafts.note.read(cx).value().trim().is_empty()
            || !self.drafts.tag.read(cx).value().trim().is_empty()
            || !self.participant_query(cx).trim().is_empty()
    }

    fn participant_query<'a>(&self, cx: &'a App) -> &'a str {
        self.picker
            .as_ref()
            .map_or("", |(picker, _)| picker.read(cx).query())
    }

    pub(super) fn clear_unsent_drafts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.drafts
            .note
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.drafts
            .tag
            .update(cx, |input, cx| input.set_value("", window, cx));
        if let Some((picker, _)) = &self.picker {
            picker.update(cx, |picker, cx| picker.set_query("", window, cx));
        }
        self.close_if_capture_ended(window, cx);
        cx.notify();
    }

    pub(super) fn discard_unsaved_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for editor in self.titles.values() {
            editor.input.update(cx, |input, cx| {
                input.set_value(editor.seen.clone().unwrap_or_default(), window, cx);
            });
        }
        self.reset_live_title(window, cx);
        self.old_notes.clear();
        self.clear_unsent_drafts(window, cx);
    }

    // ---- the live transcript list ----

    /// The rows the transcript shows now: the live turns and the preview
    /// gaps, or the track-only lines while there are no turns.
    fn transcript_rows_now(&self, cx: &App) -> Vec<TranscriptRow> {
        let model = self.model(cx);
        let naming = self.live_naming.as_ref().map(|n| n.shown.turn_id.as_str());
        let mut rows: Vec<_> = model
            .turns
            .iter()
            .map(|turn| {
                (
                    turn.start_s,
                    TranscriptRow {
                        key: RowKey::Turn(turn.turn_id.clone()),
                        revision: turn.revision,
                        naming: naming == Some(turn.turn_id.as_str()),
                        selected: false,
                        status: self
                            .controls
                            .get(&ControlKey::live(&turn.session_id, &turn.turn_id))
                            .map(|s| s.status.clone()),
                    },
                )
            })
            .chain(
                model
                    .numbered_lines()
                    .filter(|(_, line)| {
                        model.turns.is_empty() || matches!(line, PreviewLine::Gap { .. })
                    })
                    .map(|(number, line)| {
                        (line.at_s(), TranscriptRow::plain(RowKey::Line(number)))
                    }),
            )
            .chain(
                model
                    .recording
                    .iter()
                    .flat_map(|recording| &recording.marks)
                    .map(|mark| (mark.at_s, TranscriptRow::plain(RowKey::Mark(mark.number)))),
            )
            .chain(
                model
                    .recording
                    .iter()
                    .flat_map(|recording| &recording.health.track_pauses)
                    .enumerate()
                    .filter(|(_, pause)| pause_track(pause).is_some())
                    .map(|(index, pause)| {
                        let mut row = TranscriptRow::plain(RowKey::TrackPause(index));
                        row.revision = pause.to_s.map_or(u64::MAX, f64::to_bits);
                        (pause.from_s, row)
                    }),
            )
            .collect();
        rows.sort_by(|(a, _), (b, _)| a.total_cmp(b));
        rows.into_iter()
            .map(|(_, mut row)| {
                row.selected = self.transcript_selected.as_ref() == Some(&row.key);
                row
            })
            .collect()
    }

    /// Brings the transcript list up to date after the panel changed (never
    /// while drawing), only when its rows, the open picker or a live status
    /// changed; then the cached transcript view draws again. Anything else
    /// that redraws the panel (meters, the clock, typing elsewhere) reuses
    /// the transcript as it was drawn. Once the naming picker closed, it
    /// follows the newest line again if it did when the picker opened.
    fn sync_transcript(&mut self, cx: &mut Context<Self>) {
        let key = (
            self.model(cx).rows_revision(),
            self.live_naming.as_ref().map(|n| n.shown.turn_id.clone()),
            self.live_revision,
        );
        let mut changed = false;
        if self.transcript_key.as_ref() != Some(&key) {
            let rows = self.transcript_rows_now(cx);
            if rows != self.transcript_rows {
                sync_rows(&self.transcript, &self.transcript_rows, &rows);
                self.transcript_rows = rows;
            }
            self.transcript_key = Some(key);
            changed = true;
        }
        if self.live_naming.is_none()
            && let Some(followed) = self.naming_followed.take()
        {
            if followed {
                self.transcript.set_follow_mode(FollowMode::Tail);
            }
            changed = true;
        }
        if changed {
            self.refresh_transcript_view(cx);
        }
    }

    /// Keep drafts, picker queries and the scroll anchor. Popup menus own a
    /// snapshot of their labels, so return focus before retiring them.
    fn relabel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let locale = i18n::locale(cx);
        if let Some(menu) = self.more_menu.take() {
            menu.restore_focus(window, cx);
        }
        if let Some((_, menu)) = self.transcript_menu.take() {
            menu.restore_focus(window, cx);
        }
        let mut relabel = |input: &Entity<InputState>, key| {
            input.update(cx, |field, cx| {
                field.set_placeholder(i18n::t_in(locale, key), window, cx)
            });
        };
        relabel(&self.drafts.note, Key::PanelNoteInput);
        relabel(&self.drafts.tag, Key::PanelTagInput);
        for title in self.titles.values() {
            relabel(&title.input, Key::PanelTitleInput);
        }
        if let Some(live) = &self.live {
            relabel(live.title_input(), Key::PanelTitleInput);
        }
        if let Some((picker, _)) = &self.picker {
            picker.update(cx, |picker, cx| {
                picker.set_label(i18n::t_in(locale, Key::PanelControlsPickerTitle), cx)
            });
        }
        if let Some(naming) = &self.live_naming {
            naming.picker.update(cx, |picker, cx| {
                picker.set_label(speaker_input_in(locale, &naming.shown), cx)
            });
        }
        self.transcript.remeasure();
        self.refresh_transcript_view(cx);
        cx.notify();
    }

    fn refresh_transcript_view(&self, cx: &mut Context<Self>) {
        self.transcript_view.update(cx, |_, cx| cx.notify());
    }

    /// Leaves the view where it is, to follow again once the user is back at
    /// the end in any way. A list that may follow does so as soon as nothing is
    /// below the view, so a bookmark shown there waits for the next line. Not
    /// while a naming picker holds the view.
    pub(super) fn follow_from_end(&self) {
        let list = &self.transcript;
        let below = list.max_offset_for_scrollbar() + list.scroll_px_offset_for_scrollbar();
        if self.live_naming.is_none() && !list.is_following_tail() && below.y > px(1.) {
            let top = list.logical_scroll_top();
            list.set_follow_mode(FollowMode::Tail);
            list.scroll_to(top);
        }
    }

    fn show_latest(&mut self, cx: &mut Context<Self>) {
        self.reveal_transcript_selection = false;
        self.transcript.set_follow_mode(FollowMode::Tail);
        self.transcript.scroll_to_end();
        self.following_visible = true;
        self.refresh_transcript_view(cx);
        cx.notify();
    }

    fn reveal_transcript_row(&mut self, index: usize, cx: &mut Context<Self>) {
        if index + 1 < self.transcript_rows.len() {
            self.transcript.pause_following_tail();
        }
        self.transcript.scroll_to_reveal_item(index);
        self.following_visible = self.transcript.is_following_tail();
        // The footer can appear on this frame. Check the reveal against the new
        // viewport once the list has laid out and measured its rows.
        self.reveal_transcript_selection = true;
        cx.notify();
    }

    /// Shows a bookmark's line and stays there, even at the end, until the
    /// user scrolls or goes to the latest line.
    fn show_live_mark(&mut self, number: u64, window: &mut Window, cx: &mut Context<Self>) {
        let key = RowKey::Mark(number);
        let Some(index) = self.transcript_rows.iter().position(|row| row.key == key) else {
            return;
        };
        self.naming_followed = None;
        self.cancel_live_naming(window, cx);
        self.transcript.set_follow_mode(FollowMode::Normal);
        self.transcript_selected = Some(key);
        self.live_revision += 1;
        self.reveal_transcript_row(index, cx);
        self.transcript_focus.focus(window, cx);
    }

    pub(super) fn transcript_key_down(
        &mut self,
        (rendered_revision, library_revision): (u64, Option<u64>),
        dock_keys: &dock_view::DockKeys,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.transcript_focus.is_focused(window) || self.live_naming.is_some() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let modifiers = event.keystroke.modifiers;
        let menu = matches!(key, "menu" | "contextmenu") && !modifiers.modified()
            || key == "f10"
                && modifiers.shift
                && !(modifiers.alt || modifiers.control || modifiers.platform);
        if (!menu && modifiers.modified()) || self.transcript_rows.is_empty() {
            return;
        }
        let last = self.transcript_rows.len() - 1;
        let selected = self.transcript_rows.iter().position(|row| row.selected);
        let current =
            selected.unwrap_or_else(|| self.transcript.logical_scroll_top().item_ix.min(last));
        if (menu || matches!(key, "enter" | "n" | "backspace" | "delete"))
            && (!self.library_link_is_current(library_revision, cx)
                || self.model(cx).rows_revision() != rendered_revision
                || self
                    .transcript_key
                    .as_ref()
                    .is_none_or(|key| key.0 != rendered_revision))
        {
            cx.stop_propagation();
            return;
        }
        if menu {
            if let RowKey::Turn(id) = self.transcript_rows[current].key.clone() {
                self.open_transcript_menu(id, window, cx);
            }
            cx.stop_propagation();
            return;
        }
        // 1–4 name the turn the "Speaking now" dock shows.
        if self.dock_key(dock_keys, event, window, cx) {
            cx.stop_propagation();
            return;
        }
        let destination = match key {
            "up" => selected.map_or(current, |ix| ix.saturating_sub(1)),
            "down" => selected.map_or(current, |ix| (ix + 1).min(last)),
            "home" => 0,
            "end" => last,
            "pageup" | "pagedown" => {
                self.reveal_transcript_selection = false;
                let page = self.transcript_page.get();
                self.transcript
                    .scroll_by(if key == "pageup" { -page } else { page });
                self.refresh_transcript_view(cx);
                cx.stop_propagation();
                return;
            }
            "enter" | "n" | "backspace" | "delete" => {
                if let RowKey::Turn(id) = &self.transcript_rows[current].key
                    && let Some(turn) = self.model(cx).turn(id)
                {
                    let shown = ShownTurn::of(turn);
                    let action = match key {
                        "backspace" | "delete" => LiveAction::Clear,
                        "enter"
                            if turn.status == LiveTurnStatus::Suggested
                                && turn.suggestion.is_some() =>
                        {
                            LiveAction::Confirm
                        }
                        _ => LiveAction::Name,
                    };
                    self.run_shown_live_action(&shown, library_revision, action, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.transcript_selected = Some(self.transcript_rows[destination].key.clone());
        self.live_revision += 1;
        if key == "end" || (key == "down" && destination == last) {
            self.show_latest(cx);
        } else {
            self.reveal_transcript_row(destination, cx);
        }
        cx.stop_propagation();
    }

    fn open_transcript_menu(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(turn) = self.model(cx).turn(&id) else {
            return;
        };
        if self.live_pending() || !self.daemon.read(cx).connected {
            return;
        }
        let shown = ShownTurn::of(turn);
        let library_revision = self.library_link_revision(cx);
        let actions = Self::live_row_actions(i18n::locale(cx), turn, library_revision);
        let items = Self::live_row_menu(
            kit::MenuItems::new(),
            &actions,
            &shown,
            library_revision,
            &cx.weak_entity(),
            false,
        );
        self.show_transcript_menu(&shown, None, items, window, cx);
    }

    fn show_transcript_menu(
        &mut self,
        shown: &ShownTurn,
        pointer: Option<gpui::Point<Pixels>>,
        items: kit::MenuItems,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if items.is_empty() {
            return;
        }
        let focus = pointer
            .and_then(|_| window.focused(cx))
            .unwrap_or_else(|| self.transcript_focus.clone());
        // Named for its line, as the saved transcript's line menu is.
        let name = i18n::fmt(
            Key::PanelLineAt,
            &[("time", &format_clock(shown.start_s))],
            cx,
        );
        let popup = kit::RowPopup::open(
            pointer.unwrap_or_default(),
            &focus,
            name,
            window,
            cx,
            |_| items,
            |this, _, cx| {
                this.transcript_menu = None;
                cx.notify();
            },
        );
        let row_anchor = pointer.is_none().then(|| shown.turn_id.clone());
        self.transcript_menu = Some((row_anchor, popup));
        cx.notify();
    }

    /// How often the panel and its transcript view were drawn.
    #[cfg(test)]
    pub(crate) fn render_counts(&self, cx: &App) -> (usize, usize) {
        (self.renders, self.transcript_view.read(cx).renders)
    }

    /// Stops the transcript where it is while a naming picker is open, so
    /// the row, the typed name and the focus stay put.
    fn hold_transcript(&mut self) {
        if self.naming_followed.is_none() {
            self.naming_followed = Some(self.transcript.is_following_tail());
        }
        let top = self.transcript.logical_scroll_top();
        self.transcript.set_follow_mode(FollowMode::Normal);
        self.transcript.scroll_to(top);
    }

    // ---- statuses ----

    /// The status of `control` for the recording the panel focuses on: the
    /// active one, else the first stopped one still waiting to be saved
    /// (for the per-recording controls); a live decision's status is that
    /// of the latest row acted on.
    #[cfg(test)]
    pub(crate) fn shown_status(&self, control: Control, cx: &App) -> Option<&ControlStatus> {
        let model = self.model(cx);
        let key = match control {
            Control::Live => {
                ControlKey::live(model.active_session()?, self.live_status_turn.as_deref()?)
            }
            control if control.per_recording() => ControlKey::new(
                control,
                model
                    .active_session()
                    .or_else(|| model.title_targets().next().map(|(s, _)| s)),
            ),
            control => ControlKey::new(control, model.active_session()),
        };
        self.controls.get(&key).map(|s| &s.status)
    }

    /// The status of `control` for recording `session`.
    #[cfg(test)]
    pub(crate) fn session_status(&self, control: Control, session: &str) -> Option<&ControlStatus> {
        self.controls
            .get(&ControlKey::new(control, Some(session)))
            .map(|s| &s.status)
    }

    /// The status of the live decision on `turn` of `session`.
    #[cfg(test)]
    pub(crate) fn live_status(&self, session: &str, turn: &str) -> Option<&ControlStatus> {
        self.controls
            .get(&ControlKey::live(session, turn))
            .map(|s| &s.status)
    }

    pub(super) fn pending(&self, control: Control, session: Option<&str>) -> bool {
        self.controls
            .get(&ControlKey::new(control, session))
            .is_some_and(|s| s.status == ControlStatus::Pending)
    }

    /// A live decision is in flight (one at a time).
    pub(super) fn live_pending(&self) -> bool {
        self.controls
            .iter()
            .any(|(key, s)| key.control == Control::Live && s.status == ControlStatus::Pending)
    }

    /// Whether the recording `key` acted on is still the one that control
    /// acts on, so its answer may touch drafts and lists.
    fn still_current(&self, key: &ControlKey, cx: &App) -> bool {
        let Some(session) = key.session.as_deref() else {
            return true;
        };
        let model = self.model(cx);
        match key.control {
            Control::Title => self.titles.contains_key(session),
            Control::Session | Control::Discard | Control::Retry => model.knows_session(session),
            _ => model.active_session() == Some(session),
        }
    }

    /// Sends `call` for `key` (one request per control and recording at a
    /// time). `done` maps the answer to a status; its `current` argument
    /// says whether the recording is still the one the control acts on, so
    /// it may touch drafts and lists. A result replaces only its own
    /// status: other controls, recordings and rows keep theirs.
    fn submit(
        &mut self,
        key: ControlKey,
        call: Call,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Value, bool, &mut Window, &mut Context<Self>) -> ControlStatus
        + 'static,
    ) {
        if !self.daemon.read(cx).connected
            || self
                .controls
                .get(&key)
                .is_some_and(|s| s.status == ControlStatus::Pending)
        {
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        if key.control == Control::Live {
            self.live_revision += 1;
        }
        self.controls.insert(
            key.clone(),
            ControlState {
                status: ControlStatus::Pending,
                generation,
            },
        );
        cx.notify();
        let request = self.daemon.read(cx).request(call, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = request.await;
            this.update_in(cx, |this, window, cx| {
                if this
                    .controls
                    .get(&key)
                    .is_none_or(|s| s.generation != generation)
                {
                    return;
                }
                let current = this.still_current(&key, cx);
                let status = match result {
                    Ok(value) => done(this, value, current, window, cx),
                    Err(error) => {
                        // A changed live row: refetch the authoritative rows.
                        if key.control == Control::Live && error.code.starts_with("stale_") {
                            this.live_name_undo = None;
                            this.daemon.update(cx, |daemon, cx| {
                                daemon.panel.want_snapshot();
                                daemon.refresh_live(cx);
                            });
                        }
                        if key.control == Control::Start {
                            let setup = crate::ui::setup_window::capture_active(cx);
                            this.start_refusal = Some(crate::daemon::start_refusal(&error, setup));
                            ControlStatus::Failed(ControlText::Start(error, setup))
                        } else {
                            ControlStatus::Failed(ControlText::Agent(error))
                        }
                    }
                };
                if key.control == Control::Live {
                    this.live_revision += 1;
                }
                let advance = key.control == Control::Live && !this.live_batch.is_empty();
                let successful = current && matches!(status, ControlStatus::Done { .. });
                this.controls
                    .insert(key, ControlState { status, generation });
                if advance {
                    if successful {
                        this.advance_live_batch(window, cx);
                    } else {
                        this.live_batch.clear();
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // ---- recording controls ----

    pub(super) fn start_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_recording_with(Default::default(), window, cx, |_, _, _, _| {});
    }

    /// Starts a recording with these parameters; `started` runs with the new
    /// session's ID once the agent accepted it.
    pub(super) fn start_recording_with(
        &mut self,
        params: broscribe_ipc::RecordStartParams,
        window: &mut Window,
        cx: &mut Context<Self>,
        started: impl FnOnce(&mut Self, &str, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let daemon = self.daemon.read(cx);
        if !daemon.connected
            || daemon.panel.active_session().is_some()
            || daemon.record_start_pending()
            || crate::menu::update_waiting(cx)
        {
            return;
        }
        self.start_refusal = None;
        self.submit(
            ControlKey::new(Control::Start, None),
            Call::RecordStart(params),
            window,
            cx,
            move |this, value, _, window, cx| {
                if let Some(session) = value.get("session_id").and_then(Value::as_str) {
                    started(this, session, window, cx);
                }
                ControlStatus::done(Key::PanelStarted)
            },
        );
    }

    /// Pause / Resume / Stop and save / Process now on the recording shown:
    /// the request names that session, so it never acts on a newer one.
    pub fn session_action(
        &mut self,
        session: &str,
        command: SessionCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(recording) = self
            .model(cx)
            .recording
            .as_ref()
            .filter(|r| r.session_id == session)
        else {
            return;
        };
        if matches!(command, SessionCommand::Pause)
            && recording.status != RecordingStatus::Recording
            || matches!(command, SessionCommand::Resume)
                && recording.status != RecordingStatus::Paused
        {
            return;
        }
        let text = match command {
            SessionCommand::Stop => Key::PanelStopped,
            SessionCommand::Pause => Key::PanelPaused,
            SessionCommand::Resume => Key::PanelResumed,
            SessionCommand::ProcessNow => Key::PanelDraft,
        };
        self.submit(
            ControlKey::new(Control::Session, Some(session)),
            command.call(session.to_owned()),
            window,
            cx,
            move |_, _, _, _, _| ControlStatus::done(text),
        );
    }

    pub(super) fn shown_language<'a>(&'a self, cx: &'a App) -> &'a str {
        self.model(cx)
            .recording
            .as_ref()
            .and_then(|recording| recording.language.as_deref())
            .or(self.state.read(cx).config().default_language.as_deref())
            .filter(|code| *code != "auto")
            .unwrap_or_default()
    }

    pub(super) fn set_language(
        &mut self,
        session: &str,
        shown: &str,
        language: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model(cx).active_session() != Some(session) || self.shown_language(cx) != shown {
            return;
        }
        let language = if language.is_empty() {
            "auto"
        } else {
            language
        };
        let call = PanelModel::language_action(session, language);
        let at = self
            .model(cx)
            .recording
            .as_ref()
            .map_or(0., |recording| recording.elapsed_s);
        let language = language.to_owned();
        self.submit(
            ControlKey::new(Control::Language, Some(session)),
            call,
            window,
            cx,
            move |_, result, _, _, _| {
                ControlStatus::done(ControlText::Language(
                    language,
                    result["at_s"].as_f64().unwrap_or(at),
                ))
            },
        );
    }

    /// The title editor of `session` (the active recording or a stopped one
    /// not saved yet).
    #[cfg(test)]
    pub(crate) fn title_input(&self, session: &str) -> Option<Entity<InputState>> {
        self.titles.get(session).map(|editor| editor.input.clone())
    }

    /// The title typed for `session`, when it differs from the agent's.
    fn title_draft(&self, session: &str, cx: &App) -> Option<String> {
        let editor = self.titles.get(session)?;
        let title = editor.input.read(cx).value().trim().to_owned();
        (!title.is_empty() && Some(title.as_str()) != editor.seen.as_deref()).then_some(title)
    }

    /// Renames recording `session` (active, or stopped and not saved yet)
    /// with its own editor's title.
    pub fn submit_title(&mut self, session: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(title) = self.title_draft(session, cx) else {
            return;
        };
        let session = session.to_owned();
        let call = Call::RecordTitle {
            session_id: session.clone(),
            request_id: RequestId::random(),
            title: title.clone(),
        };
        let submitted_from = window.focused(cx);
        let library = self.library_link_revision(cx);
        self.submit(
            ControlKey::new(Control::Title, Some(&session)),
            call,
            window,
            cx,
            move |this, value, current, window, cx| {
                if current && value["status"] == "saved" {
                    let active = this.model(cx).active_session() == Some(session.as_str());
                    if let Some(editor) = this.titles.get_mut(&session) {
                        // Keep a newer draft open, and never steal focus if
                        // the user moved away while the save was pending.
                        if (editor.revealed || (active && editor.seen.is_none()))
                            && editor.input.read(cx).value().trim() == title
                        {
                            editor.revealed = false;
                            if submitted_from.is_some_and(|focus| focus.is_focused(window)) {
                                let opener = if editor.return_to_more {
                                    &this.more_focus
                                } else {
                                    &editor.rename_focus
                                };
                                let opener = opener.clone();
                                window.on_next_frame(move |window, cx| opener.focus(window, cx));
                            }
                        }
                        editor.seen = Some(title);
                    }
                }
                let mut status = title_outcome(&value);
                if !this.library_link_is_current(library, cx) {
                    Self::remove_unverified_meeting_link(&mut status);
                }
                status
            },
        );
    }

    pub(super) fn attendance_target(&self, session: &str, cx: &App) -> AttendanceTarget {
        AttendanceTarget {
            session: session.to_owned(),
            library_revision: self.library_link_revision(cx),
        }
    }

    pub(super) fn attendance_is_current(&self, target: &AttendanceTarget, cx: &App) -> bool {
        self.model(cx).active_session() == Some(target.session.as_str())
            && self.library_link_is_current(target.library_revision, cx)
    }

    /// A choice from the people picker: confirm that person's attendance.
    /// Only the search the choice came from is cleared on success.
    pub(super) fn confirm_participant(
        &mut self,
        target: &AttendanceTarget,
        choice: PersonChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((picker, _)) = self.picker.as_ref().filter(|_| self.roster_open) else {
            return;
        };
        let picker_id = picker.entity_id();
        let picker = picker.read(cx);
        let label = match &choice {
            PersonChoice::Existing(id) => picker
                .candidates()
                .find(|p| p.id == *id)
                .map_or_else(|| id.to_string(), |p| p.name.clone()),
            PersonChoice::Typed(text) => text.clone(),
        };
        let draft = Some(AttendanceDraft {
            picker: picker_id,
            query: picker.query().to_owned(),
            replaced: self.selected_person.clone(),
        });
        self.submit_attendance(
            target,
            (choice.person_ref().to_owned(), label),
            draft,
            window,
            cx,
        );
    }

    pub(super) fn submit_attendance(
        &mut self,
        target: &AttendanceTarget,
        (person_ref, label): (String, String),
        draft: Option<AttendanceDraft>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.attendance_is_current(target, cx) {
            return;
        }
        let target = target.clone();
        let session = &target.session;
        let call = Call::RecordParticipant {
            session_id: session.clone(),
            request_id: RequestId::random(),
            person_ref,
            action: ParticipantAction::Confirm,
        };
        self.submit(
            ControlKey::new(Control::Participant, Some(session)),
            call,
            window,
            cx,
            move |this, value, current, window, cx| {
                let status = participant_outcome(&value, &label);
                if current
                    && this.attendance_is_current(&target, cx)
                    && value["status"] != "partial"
                    && let Some(id) = value["person_id"].as_str().map(str::to_owned)
                {
                    // A person the roster already loaded keeps its catalog
                    // details (emails match observed rows).
                    this.confirmed
                        .entry(id.clone())
                        .or_insert_with(|| RosterPerson {
                            name: label.clone(),
                            emails: Vec::new(),
                        });
                    if let Some(draft) = draft {
                        if let Some((picker, _)) = &this.picker
                            && picker.entity_id() == draft.picker
                            && picker.read(cx).query() == draft.query
                            && this.selected_person == draft.replaced
                        {
                            this.selected_person = None;
                            picker.update(cx, |p, cx| p.set_query("", window, cx));
                            this.dismiss_dock_attendance(window, cx);
                        }
                        if let Some(previous) = draft.replaced.filter(|p| *p != id) {
                            this.remove_participant(&target, &previous, window, cx);
                        }
                    }
                }
                status
            },
        );
    }

    pub(super) fn remove_participant(
        &mut self,
        target: &AttendanceTarget,
        id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.attendance_is_current(target, cx)
            || !self.model(cx).recording.as_ref().is_some_and(|recording| {
                self.roster_key.0.as_deref() == Some(target.session.as_str())
                    && self.roster_key.1 == recording.participants
            })
        {
            return;
        }
        let Some(person) = self.confirmed.get(id) else {
            return;
        };
        let label = person.name.clone();
        let id = id.to_owned();
        let target = target.clone();
        let session = &target.session;
        let call = Call::RecordParticipant {
            session_id: session.clone(),
            request_id: RequestId::random(),
            person_ref: id.clone(),
            action: ParticipantAction::Remove,
        };
        self.submit(
            ControlKey::new(Control::Roster, Some(session)),
            call,
            window,
            cx,
            move |this, value, current, _, cx| {
                if current && this.attendance_is_current(&target, cx) {
                    this.confirmed.remove(&id);
                }
                participant_outcome(&value, &label)
            },
        );
    }

    pub(super) fn focus_note(
        &mut self,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.daemon.read(cx).connected || self.model(cx).active_session() != Some(session) {
            return;
        }
        self.keep_open();
        self.dismiss_dock_attendance(window, cx);
        self.temporarily_expanded = true;
        self.more_menu = None;
        self.tab = RecordingPanelTab::Transcript;
        let this = cx.weak_entity();
        let session = session.to_owned();
        window.on_next_frame(move |window, cx| {
            if let Some(view) = this.upgrade() {
                let view = view.read(cx);
                if view.daemon.read(cx).connected
                    && view.model(cx).active_session() == Some(&session)
                {
                    view.drafts.note.read(cx).focus_handle(cx).focus(window, cx);
                }
            }
        });
        cx.notify();
    }

    pub(super) fn submit_note(
        &mut self,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = self.drafts.note.read(cx).value().to_string();
        let text = draft.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.note_call(
            session,
            move |session_id| Call::RecordNote { session_id, text },
            Some(draft),
            window,
            cx,
        );
    }

    /// Shell menus and shortcuts name the session they were invoked for.
    pub fn bookmark(&mut self, session: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.bookmark_for(session, self.compact_layout(), window, cx);
    }

    pub(super) fn bookmark_for(
        &mut self,
        session: &str,
        compact: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = (!compact).then(|| self.drafts.note.read(cx).value().to_string());
        let label = draft
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        self.note_call(
            session,
            |session_id| Call::RecordBookmark { session_id, label },
            draft,
            window,
            cx,
        );
    }

    /// Sends a note or bookmark. An accepted request clears only its exact draft.
    fn note_call(
        &mut self,
        session: &str,
        call: impl FnOnce(String) -> Call,
        draft: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model(cx).active_session() != Some(session) {
            return;
        }
        let fallback_at = self.model(cx).elapsed_s(Instant::now());
        let call = call(session.to_owned());
        let kind = match &call {
            Call::RecordNote { .. } => Key::PanelNoteAdded,
            Call::RecordBookmark { .. } => Key::PanelBookmarkAdded,
            _ => unreachable!("note controls only send notes and bookmarks"),
        };
        let session = session.to_owned();
        self.submit(
            ControlKey::new(Control::Note, Some(&session)),
            call,
            window,
            cx,
            move |this, value, _, window, cx| {
                let at_s = value
                    .get("at_s")
                    .and_then(Value::as_f64)
                    .unwrap_or(fallback_at);
                if let Some(draft) = draft {
                    // A stop leaves the field in place. A later start moves
                    // the draft to old_notes and gives the field a new owner.
                    if this.last_shown_session.as_ref() == Some(&session) {
                        if this.drafts.note.read(cx).value() == draft {
                            this.drafts
                                .note
                                .update(cx, |input, cx| input.set_value("", window, cx));
                        }
                    } else if let Some(index) = this
                        .old_notes
                        .iter()
                        .position(|(old, text)| *old == session && *text == draft)
                    {
                        this.old_notes.remove(index);
                        this.old_notes_copied = false;
                    }
                }
                ControlStatus::done(ControlText::Mark(kind, format_clock(at_s)))
            },
        );
    }

    pub(super) fn submit_tags(
        &mut self,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let draft = self.drafts.tag.read(cx).value().to_string();
        let Some(call) = tag_call(session, &draft) else {
            return;
        };
        self.tag_request(session.to_owned(), call, Some(draft), window, cx);
    }

    pub(super) fn remove_tag(
        &mut self,
        session: &str,
        tag: &str,
        shown_revision: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(recording) = self
            .model(cx)
            .recording
            .as_ref()
            .filter(|r| r.session_id == session)
        else {
            return;
        };
        if self.tag_snapshots != shown_revision
            || !self
                .snapshot_tags
                .as_ref()
                .is_some_and(|(s, tags)| s == session && *tags == recording.tags)
            || !self.shown_tags(cx).iter().any(|shown| shown == tag)
        {
            return;
        }
        let call = remove_tag_call(session, tag);
        self.tag_request(session.to_owned(), call, None, window, cx);
    }

    /// Sends a tag change; `draft` is the typed input it was made from,
    /// cleared on success only while the field still holds exactly it.
    fn tag_request(
        &mut self,
        session: String,
        call: Call,
        draft: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.model(cx).active_session() != Some(session.as_str()) {
            return;
        }
        let snapshots = self.tag_snapshots;
        let added = draft.is_some();
        self.submit(
            ControlKey::new(Control::Tag, Some(&session)),
            call,
            window,
            cx,
            move |this, value, current, window, cx| {
                if current {
                    // A snapshot that changed the tags after this request was
                    // sent is newer than the answer: it stays shown.
                    if let Some(tags) = value["tags"].as_array()
                        && this.tag_snapshots == snapshots
                        && value["session_id"].as_str().is_none_or(|s| s == session)
                    {
                        let tags = tags
                            .iter()
                            .filter_map(|t| t.as_str().map(str::to_owned))
                            .collect();
                        if this.tags.as_ref().is_none_or(|(_, shown)| *shown != tags) {
                            this.tag_snapshots += 1;
                        }
                        this.tags = Some((session, tags));
                    }
                    if let Some(draft) = draft
                        && *this.drafts.tag.read(cx).value() == *draft
                    {
                        this.drafts
                            .tag
                            .update(cx, |input, cx| input.set_value("", window, cx));
                    }
                }
                ControlStatus::done(if added {
                    Key::PanelTagsSaved
                } else {
                    Key::PanelTagRemoved
                })
            },
        );
    }

    /// The tags shown for the active session.
    pub fn shown_tags(&self, cx: &App) -> Vec<String> {
        let model = self.model(cx);
        let Some(recording) = &model.recording else {
            return Vec::new();
        };
        match &self.tags {
            Some((session, tags)) if *session == recording.session_id => tags.clone(),
            _ => recording.tags.clone(),
        }
    }

    /// "Discard": opens the confirmation for `session`; nothing is sent yet.
    /// A discard already in flight for another recording never blocks it.
    pub fn open_discard(&mut self, session: String, cx: &mut Context<Self>) {
        if self.daemon.read(cx).connected
            && self.discard_confirm.is_none()
            && self.model(cx).discardable(&session)
            && !self.pending(Control::Discard, Some(&session))
        {
            self.discard_confirm = Some(session);
            cx.notify();
        }
    }

    pub fn cancel_discard(&mut self, cx: &mut Context<Self>) {
        self.discard_confirm = None;
        cx.notify();
    }

    fn present_discard(
        &mut self,
        session: String,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_discard(session.clone(), cx);
        if self.discard_confirm.as_deref() != Some(session.as_str()) {
            return;
        }
        self.discard_modal = true;
        let panel = cx.weak_entity();
        let target = session.clone();
        let model = panel.clone();
        let safe = panel.clone();
        kit::confirm_dialog(
            opener,
            window,
            cx,
            move |cx| {
                let panel = model.upgrade()?;
                let model = panel.read(cx).model(cx);
                let active = model.active_session() == Some(target.as_str());
                let frozen = model
                    .stopped_session(&target)
                    .and_then(|stopped| stopped.frozen_journal_folder.as_deref());
                Some(discard_spec(active, frozen, crate::i18n::locale(cx)))
            },
            move |_, cx| {
                let _ = safe.update(cx, |this, cx| {
                    this.discard_modal = false;
                    this.cancel_discard(cx);
                });
                true
            },
            move |window, cx| {
                let _ = panel.update(cx, |this, cx| {
                    if this.discard_confirm.as_deref() == Some(session.as_str()) {
                        this.discard_modal = false;
                        this.confirm_discard(window, cx);
                    }
                });
                true
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn discard_target(&self) -> Option<&str> {
        self.discard_confirm.as_deref()
    }

    /// "Discard recording" in the confirmation: discards the session the
    /// confirmation was opened for, never a newer one; its pending state and
    /// result belong to that session alone.
    pub fn confirm_discard(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.discard_confirm.take() else {
            return;
        };
        if !self.model(cx).discardable(&session) {
            cx.notify();
            return;
        }
        let call = Call::RecordDiscard {
            session_id: session.clone(),
            request_id: RequestId::random(),
        };
        let library = self.library_link_revision(cx);
        self.submit(
            ControlKey::new(Control::Discard, Some(&session)),
            call,
            window,
            cx,
            move |this, value, _, window, cx| {
                if value["status"] != "already_saved" {
                    this.old_notes.retain(|(old, _)| *old != session);
                    this.old_notes_copied = false;
                    if this.last_shown_session.as_ref() == Some(&session) {
                        this.clear_unsent_drafts(window, cx);
                    }
                }
                let mut status = discard_outcome(&value);
                if !this.library_link_is_current(library, cx) {
                    Self::remove_unverified_meeting_link(&mut status);
                }
                status
            },
        );
    }

    /// "Retry" on a stopped recording whose processing failed for good:
    /// runs its final job again with fresh attempts (never automatic).
    pub fn retry(&mut self, session: String, window: &mut Window, cx: &mut Context<Self>) {
        // Only a failure the agent retries on request ([`SaveFailure::Manual`]).
        let model = self.model(cx);
        let retryable = model.stopped_session(&session).is_some_and(|s| {
            let issue = model
                .journal_issues
                .iter()
                .find(|i| i.session_id == session);
            save_failure(&s.state, issue) == Some(SaveFailure::Manual)
        });
        if !retryable {
            return;
        }
        let call = Call::RecordRetry {
            session_id: session.clone(),
            request_id: RequestId::random(),
        };
        self.submit(
            ControlKey::new(Control::Retry, Some(&session)),
            call,
            window,
            cx,
            |_, _, _, _, _| ControlStatus::done(Key::PanelRetrying),
        );
    }

    pub(super) fn can_resolve_journal_issue(&self, session: &str, cx: &App) -> bool {
        let model = self.model(cx);
        let daemon = self.daemon.read(cx);
        daemon.connected
            && daemon.reported_library().is_some()
            && model.active_session().is_none()
            && !self.pending(Control::ResolveJournal, Some(session))
    }

    fn can_resolve_journal(&self, session: &str, cx: &App) -> bool {
        self.can_resolve_journal_issue(session, cx)
            && self.model(cx).journal_issues.iter().any(|issue| {
                issue.session_id == session
                    && matches!(
                        issue.code.as_str(),
                        JOURNAL_LIBRARY_UNKNOWN | JOURNAL_OPEN_CHUNK_MISSING
                    )
            })
    }

    fn can_resolve_open_chunk(&self, session: &str, cx: &App) -> bool {
        self.can_resolve_journal_issue(session, cx)
            && self.model(cx).journal_issues.iter().any(|issue| {
                issue.session_id == session && issue.code == JOURNAL_OPEN_CHUNK_MISSING
            })
    }

    fn retry_open_chunk_journal(
        &mut self,
        session: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_resolve_open_chunk(&session, cx) {
            return;
        }
        let call = Call::RecordRetry {
            session_id: session.clone(),
            request_id: RequestId::random(),
        };
        self.submit(
            ControlKey::new(Control::ResolveJournal, Some(&session)),
            call,
            window,
            cx,
            |_, _, _, _, _| ControlStatus::done(Key::PanelRetrying),
        );
    }

    fn present_partial_rescue(
        &mut self,
        session: String,
        library_revision: Option<u64>,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_resolve_open_chunk(&session, cx) {
            return;
        }
        self.refresh_library_match_now(window, cx);
        if self.library_link_revision(cx) != library_revision {
            return;
        }
        let Some(library_root) = library_revision
            .and_then(|_| self.journal_library(cx))
            .map(std::path::Path::to_path_buf)
        else {
            self.controls.insert(
                ControlKey::new(Control::ResolveJournal, Some(&session)),
                ControlState {
                    status: ControlStatus::Failed(Key::FeedbackAgentOtherLibrary.into()),
                    generation: self.generation,
                },
            );
            cx.notify();
            return;
        };
        let target_session = session.clone();
        let target_lib = library_root.clone();
        self.submit(
            ControlKey::new(Control::ResolveJournal, Some(&session)),
            Call::RecordResolveJournalPreview {
                session_id: session,
                resolution: JournalResolution::SavePartial,
                library_root,
            },
            window,
            cx,
            move |this, value, _, window, cx| {
                let Some(preview_token) = value["preview_token"]
                    .as_str()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                else {
                    return ControlStatus::Failed(Key::FeedbackAgentOtherLibrary.into());
                };
                let gap_summary = format_partial_preview_summary(i18n::locale(cx), &value);
                let panel = cx.weak_entity();
                let confirm_session = target_session.clone();
                let confirm_lib = target_lib.clone();
                let label_session = target_session.clone();
                kit::confirm_dialog(
                    opener,
                    window,
                    cx,
                    move |cx| {
                        let title = i18n::t(Key::PanelJournalSaveRemainingTitle, cx);
                        let action = i18n::t(Key::PanelJournalSaveRemainingConfirm, cx);
                        let mut spec = kit::ConfirmSpec::new(
                            kit::confirm_line("partial-rescue-confirmation", title),
                            "partial-rescue-body",
                            "partial-rescue-footer",
                            "partial-rescue-cancel",
                            kit::confirm_line("partial-rescue-confirm", action),
                        );
                        spec.warning = Some(kit::confirm_line(
                            "partial-rescue-effect",
                            format!(
                                "{gap_summary} {}",
                                i18n::t(Key::PanelJournalOriginalsKept, cx)
                            ),
                        ));
                        spec.caveat = Some(kit::confirm_line(
                            "partial-rescue-session",
                            i18n::fmt(Key::PanelJournalSession, &[("session", &label_session)], cx),
                        ));
                        Some(spec)
                    },
                    |_, _| true,
                    move |window, cx| {
                        let _ = panel.update(cx, |this, cx| {
                            this.refresh_library_match_now(window, cx);
                            if !this.can_resolve_open_chunk(&confirm_session, cx)
                                || !this.library_link_is_current(library_revision, cx)
                                || this.journal_library(cx) != Some(confirm_lib.as_path())
                            {
                                return;
                            }
                            this.submit(
                                ControlKey::new(Control::ResolveJournal, Some(&confirm_session)),
                                Call::RecordResolveJournal {
                                    session_id: confirm_session.clone(),
                                    request_id: RequestId::random(),
                                    resolution: JournalResolution::SavePartial,
                                    library_root: confirm_lib.clone(),
                                    confirmed: true,
                                    expect_preview: Some(preview_token.clone()),
                                },
                                window,
                                cx,
                                move |_, value, _, _, _| {
                                    if value["status"] == "already_saved" {
                                        ControlStatus::done(Key::PanelJournalSaveRemainingAlready)
                                    } else {
                                        ControlStatus::done(Key::PanelJournalSaveRemainingQueued)
                                    }
                                },
                            );
                        });
                        true
                    },
                );
                let _ = this;
                ControlStatus::done(Key::PanelJournalOriginalsKept)
            },
        );
    }

    fn present_journal_resolution(
        &mut self,
        session: String,
        library_revision: Option<u64>,
        opener: gpui::FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.can_resolve_journal(&session, cx) {
            return;
        }
        let is_missing_open_chunk =
            self.model(cx).journal_issues.iter().any(|issue| {
                issue.session_id == session && issue.code == JOURNAL_OPEN_CHUNK_MISSING
            });
        self.refresh_library_match_now(window, cx);
        if self.library_link_revision(cx) != library_revision {
            return;
        }
        let Some(library_root) = library_revision
            .and_then(|_| self.journal_library(cx))
            .map(std::path::Path::to_path_buf)
        else {
            self.controls.insert(
                ControlKey::new(Control::ResolveJournal, Some(&session)),
                ControlState {
                    status: ControlStatus::Failed(Key::FeedbackAgentOtherLibrary.into()),
                    generation: self.generation,
                },
            );
            cx.notify();
            return;
        };
        let dialog_session = session.clone();
        let dialog_lib = library_root.clone();
        let open_dialog = move |this: &mut Self,
                                expect_preview: Option<String>,
                                warning: Option<Key>,
                                window: &mut Window,
                                cx: &mut Context<Self>| {
            let data_dir = &this.state.read(cx).paths().data_dir;
            let folder = broscribe_core::lifecycle::session_dir(
                &broscribe_core::lifecycle::journal_root(data_dir),
                &dialog_session,
            )
            .ok();
            let panel = cx.weak_entity();
            let target = dialog_session.clone();
            let confirm_session = dialog_session.clone();
            let confirm_lib = dialog_lib.clone();
            kit::confirm_dialog(
                opener.clone(),
                window,
                cx,
                move |cx| {
                    let title = i18n::t(Key::ActivityDiscardTitlePlain, cx);
                    let action = i18n::t(Key::ActivityDiscardConfirm, cx);
                    let mut spec = kit::ConfirmSpec::new(
                        kit::confirm_line("legacy-journal-confirmation", title),
                        "legacy-journal-body",
                        "legacy-journal-footer",
                        "legacy-journal-cancel",
                        kit::confirm_line("legacy-journal-confirm", action),
                    );
                    let warning_text = if let Some(key) = warning {
                        i18n::t(key, cx).into()
                    } else {
                        folder.as_ref().map_or_else(
                            || i18n::t(Key::PanelJournalOldAudio, cx).into(),
                            |path| {
                                i18n::fmt(
                                    Key::PanelJournalFolder,
                                    &[("folder", &path.display().to_string())],
                                    cx,
                                )
                            },
                        )
                    };
                    spec.warning = Some(kit::confirm_line("legacy-journal-effect", warning_text));
                    spec.caveat = Some(kit::confirm_line(
                        "legacy-journal-session",
                        i18n::fmt(Key::PanelJournalSession, &[("session", &target)], cx),
                    ));
                    Some(spec)
                },
                |_, _| true,
                move |window, cx| {
                    let _ = panel.update(cx, |this, cx| {
                        this.refresh_library_match_now(window, cx);
                        if !this.can_resolve_journal(&confirm_session, cx)
                            || !this.library_link_is_current(library_revision, cx)
                            || this.journal_library(cx) != Some(confirm_lib.as_path())
                        {
                            return;
                        }
                        this.submit(
                            ControlKey::new(Control::ResolveJournal, Some(&confirm_session)),
                            Call::RecordResolveJournal {
                                session_id: confirm_session.clone(),
                                request_id: RequestId::random(),
                                resolution: JournalResolution::Discard,
                                library_root: confirm_lib.clone(),
                                confirmed: true,
                                expect_preview: expect_preview.clone(),
                            },
                            window,
                            cx,
                            move |_, value, _, _, _| {
                                if value["status"] == "left_in_place" {
                                    legacy_discard_status(&value)
                                } else {
                                    ControlStatus::done(Key::PanelJournalDiscard)
                                }
                            },
                        );
                    });
                    true
                },
            );
        };
        if is_missing_open_chunk {
            self.submit(
                ControlKey::new(Control::ResolveJournal, Some(&session)),
                Call::RecordResolveJournalPreview {
                    session_id: session.clone(),
                    resolution: JournalResolution::Discard,
                    library_root: library_root.clone(),
                },
                window,
                cx,
                move |this, value, _, window, cx| {
                    let Some(preview_token) = value["preview_token"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                    else {
                        return ControlStatus::Failed(Key::FeedbackAgentOtherLibrary.into());
                    };
                    let warning = if value["originals_preserved"] == true {
                        None
                    } else if value["already_saved_meeting_id"].is_string() {
                        Some(Key::PanelJournalDiscardSavedWarning)
                    } else {
                        Some(Key::PanelJournalDiscardMissingWarning)
                    };
                    open_dialog(this, Some(preview_token), warning, window, cx);
                    ControlStatus::done(Key::ActivityCleanupNothingRemoved)
                },
            );
            return;
        }
        open_dialog(self, None, None, window, cx);
    }

    pub(super) fn is_library_matched(&self) -> bool {
        self.library_match
            .as_ref()
            .is_some_and(|m| m.canonical.is_some())
    }

    /// Reuse a cached match or mismatch only while both raw paths are current.
    fn cache_matches_raw(&self, cx: &App) -> bool {
        let daemon = self.daemon.read(cx);
        let Some(reported) = daemon.reported_library().filter(|_| daemon.connected) else {
            return false;
        };
        !crate::state::agent_runs_elsewhere(reported, reported)
            && self.library_match.as_ref().is_some_and(|entry| {
                entry.open_root == self.state.read(cx).library().root()
                    && entry.reported == reported
            })
    }

    fn journal_library<'a>(&self, cx: &'a App) -> Option<&'a std::path::Path> {
        self.verified_library(cx).map(|(reported, _)| reported)
    }

    /// O(1), zero-syscall verification against the cached canonical match.
    /// Fails closed immediately on same-turn disconnect, relative/lossy report,
    /// or any raw `(open_root, reported)` change before `sync_library_match`.
    fn verified_library<'a>(&self, cx: &'a App) -> Option<(&'a std::path::Path, &std::path::Path)> {
        let daemon = self.daemon.read(cx);
        let reported = daemon.reported_library()?;
        if !daemon.connected || crate::state::agent_runs_elsewhere(reported, reported) {
            return None;
        }
        let open_root = self.state.read(cx).library().root();
        let entry = self.library_match.as_ref()?;
        let canonical = entry.canonical.as_deref()?;
        (entry.open_root == open_root && entry.reported == reported)
            .then_some((reported, canonical))
    }

    fn on_daemon_library_event(
        &mut self,
        event: &crate::daemon::DaemonEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(event, crate::daemon::DaemonEvent::Disconnected) {
            self.refresh_library_match_now(window, cx);
            return;
        }
        if self.cache_matches_raw(cx) {
            self.sync_live_reviews(cx);
            self.schedule_library_revalidation(window, cx);
            return;
        }
        self.refresh_library_match_now(window, cx);
    }

    fn schedule_library_revalidation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.library_recheck.is_some() {
            self.library_recheck_pending = true;
            return;
        }
        let daemon = self.daemon.read(cx);
        let Some(reported) = daemon.reported_library().filter(|_| daemon.connected) else {
            return;
        };
        if crate::state::agent_runs_elsewhere(reported, reported) {
            return;
        }
        let open_root = self.state.read(cx).library().root().to_path_buf();
        let reported = reported.to_path_buf();
        self.library_recheck_pending = false;
        let open_bg = open_root.clone();
        let reported_bg = reported.clone();
        let verify = cx
            .background_executor()
            .spawn(async move { crate::state::verify_library_paths(&open_bg, &reported_bg) });
        self.library_recheck = Some(cx.spawn_in(window, async move |panel, cx| {
            let canonical = verify.await;
            let _ = panel.update_in(cx, |this, window, cx| {
                this.library_recheck = None;
                let rerun = std::mem::take(&mut this.library_recheck_pending);
                let daemon = this.daemon.read(cx);
                let current_open = this.state.read(cx).library().root();
                if daemon.connected
                    && current_open == open_root
                    && daemon.reported_library() == Some(reported.as_path())
                {
                    this.apply_library_match(
                        Some(LibraryMatch {
                            open_root,
                            reported,
                            canonical,
                        }),
                        window,
                        cx,
                    );
                }
                if rerun {
                    this.schedule_library_revalidation(window, cx);
                }
            });
        }));
    }

    fn sync_library_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cache_matches_raw(cx) {
            self.sync_live_reviews(cx);
            return;
        }
        self.refresh_library_match_now(window, cx);
    }

    /// Synchronously revalidates canonical library identity against disk.
    /// Used on connection/path transitions and immediately before sensitive
    /// user actions so symlink retargets or missing directories fail closed.
    fn refresh_library_match_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.library_recheck = None;
        self.library_recheck_pending = false;
        let daemon = self.daemon.read(cx);
        let open_root = self.state.read(cx).library().root();
        let fresh = daemon
            .connected
            .then(|| daemon.reported_library())
            .flatten()
            .filter(|reported| !crate::state::agent_runs_elsewhere(reported, reported))
            .map(|reported| LibraryMatch {
                open_root: open_root.to_path_buf(),
                reported: reported.to_path_buf(),
                canonical: crate::state::verify_library_paths(open_root, reported),
            });
        self.apply_library_match(fresh, window, cx);
    }

    fn apply_library_match(
        &mut self,
        fresh: Option<LibraryMatch>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old_canonical = self
            .library_match
            .as_ref()
            .and_then(|m| m.canonical.as_deref());
        let new_canonical = fresh.as_ref().and_then(|m| m.canonical.as_deref());
        if old_canonical == new_canonical {
            self.library_match = fresh;
            self.sync_live_reviews(cx);
            return;
        }
        let matches = new_canonical.is_some();
        self.library_match = fresh;
        self.library_match_revision += 1;
        self.live_revision += 1;
        self.live_name_undo = None;
        self.live_batch.clear();
        if let Some((_, menu)) = self.transcript_menu.take() {
            menu.restore_focus(window, cx);
        }
        if self.live_naming.is_some() {
            self.cancel_live_naming(window, cx);
        }
        if !self.dismiss_dock_attendance(window, cx)
            && self
                .picker
                .as_ref()
                .is_some_and(|(picker, _)| picker.read(cx).search_focused(window, cx))
        {
            self.roster_focus.focus(window, cx);
        }
        if self.delete.as_ref().is_some_and(|(prompt, _)| {
            !matches!(
                prompt.read(cx).phase(),
                crate::views::delete_meeting::DeletePhase::Deleting
                    | crate::views::delete_meeting::DeletePhase::Dismissing
            )
        }) && let Some((prompt, _)) = self.delete.take()
        {
            prompt.update(cx, |prompt, cx| prompt.cancel(cx));
            window.close_dialog(cx);
            self.first_control.focus(window, cx);
        }
        self.roster_open = false;
        self.selected_person = None;
        // Replace the picker and its subscription so events from an old
        // search cannot act on a reopened picker after a reconnect.
        self.picker = None;
        self.confirmed.clear();
        self.roster_key = (None, Vec::new(), 0);
        self.dock_order.1.clear();
        self.dock_known = Rc::default();
        self.dock_people_block = Some(Key::ReviewPickerLoading);
        self.dock_known_revision = None;
        self.dock_view_cache = None;
        self.sync_roster(cx);
        self.sync_dock_people(cx);
        self.live_reviews.clear();
        self.live_review_revision = None;
        self.sync_live_reviews(cx);
        if !matches {
            for control in self.controls.values_mut() {
                Self::remove_unverified_meeting_link(&mut control.status);
            }
        }
        cx.notify();
    }

    pub(super) fn library_link_revision(&self, cx: &App) -> Option<u64> {
        self.verified_library(cx)
            .map(|_| self.library_match_revision)
    }

    pub(super) fn library_link_is_current(&self, revision: Option<u64>, cx: &App) -> bool {
        revision.is_some() && self.library_link_revision(cx) == revision
    }

    fn remove_unverified_meeting_link(status: &mut ControlStatus) {
        if let ControlStatus::Done { text, meeting } = status
            && meeting.take().is_some()
        {
            *text = Key::PanelMeetingMissing.into();
        }
    }

    pub(super) fn open_notification_meeting_checked(
        &mut self,
        notification: &str,
        meeting: &str,
        revision: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.library_link_is_current(revision, cx) {
            return;
        }
        if !self.notifications.read(cx).panel_notices().any(|notice| {
            notice.id == notification && notice.meeting_id.as_deref() == Some(meeting)
        }) {
            return;
        }
        let notification = notification.to_owned();
        let meeting = meeting.to_owned();
        let request = self.daemon.read(cx).request_reporting(
            Call::NotificationAction {
                notification_id: notification.clone(),
                action: "open".into(),
            },
            |error| error.code != "not_found",
            cx,
        );
        cx.spawn_in(window, async move |panel, cx| {
            let result = request.await;
            let _ = panel.update_in(cx, |panel, window, cx| {
                panel.refresh_library_match_now(window, cx);
                if !panel.library_link_is_current(revision, cx) {
                    return;
                }
                let opened = result
                    .as_ref()
                    .is_ok_and(|value| value["meeting_id"].as_str() == Some(meeting.as_str()));
                if opened || result.is_err_and(|error| error.code == "not_found") {
                    panel.notifications.update(cx, |host, cx| {
                        host.dismiss_local(&notification, cx);
                    });
                }
                if opened {
                    panel.open_meeting_verified(&meeting, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn open_meeting_checked(
        &mut self,
        meeting_id: &str,
        revision: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.library_link_is_current(revision, cx) {
            return;
        }
        self.open_meeting_verified(meeting_id, cx);
    }

    fn open_meeting_verified(&mut self, meeting_id: &str, cx: &mut Context<Self>) {
        let Ok(id) = MeetingId::parse(meeting_id) else {
            return;
        };
        if !crate::ui::settings_window::navigate_route(Route::meeting(id.clone()), cx) {
            self.state.update(cx, |state, cx| {
                state.open_meeting(id, cx);
                cx.emit(crate::state::AppEvent::OpenMainWindow);
            });
        }
    }

    fn open_library(&self, cx: &mut Context<Self>) {
        if !crate::ui::settings_window::navigate_route(Route::Meetings, cx) {
            self.state.update(cx, |state, cx| {
                state.navigate(Route::Meetings, cx);
                cx.emit(AppEvent::OpenMainWindow);
            });
        }
    }

    pub(super) fn show_recording_session(
        &mut self,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.daemon.read(cx).can_show_recording_session(session) {
            return;
        }
        self.keep_open();
        let active = self.model(cx).active_session() == Some(session);
        let focus = if active {
            self.dismiss_dock_attendance(window, cx);
            self.temporarily_expanded = true;
            self.more_menu = None;
            self.notice_target = None;
            self.tab = RecordingPanelTab::Transcript;
            Some(self.first_control.clone())
        } else {
            self.show_details(window, cx);
            self.notice_target = Some(session.to_owned());
            self.notice_anchor.scroll_to(window, cx);
            self.titles
                .get(session)
                .map(|editor| editor.rename_focus.clone())
        };
        if let Some(focus) = focus {
            let session = session.to_owned();
            cx.on_next_frame(window, move |this, window, cx| {
                let selected = if active {
                    this.model(cx).active_session()
                } else {
                    this.notice_target.as_deref()
                };
                if selected == Some(&session)
                    && this.daemon.read(cx).can_show_recording_session(&session)
                {
                    focus.focus(window, cx);
                }
            });
        }
        cx.notify();
    }

    pub(super) fn show_failed_recording(
        &mut self,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self
            .model(cx)
            .stopped_session(session)
            .is_some_and(|entry| matches!(entry.state, StoppedRecordingState::Failed { .. }))
        {
            return false;
        }
        self.keep_open();
        self.notice_target = Some(session.to_owned());
        self.temporarily_expanded = true;
        self.tab = RecordingPanelTab::Details;
        if self.model(cx).recording.is_some() {
            self.notice_anchor.scroll_to(window, cx);
        }
        let focus = self.notice_focus.clone();
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        cx.notify();
        true
    }

    /// "Delete meeting" for a saved recording: the shared confirmation bound
    /// to the verified canonical library directory.
    pub(super) fn open_delete_checked(
        &mut self,
        meeting_id: &str,
        title: Option<String>,
        revision: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.library_link_is_current(revision, cx) {
            return;
        }
        let Ok(id) = MeetingId::parse(meeting_id) else {
            return;
        };
        let Some((_, canonical)) = self.verified_library(cx) else {
            return;
        };
        if self.delete.is_some() {
            return;
        }
        let expected_library = canonical.to_path_buf();
        let state = self.state.clone();
        let prompt = cx.new(|cx| {
            DeleteMeetingPrompt::with_title_for_library(
                state,
                id,
                title,
                Some(expected_library),
                cx,
            )
        });
        let subscription = cx.subscribe(&prompt, |this, _, ev: &DeleteEvent, cx| {
            this.delete = None;
            if let DeleteEvent::Deleted {
                text,
                details,
                folder,
                ..
            } = ev
            {
                let text = ControlText::Deleted(Box::new(text.clone()));
                this.generation += 1;
                this.controls.insert(
                    ControlKey::new(Control::Discard, None),
                    ControlState {
                        status: details.as_ref().map_or_else(
                            || ControlStatus::done(text.clone()),
                            |details| ControlStatus::MeetingDeleted {
                                text: text.clone(),
                                details: details.clone(),
                                folder: folder.clone(),
                            },
                        ),
                        generation: this.generation,
                    },
                );
            }
            cx.notify();
        });
        let opener = window.focused(cx).unwrap_or_else(|| cx.focus_handle());
        DeleteMeetingPrompt::present(&prompt, opener, window, cx);
        self.delete = Some((prompt, subscription));
        cx.notify();
    }

    // ---- live decisions ----

    /// "Name…" on a live row: a people picker bound to the row exactly as
    /// shown now (revision, epoch, evidence). A change to the row, or the
    /// row leaving the preview, closes it with nothing saved.
    /// While it is open the transcript does not scroll by itself.
    fn open_live_naming(
        &mut self,
        shown: ShownTurn,
        library_revision: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.library_link_is_current(library_revision, cx)
            || self.live_pending()
            || self.live_naming.is_some()
            || self.dock_attendance.is_some()
        {
            return;
        }
        let turn_id = shown.turn_id.clone();
        let label = speaker_input_in(i18n::locale(cx), &shown);
        let picker = crate::ui::naming_popover::picker(self.state.clone(), label, None, window, cx);
        let opener = window
            .focused(cx)
            .unwrap_or_else(|| self.transcript_focus.clone());
        let opened_picker = picker.entity_id();
        let view = cx.weak_entity();
        let popover = crate::ui::naming_popover::NamingPopover::open(
            opener,
            &picker,
            move |window, cx| {
                let _ = view.update(cx, |this, cx| {
                    if this
                        .live_naming
                        .as_ref()
                        .is_some_and(|n| n.picker.entity_id() == opened_picker)
                    {
                        this.cancel_live_naming(window, cx);
                    }
                });
            },
            window,
            cx,
        );
        let subscription = cx.subscribe_in(
            &picker,
            window,
            move |this, picker, ev: &PersonPickerEvent, window, cx| {
                if !this.library_link_is_current(library_revision, cx)
                    || !this
                        .live_naming
                        .as_ref()
                        .is_some_and(|n| n.picker == *picker)
                {
                    return;
                }
                match ev {
                    PersonPickerEvent::Picked(choice) => {
                        let naming = this.live_naming.take().expect("checked above");
                        naming
                            .popover
                            .dismiss_to(&this.transcript_focus, window, cx);
                        this.live_decision(
                            naming.shown,
                            LiveAction::Name,
                            Some(choice.person_ref().to_owned()),
                            window,
                            cx,
                        );
                        this.transcript_focus.focus(window, cx);
                    }
                    PersonPickerEvent::Cancelled => this.cancel_live_naming(window, cx),
                }
            },
        );
        // The dock names the same turn while its picker is open.
        self.dock_target = dock::DockTarget::Turn(turn_id.clone());
        self.live_naming = Some(LiveNaming {
            shown,
            library_revision,
            picker,
            popover,
            reveal_after_layout: std::cell::Cell::new(true),
            _subscription: subscription,
        });
        self.hold_transcript();
        // Once the row is laid out with its picker, show all of it (this
        // row, never one found by position).
        let key = RowKey::Turn(turn_id);
        cx.on_next_frame(window, move |this, _, cx| {
            if let Some(ix) = this
                .transcript_rows
                .iter()
                .position(|row| row.key == key && row.naming)
            {
                this.transcript.scroll_to_reveal_item(ix);
                this.transcript_view.update(cx, |_, cx| cx.notify());
                cx.notify();
            }
        });
        cx.notify();
    }

    pub fn cancel_live_naming(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dock_target = dock::DockTarget::SpeakingNow;
        if let Some(naming) = self.live_naming.take() {
            naming.popover.dismiss(window, cx);
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn live_picker(&self) -> Option<&Entity<PersonPicker>> {
        self.live_naming.as_ref().map(|n| &n.picker)
    }

    /// Sends one decision on `shown`; the answer's row replaces the shown
    /// one (only for the session it was made in, and only while the row is
    /// still held). Its status stays on that row.
    pub(super) fn live_decision(
        &mut self,
        shown: ShownTurn,
        action: LiveAction,
        person_ref: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.submit_live_decision(shown, action, person_ref, true, window, cx);
    }

    pub(super) fn accept_live_batch(
        &mut self,
        batch: VecDeque<(ShownTurn, String)>,
        library_revision: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.library_link_is_current(library_revision, cx)
            || self.live_pending()
            || self.live_naming.is_some()
        {
            return;
        }
        self.live_batch = batch;
        self.advance_live_batch(window, cx);
    }

    fn advance_live_batch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_library_match_now(window, cx);
        if self.library_link_revision(cx).is_none()
            || !self
                .model(cx)
                .recording
                .as_ref()
                .is_some_and(|r| r.status == RecordingStatus::Recording)
        {
            self.live_batch.clear();
            return;
        }
        let Some((shown, person)) = self.live_batch.pop_front() else {
            return;
        };
        if !self.model(cx).turn(&shown.turn_id).is_some_and(|turn| {
            ShownTurn::of(turn) == shown
                && turn.status == LiveTurnStatus::Suggested
                && turn
                    .suggestion
                    .as_ref()
                    .is_some_and(|s| s.person.person_id == person)
        }) {
            self.live_batch.clear();
            if self.model(cx).active_session() == Some(shown.session_id.as_str()) {
                self.set_live_status(
                    &shown.session_id,
                    &shown.turn_id,
                    ControlStatus::Failed(Key::FeedbackAgentSuggestionChanged.into()),
                );
                cx.notify();
            }
            return;
        }
        self.live_decision(shown, LiveAction::Confirm, Some(person), window, cx);
    }

    fn submit_live_decision(
        &mut self,
        shown: ShownTurn,
        action: LiveAction,
        person_ref: Option<String>,
        offer_undo: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        let Some(library_revision) = self.library_link_revision(cx) else {
            return;
        };
        if self.live_pending() || !self.shown_turn_is_current(&shown, cx) {
            return;
        }
        let previous =
            (offer_undo && action != LiveAction::Clear).then(|| shown.named_person.clone());
        // An Undo keeps its original person and revision until the agent
        // accepts it or that turn changes.
        if offer_undo {
            self.live_name_undo = None;
        }
        self.live_naming = None;
        // After a decision on an older turn the dock follows the speaker again.
        self.dock_target = dock::DockTarget::SpeakingNow;
        self.live_status_turn = Some(shown.turn_id.clone());
        let call = shown.call(action, person_ref);
        self.submit(
            ControlKey::live(&shown.session_id, &shown.turn_id),
            call,
            window,
            cx,
            move |this, value, current, _, cx| {
                let Ok(outcome) = serde_json::from_value::<LiveAttributeOutcome>(value) else {
                    return ControlStatus::Failed(Key::FeedbackAgentInvalidReply.into());
                };
                if current && this.library_link_is_current(Some(library_revision), cx) {
                    let turn = outcome.turn.clone();
                    this.live_name_undo = previous.map(|person| (ShownTurn::of(&turn), person));
                    this.daemon.update(cx, |daemon, cx| {
                        if daemon.panel.replace_turn(turn) {
                            cx.notify();
                        }
                    });
                }
                live_outcome(&outcome, action)
            },
        );
    }

    /// Records the outcome of a live row that was not sent (its picker
    /// closed because the row changed or left the preview).
    pub(super) fn set_live_status(&mut self, session: &str, turn: &str, status: ControlStatus) {
        self.generation += 1;
        self.live_status_turn = Some(turn.to_owned());
        self.live_revision += 1;
        self.controls.insert(
            ControlKey::live(session, turn),
            ControlState {
                status,
                generation: self.generation,
            },
        );
    }

    fn live_row_actions(
        locale: Locale,
        turn: &LiveTurn,
        library_revision: Option<u64>,
    ) -> Vec<LiveRowAction> {
        if library_revision.is_none() {
            return Vec::new();
        }
        let position = spoken_position_in(locale, turn.start_s);
        let mut actions = Vec::new();
        let suggested = turn
            .suggestion
            .as_ref()
            .filter(|_| turn.status == LiveTurnStatus::Suggested);
        if let Some(suggestion) = suggested {
            actions.push(LiveRowAction {
                action: LiveAction::Confirm,
                id: "confirm",
                label: i18n::t_in(locale, Key::ReviewAccept),
                shortcut: "enter",
                description: i18n::fmt_in(
                    locale,
                    Key::PanelAcceptLine,
                    &[("name", &suggestion.person.name), ("time", &position)],
                ),
            });
        }
        if turn.status == LiveTurnStatus::Named {
            actions.push(LiveRowAction {
                action: LiveAction::Clear,
                id: "clear",
                label: i18n::t_in(locale, Key::CalendarClear),
                shortcut: "backspace",
                description: i18n::fmt_in(locale, Key::PanelClearLine, &[("time", &position)]),
            });
        }
        actions.push(LiveRowAction {
            action: LiveAction::Name,
            id: "name",
            label: match turn.status {
                LiveTurnStatus::Suggested | LiveTurnStatus::Named => {
                    i18n::t_in(locale, Key::ReviewName)
                }
                _ => i18n::t_in(locale, Key::MeetingVoiceWho),
            },
            shortcut: if suggested.is_some() { "n" } else { "enter" },
            description: i18n::fmt_in(locale, Key::PanelNameLine, &[("time", &position)]),
        });
        actions
    }

    fn shown_turn_is_current(&self, shown: &ShownTurn, cx: &App) -> bool {
        self.model(cx).active_session() == Some(shown.session_id.as_str())
            && self
                .model(cx)
                .turn(&shown.turn_id)
                .is_some_and(|turn| ShownTurn::of(turn) == *shown)
    }

    pub(super) fn run_shown_live_action(
        &mut self,
        shown: &ShownTurn,
        library_revision: Option<u64>,
        action: LiveAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.library_link_is_current(library_revision, cx) {
            return;
        }
        if self.shown_turn_is_current(shown, cx) {
            match action {
                LiveAction::Name => {
                    self.open_live_naming(shown.clone(), library_revision, window, cx)
                }
                LiveAction::Confirm
                    if shown.status == LiveTurnStatus::Suggested
                        && shown.suggested_person.is_some() =>
                {
                    self.live_decision(
                        shown.clone(),
                        action,
                        shown.suggested_person.clone(),
                        window,
                        cx,
                    );
                }
                LiveAction::Clear if shown.status == LiveTurnStatus::Named => {
                    self.live_decision(shown.clone(), action, None, window, cx);
                }
                _ => {}
            }
        } else if self.model(cx).active_session() == Some(shown.session_id.as_str()) {
            self.set_live_status(
                &shown.session_id,
                &shown.turn_id,
                ControlStatus::Failed(Key::FeedbackAgentLineGone.into()),
            );
            cx.notify();
        }
    }

    // ---- following the agent ----

    /// The agent's client changed. Meters alone (and the reconnection flag)
    /// only redraw; anything else is followed by [`Self::daemon_changed`].
    fn daemon_notified(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.daemon.read(cx).connected {
            self.dismiss_dock_attendance(window, cx);
        }
        if self.seen_revision == Some(self.model(cx).revision()) {
            self.sync_ticker(cx);
            cx.notify();
        } else {
            self.daemon_changed(window, cx);
        }
        if self.discard_modal && self.discard_confirm.is_none() {
            self.discard_modal = false;
            window.close_dialog(cx);
        }
        self.sync_live_calendar(window, cx);
    }

    /// Follows the agent's state: a new session drops the previous one's
    /// drafts and statuses and resets the language; an ended discard target
    /// closes its confirmation; each title field follows its recording's
    /// title unless the user is editing it. The end of the capture shown
    /// (the session leaves the agent's active state; a pending automatic
    /// stop is not an end) lets the panel close.
    fn daemon_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.seen_revision = Some(self.model(cx).revision());
        self.sync_roster(cx);
        self.sync_dock_people(cx);
        if self.discard_confirm.as_deref().is_some_and(|session| {
            !self.daemon.read(cx).connected || !self.model(cx).discardable(session)
        }) {
            self.discard_confirm = None;
            if self.discard_modal {
                self.discard_modal = false;
                window.close_dialog(cx);
            }
        }
        let model = self.model(cx);
        if self
            .notice_target
            .as_deref()
            .is_some_and(|session| model.stopped_session(session).is_none())
        {
            self.notice_target = None;
        }
        let active = model.active_session().map(str::to_owned);
        let snapshot_tags = model
            .recording
            .as_ref()
            .map(|r| (r.session_id.clone(), r.tags.clone()));
        let session_changed = active != self.session_key;
        if session_changed {
            self.more_menu = None;
            let started = active.is_some();
            // A recording that is still listed keeps its results (on its
            // stopped row); a new recording drops finished results of
            // recordings no longer listed. Statuses of the active
            // recording's other controls end with it.
            let known_sessions: std::collections::HashSet<&str> = model
                .recording
                .iter()
                .map(|r| r.session_id.as_str())
                .chain(model.stopped.iter().map(|s| s.session_id.as_str()))
                .collect();
            self.controls.retain(|key, state| {
                if key.control.per_recording() {
                    key.session
                        .as_deref()
                        .is_some_and(|s| known_sessions.contains(s))
                        || !started
                        || matches!(
                            state.status,
                            ControlStatus::Pending | ControlStatus::Failed(_)
                        )
                } else {
                    (key.session.is_some() && key.session == active)
                        // The state stream can overtake a start or a note
                        // reply. Keep the request until its draft settles.
                        || (matches!(key.control, Control::Start | Control::Note)
                            && state.status == ControlStatus::Pending)
                }
            });
            self.dismiss_dock_attendance(window, cx);
            self.selected_person = None;
            self.tags = None;
            self.live_naming = None;
            self.live_status_turn = None;
            self.live_name_undo = None;
            self.live_batch.clear();
            self.live_revision += 1;
            self.start_refusal = None;
            if let Some(session) = &active {
                let note = self.drafts.note.read(cx).value().to_string();
                if let Some(old) = self.last_shown_session.take()
                    && !note.trim().is_empty()
                {
                    self.old_notes.push((old, note));
                    self.old_notes_copied = false;
                }
                self.drafts = DraftInputs::new(Some(session), window, cx);
                self.picker = None;
                self.watching_stop = None;
                self.last_shown_session.clone_from(&active);
                self.tab = RecordingPanelTab::Transcript;
                self.details_scroll.set_offset(gpui::point(px(0.), px(0.)));
                self.live_scroll.set_offset(gpui::Point::default());
                self.roster_open = false;
            }
            self.capture_ended = match (&self.session_key, started) {
                (Some(shown), false) => Some(EndedCapture {
                    session: shown.clone(),
                    generation: self.generation,
                }),
                _ => None,
            };
            self.transcript = Self::following_list(cx);
            self.following_visible = true;
            self.transcript_selected = None;
            self.reveal_transcript_selection = false;
            self.transcript_menu = None;
            self.transcript_rows.clear();
            self.transcript_key = None;
            self.naming_followed = None;
            self.session_key = active;
        }
        self.sync_titles(window, cx);
        self.sync_live_statuses(window, cx);
        if snapshot_tags != self.snapshot_tags {
            self.tags = snapshot_tags.clone();
            self.snapshot_tags = snapshot_tags;
            self.tag_snapshots += 1;
        }
        self.sync_ticker(cx);
        cx.notify();
    }

    /// One title editor per recording the agent lists as renamable; an
    /// editor follows its recording's title while the user hasn't changed
    /// it, and is dropped once its recording is saved or discarded.
    fn sync_titles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let targets: Vec<(String, Option<String>)> = self
            .model(cx)
            .title_targets()
            .map(|(s, t)| (s.to_owned(), t.map(str::to_owned)))
            .collect();
        let target_ids: std::collections::HashSet<&str> =
            targets.iter().map(|(s, _)| s.as_str()).collect();
        self.titles
            .retain(|session, _| target_ids.contains(session.as_str()));
        for (session, title) in targets {
            if let Some(editor) = self.titles.get_mut(&session) {
                if editor.seen == title {
                    continue;
                }
                let draft = editor.input.read(cx).value().trim().to_owned();
                if draft == editor.seen.as_deref().unwrap_or("") {
                    let text = title.clone().unwrap_or_default();
                    editor
                        .input
                        .update(cx, |input, cx| input.set_value(text, window, cx));
                }
                editor.seen = title;
                continue;
            }
            let text = title.clone().unwrap_or_default();
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(i18n::t(Key::PanelTitleInput, cx))
                    .default_value(text)
            });
            let target = session.clone();
            let subscription = cx.subscribe_in(
                &input,
                window,
                move |this, _, ev: &InputEvent, window, cx| match ev {
                    InputEvent::PressEnter { .. } => this.submit_title(&target, window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            );
            self.titles.insert(
                session,
                TitleEditor {
                    input,
                    revealed: false,
                    return_to_more: false,
                    rename_focus: cx.focus_handle(),
                    discard_focus: cx.focus_handle(),
                    seen: title,
                    _subscription: subscription,
                },
            );
        }
    }

    /// A picker opened on a row that changed, or that left the preview (the
    /// agent keeps only its latest turns), no longer matches what the user
    /// saw: it closes with nothing saved, and says so on that row (or above
    /// the list once the row is gone), never on another one. Statuses of
    /// rows gone from the preview are dropped, except the latest one.
    fn sync_live_statuses(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.model(cx);
        let closed = self.live_naming.as_ref().and_then(|naming| {
            let current = model.turn(&naming.shown.turn_id);
            current
                .is_none_or(|turn| ShownTurn::of(turn) != naming.shown)
                .then(|| {
                    let key = if current.is_none() {
                        Key::FeedbackAgentLineGone
                    } else {
                        Key::FeedbackAgentLineChanged
                    };
                    (naming.shown.clone(), key)
                })
        });
        let latest = self.live_status_turn.clone();
        let before = self.controls.len();
        self.controls.retain(|key, state| {
            key.control != Control::Live
                || state.status == ControlStatus::Pending
                || key.turn == latest
                || key.turn.as_deref().is_some_and(|t| model.turn(t).is_some())
        });
        if self.controls.len() != before {
            self.live_revision += 1;
        }
        if let Some((shown, _)) = &self.live_name_undo
            && model
                .turn(&shown.turn_id)
                .is_none_or(|turn| ShownTurn::of(turn) != *shown)
        {
            self.live_name_undo = None;
        }
        if let Some((shown, text)) = closed {
            if self
                .live_naming
                .as_ref()
                .is_some_and(|naming| naming.picker.read(cx).search_focused(window, cx))
            {
                self.transcript_focus.focus(window, cx);
            }
            self.live_naming = None;
            self.dock_target = dock::DockTarget::SpeakingNow;
            self.set_live_status(
                &shown.session_id,
                &shown.turn_id,
                ControlStatus::Failed(text.into()),
            );
        }
    }

    /// Whether anything shown counts by itself: the recording clock, an
    /// automatic-stop countdown or a retry countdown, in a presented window
    /// connected to the agent. Idle, paused and hidden panels never tick.
    fn needs_tick(&self, cx: &App) -> bool {
        let daemon = self.daemon.read(cx);
        if !self.visible || !daemon.connected {
            return false;
        }
        let model = &daemon.panel;
        if model.recording.as_ref().is_some_and(|r| {
            r.status == RecordingStatus::Recording || r.auto_stop.pending.is_some()
        }) {
            return true;
        }
        model.stopped.iter().any(|s| {
            matches!(s.state, StoppedRecordingState::Retrying { .. })
                && matches!(
                    save_failure(
                        &s.state,
                        model
                            .journal_issues
                            .iter()
                            .find(|issue| issue.session_id == s.session_id),
                    ),
                    Some(SaveFailure::Automatic { .. })
                )
        })
    }

    /// Starts the once-a-second redraw when something counts, and stops it
    /// when nothing does.
    fn sync_ticker(&mut self, cx: &mut Context<Self>) {
        if !self.needs_tick(cx) {
            self.ticker = None;
            return;
        }
        if self.ticker.is_some() {
            return;
        }
        self.ticker = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let ticking = this.update(cx, |this, cx| {
                    let ticking = this.needs_tick(cx);
                    if ticking {
                        cx.notify();
                    }
                    ticking
                });
                if !matches!(ticking, Ok(true)) {
                    break;
                }
            }
            this.update(cx, |this, _| this.ticker = None).ok();
        }));
    }

    /// Whether the once-a-second redraw runs.
    #[cfg(test)]
    pub(crate) fn ticking(&self) -> bool {
        self.ticker.is_some()
    }

    /// Reads, off the UI thread, how many live names of each saved
    /// recording's published meeting await the user's review; once per
    /// meeting, dropped when the agent no longer lists it.
    fn sync_live_reviews(&mut self, cx: &mut Context<Self>) {
        if !self.is_library_matched() {
            self.live_reviews.clear();
            self.live_review_revision = None;
            return;
        }
        if !self.visible {
            return;
        }
        let state = self.state.read(cx);
        let revision = (state.meetings_revision(), state.people_revision());
        if self.live_review_revision.replace(revision) != Some(revision) {
            self.live_reviews.clear();
        }
        let saved: Vec<String> = self
            .model(cx)
            .saved
            .iter()
            .map(|s| s.meeting_id.clone())
            .collect();
        self.live_reviews.retain(|id, _| saved.contains(id));
        let library_revision = self.library_match_revision;
        for meeting_id in saved {
            if self.live_reviews.contains_key(&meeting_id) {
                continue;
            }
            let Ok(id) = MeetingId::parse(&meeting_id) else {
                self.live_reviews.insert(meeting_id, LiveReviews::Unknown);
                continue;
            };
            self.live_reviews
                .insert(meeting_id.clone(), LiveReviews::Reading);
            let library = self.state.read(cx).library().clone();
            let read = cx.background_executor().spawn(async move {
                library
                    .load_meeting_without_words(&id)
                    .map(|meeting| live_publication(&library, &meeting))
            });
            cx.spawn(async move |this, cx| {
                let reviews = match read.await {
                    Ok(reviews) => reviews,
                    Err(_) => {
                        tracing::warn!("a saved recording's meeting could not be read for review");
                        LiveReviews::Unknown
                    }
                };
                this.update(cx, |this, cx| {
                    if this.is_library_matched()
                        && this.library_match_revision == library_revision
                        && this.live_review_revision == Some(revision)
                        && let Some(held) = this.live_reviews.get_mut(&meeting_id)
                        && *held == LiveReviews::Reading
                    {
                        *held = reviews;
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
    }

    /// How many live names of the saved meeting `meeting_id` await review,
    /// once read.
    pub fn live_reviews(&self, meeting_id: &str) -> Option<usize> {
        match self.live_reviews.get(meeting_id)? {
            LiveReviews::Published { review_count, .. } => Some(*review_count),
            LiveReviews::Reading | LiveReviews::Unknown => None,
        }
    }

    fn sync_roster(&mut self, cx: &mut Context<Self>) {
        let Some(library_revision) = self.library_link_revision(cx) else {
            return;
        };
        let people_revision = self.state.read(cx).people_revision();
        let recording = self.daemon.read(cx).panel.recording.as_ref();
        let key = recording.map_or((None, Vec::new(), 0), |recording| {
            (
                Some(recording.session_id.clone()),
                recording.participants.clone(),
                people_revision,
            )
        });
        if self.roster_key == key {
            return;
        }
        if self.roster_key.0 != key.0 {
            self.selected_person = None;
        }
        self.roster_key = key.clone();
        self.confirmed.retain(|id, _| key.1.contains(id));
        for id in &key.1 {
            self.confirmed
                .entry(id.clone())
                .or_insert_with(|| RosterPerson {
                    name: id.clone(),
                    emails: Vec::new(),
                });
        }
        if key.1.is_empty() {
            return;
        }
        let library = self.state.read(cx).library().clone();
        let ids = key.1.clone();
        let load = cx.background_executor().spawn(async move {
            ids.into_iter()
                .map(|id| {
                    let person = broscribe_core::PersonId::parse(&id)
                        .ok()
                        .and_then(|id| library.load_person(&id).ok());
                    let person = person.map_or_else(
                        || RosterPerson {
                            name: id.clone(),
                            emails: Vec::new(),
                        },
                        |p| RosterPerson {
                            name: p.name,
                            emails: p.emails,
                        },
                    );
                    (id, person)
                })
                .collect::<BTreeMap<_, _>>()
        });
        cx.spawn(async move |this, cx| {
            let people = load.await;
            this.update(cx, |this, cx| {
                if this.roster_key == key
                    && this.library_link_is_current(Some(library_revision), cx)
                {
                    this.confirmed = people;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Turns automatic stop on or off for the active recording, or links it
    /// to a fresh detected call, against the shown binding generation.
    pub(super) fn set_auto_stop(
        &mut self,
        (session, shown): &(String, AutoStopStatus),
        enabled: bool,
        app_id: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(current) = self
            .model(cx)
            .recording
            .as_ref()
            .filter(|recording| recording.session_id == *session)
            .map(|recording| &recording.auto_stop)
        else {
            return;
        };
        if current.generation != shown.generation
            || current.pending.as_ref().map(|pending| pending.reason)
                != shown.pending.as_ref().map(|pending| pending.reason)
            || app_id.as_ref().is_some_and(|id| {
                !shown.candidates.iter().any(|candidate| {
                    candidate.app_id == *id && current.candidates.contains(candidate)
                })
            })
        {
            return;
        }
        let session = session.clone();
        let call = auto_stop_call(&session, shown, enabled, app_id);
        self.submit(
            ControlKey::new(Control::AutoStop, Some(&session)),
            call,
            window,
            cx,
            move |this, value, current, _, cx| {
                let Ok(status) = serde_json::from_value::<AutoStopStatus>(value) else {
                    return ControlStatus::Failed(Key::FeedbackAgentInvalidReply.into());
                };
                if current {
                    let answer = status.clone();
                    this.daemon.update(cx, |daemon, cx| {
                        if daemon.panel.apply_auto_stop(&session, answer) {
                            cx.notify();
                        }
                    });
                }
                auto_stop_outcome(&status)
            },
        );
    }

    fn attendance_picker(
        &self,
        target: AttendanceTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<PersonPicker>, Subscription) {
        let picker = cx.new(|cx| {
            PersonPicker::new_unfocused(
                self.state.clone(),
                i18n::t(Key::PanelControlsPickerTitle, cx),
                window,
                cx,
            )
        });
        let subscription = cx.subscribe_in(
            &picker,
            window,
            move |this, picker, ev: &PersonPickerEvent, window, cx| {
                if !this.roster_open
                    || !this.attendance_is_current(&target, cx)
                    || !this
                        .picker
                        .as_ref()
                        .is_some_and(|(current, _)| current == picker)
                {
                    return;
                }
                match ev {
                    PersonPickerEvent::Picked(choice) => {
                        this.confirm_participant(&target, choice.clone(), window, cx)
                    }
                    PersonPickerEvent::Cancelled => {
                        this.selected_person = None;
                        this.roster_open = false;
                        picker.update(cx, |p, cx| p.set_query("", window, cx));
                        if !this.dismiss_dock_attendance(window, cx) {
                            this.roster_focus.focus(window, cx);
                        }
                        cx.notify();
                    }
                }
            },
        );
        (picker, subscription)
    }

    pub(super) fn open_dock_attendance(
        &mut self,
        target: &AttendanceTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.attendance_is_current(target, cx)
            || self.dock_attendance.is_some()
            || self.live_naming.is_some()
        {
            return;
        }
        self.picker = Some(self.attendance_picker(target.clone(), window, cx));
        let picker = &self.picker.as_ref().expect("picker just created").0;
        let opened_picker = picker.entity_id();
        self.selected_person = None;
        self.roster_open = true;
        let panel = cx.weak_entity();
        let target = target.clone();
        self.dock_attendance = Some(crate::ui::naming_popover::NamingPopover::open(
            self.dock_add_focus.clone(),
            picker,
            move |window, cx| {
                let _ = panel.update(cx, |this, cx| {
                    if this.attendance_is_current(&target, cx)
                        && this
                            .picker
                            .as_ref()
                            .is_some_and(|(picker, _)| picker.entity_id() == opened_picker)
                        && this.dismiss_dock_attendance(window, cx)
                        && let Some((picker, _)) = &this.picker
                    {
                        picker.update(cx, |picker, cx| picker.set_query("", window, cx));
                        cx.notify();
                    }
                });
            },
            window,
            cx,
        ));
        cx.notify();
    }

    fn dismiss_dock_attendance(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(popover) = self.dock_attendance.take() else {
            return false;
        };
        self.roster_open = false;
        popover.dismiss(window, cx);
        true
    }

    pub(super) fn open_roster(
        &mut self,
        target: &AttendanceTarget,
        person_id: Option<String>,
        query: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_library_match_now(window, cx);
        if !self.attendance_is_current(target, cx) {
            return;
        }
        self.dismiss_dock_attendance(window, cx);
        let (picker, subscription) = self.attendance_picker(target.clone(), window, cx);
        self.selected_person = person_id;
        self.roster_open = true;
        picker.update(cx, |picker, cx| {
            picker.set_query(query, window, cx);
            picker.focus_search(window, cx);
        });
        self.picker = Some((picker, subscription));
        cx.notify();
    }

    fn reveal_title(
        &mut self,
        session: &str,
        return_to_more: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.daemon.read(cx).connected {
            return;
        }
        let active = self.model(cx).active_session() == Some(session);
        let Some(editor) = self.titles.get_mut(session) else {
            return;
        };
        editor.revealed = true;
        editor.return_to_more = return_to_more;
        self.temporarily_expanded = true;
        if active {
            self.tab = RecordingPanelTab::Transcript;
        }
        let focus = editor.input.read(cx).focus_handle(cx);
        window.on_next_frame(move |window, cx| focus.focus(window, cx));
        cx.notify();
    }

    pub(in crate::views::panel) fn cancel_title(
        &mut self,
        session: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let active = self.model(cx).active_session() == Some(session);
        let Some(editor) = self.titles.get_mut(session) else {
            return;
        };
        editor.revealed = false;
        let value = editor.seen.clone().unwrap_or_default();
        editor
            .input
            .update(cx, |input, cx| input.set_value(value, window, cx));
        if active && self.live.is_some() && editor.seen.is_none() {
            // The Live view has no More menu, and an untitled recording
            // keeps its title field open: focus stays in it.
            editor.input.read(cx).focus_handle(cx).focus(window, cx);
        } else if active && self.live.is_none() && (editor.return_to_more || editor.seen.is_none())
        {
            self.more_focus.focus(window, cx);
        } else {
            editor.rename_focus.focus(window, cx);
        }
        cx.stop_propagation();
        cx.notify();
    }
}

/// Read names and learning evidence from published data. Promotion alone
/// can establish a speaker name, while learning runs separately.
fn live_publication(
    library: &broscribe_core::Library,
    meeting: &broscribe_core::schema::Meeting,
) -> LiveReviews {
    use broscribe_core::schema::VoiceprintKind;
    let mut people = BTreeMap::new();
    for speaker in &meeting.speakers {
        let Some(promotion) = &speaker.live_promotion else {
            continue;
        };
        if speaker.person_id.as_ref() == Some(&promotion.person_id) {
            people
                .entry(&promotion.person_id)
                .or_insert_with(Vec::new)
                .push(speaker.id);
        }
    }
    let mut named = Vec::new();
    let mut learned = Vec::new();
    for (id, speakers) in people {
        let Ok(person) = library.load_person(id) else {
            continue;
        };
        if library.load_voiceprints(id).is_ok_and(|prints| {
            prints.embeddings.iter().any(|print| {
                let source = &print.source;
                source.kind == VoiceprintKind::LiveConfirmation
                    && source.meeting_id.as_ref() == Some(&meeting.id)
                    && source.speaker_namespace == meeting.speaker_namespace
                    && source
                        .speaker_id
                        .is_some_and(|speaker| speakers.contains(&speaker))
            })
        }) {
            learned.push(person.name.clone());
        }
        named.push(person.name);
    }
    named.sort();
    learned.sort();
    LiveReviews::Published {
        review_count: broscribe_core::live_identity::review_count(meeting),
        named,
        learned,
    }
}
