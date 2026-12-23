//! The main window shell: toolbar, sidebar, banners, the current [`Route`], Activity
//! and a drop target for files anywhere on the window; and the window a
//! launch that cannot start shows instead ([`open_startup_error_window`]).
//!
//! View lifetimes: the library view lives as long as the window; People,
//! and Review queue are created on first visit
//! and kept; the meeting view and the import sheet are created for their
//! route and dropped when it changes. On first run the setup assistant
//! opens in a separate window. Each view's
//! root is the window's one `Role::Main` region.
//!
//! The shell repaints only when what it shows itself (route, review count,
//! banner text) changes; views follow the state on their own.
//!
//! Settings changed by another process (`broscribe config …`) are read again
//! off the UI thread whenever the window becomes active
//! ([`reload_config`]); the state keeps only a newer revision. The saved
//! reading size scales gpui-component's theme text sizes
//! ([`follow_reading_size`]): every rem-based size in every window follows,
//! the theme's colours and mode stay as they are.
//!
//! The BroScribe theme itself (light and dark, following the system
//! appearance) is installed by [`theme::init`] before the first window.

pub mod assets;
pub mod brand;
pub mod chrome;
pub mod fonts;
pub mod format;
pub(crate) mod icons;
pub(crate) mod keymap;
pub mod kit;
pub(crate) mod naming_popover;
pub(crate) mod once;
// Written by `scripts/palette.py --theme-json`; rustfmt would
// make it differ from what `--check-generated` expects.
#[rustfmt::skip]
mod palette_gen;
pub(crate) mod preferred_languages;
pub mod record_control;
pub(crate) mod rich_text;
pub(crate) mod select;
#[path = "views/settings/window.rs"]
pub mod settings_window;
#[path = "views/setup/window.rs"]
pub(crate) mod setup_window;
mod sidebar;
use sidebar::{
    SIDEBAR_FULL_BREAKPOINT, SIDEBAR_FULL_WIDTH, SettingsSidebarProps, SidebarActivity,
    SidebarMode, SidebarPlace, SidebarProps, render_settings_sidebar, render_sidebar,
    sidebar_hosts_inline, sidebar_rail_width,
};
pub(crate) mod terms;
pub mod type_scale;
use type_scale::{TextRole, TextRoleExt as _, tabular};
#[cfg(test)]
mod scroll_regions;
#[cfg(test)]
mod tab_stop_rules;
pub mod theme;
#[cfg(test)]
pub(crate) mod transient_editors;
#[cfg(test)]
pub(crate) mod u56_tests;
pub mod windows;

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::ui::kit::Button;
use crate::ui::kit::DialogBody as _;
use crate::ui::kit::Input;
use broscribe_core::MeetingId;
use broscribe_core::config::ReadingSize;
#[cfg(test)]
use broscribe_core::learning::REIDENTIFY_KIND;
use broscribe_platform::{AnnouncementPriority, Announcer, HostPlatform, StatusIconPlace};
use gpui::base::ElementExt as _;
use gpui::base::FocusTrapElement as _;
use gpui::base::Selectable as _;
use gpui::component::button::ButtonVariants as _;
use gpui::component::input::{InputEvent, InputState};
use gpui::component::{ActiveTheme as _, Disableable as _, Root, Theme, WindowExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, AppContext as _, Bounds, ClipboardItem, Context, Div, Element, ElementId,
    Entity, EntityId, ExternalPaths, Focusable as _, Global, GlobalElementId, InspectorElementId,
    InteractiveElement as _, IntoElement, KeyDownEvent, LayoutId, ParentElement, Pixels, Position,
    Render, Role, SharedString, Stateful, StatefulInteractiveElement, Style, Styled as _,
    Subscription, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowId, WindowOptions,
    div, px, size,
};

#[cfg(test)]
use crate::jobs::FailedJob;
use crate::jobs::WorkerState;
use crate::launch::StartupFailure;
use crate::state::{AppState, Route, SettingsPage};
use crate::views::import_sheet::{ImportRuns, ImportSheet, accepts_drop, dropped_paths};
use crate::views::library::{LibraryEvent, LibraryPlace, LibraryView};
use crate::views::meeting::{MeetingView, MeetingWriteResult};
use crate::views::people::PeopleView;
use crate::views::review::{ReviewTab, ReviewView};
use crate::views::setup::{self, SetupDeps};

/// How often an open window checks whether the local day changed.
const DAY_CHECK: std::time::Duration = std::time::Duration::from_secs(30);
const PANE_WIDE_BREAKPOINT: f32 = 62.5;
#[cfg(test)]
const TOOLBAR_SEARCH_LABEL: &str = "Search what was said, people, tags";
const TOOLBAR_SEARCH_WIDTH: gpui::Rems = gpui::rems(21.5);

fn macos_top_titlebar_min_height(rem: Pixels) -> Pixels {
    px(40.).max(gpui::rems(2.25).to_pixels(rem))
}

fn macos_top_titlebar_needed(host: HostPlatform, fullscreen: bool, mode: SidebarMode) -> bool {
    host == HostPlatform::MacOs && !fullscreen && mode == SidebarMode::Hidden
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PaneLayout {
    Single,
    Split,
    Wide,
}

impl PaneLayout {
    pub(crate) fn for_window(window: &Window) -> Self {
        Self::at_width(window.viewport_size().width / window.rem_size())
    }

    fn at_width(rems: f32) -> Self {
        if rems < 47.5 {
            Self::Single
        } else if rems < PANE_WIDE_BREAKPOINT {
            Self::Split
        } else {
            Self::Wide
        }
    }
}

use crate::jobs::WorkerNotice;

/// What the shell itself shows from the app state.
#[derive(Clone, Debug, PartialEq)]
struct ShellSnapshot {
    route: Route,
    meetings_count: Option<usize>,
    review_count: Option<usize>,
    review_count_error: Option<crate::state::ReviewFailure>,
    index_upgrade_progress: Option<Key>,
    worker_notice: Option<WorkerNotice>,
    setup_incomplete: bool,
    setup_progress: Option<usize>,
}

impl ShellSnapshot {
    fn of(state: &AppState) -> Self {
        Self {
            route: state.route().clone(),
            meetings_count: state.meetings_count(),
            review_count: state.review_count(),
            review_count_error: state.review_count_error().cloned(),
            index_upgrade_progress: state.index_upgrade().progress_key(),
            worker_notice: WorkerNotice::from_worker_state(&state.jobs().worker),
            setup_progress: state
                .config()
                .setup
                .defer_assistant
                .then(|| setup::unfinished_essentials(state.config()))
                .flatten(),
            setup_incomplete: !state
                .config()
                .setup
                .completed_steps
                .iter()
                .any(|step| step == setup::ASSISTANT_DONE),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ToolbarChrome {
    Unified,
    Native,
    Client,
}

impl ToolbarChrome {
    fn for_window(host: HostPlatform, client_decorated: bool) -> Self {
        if client_decorated {
            Self::Client
        } else if host == HostPlatform::MacOs {
            Self::Unified
        } else {
            Self::Native
        }
    }
}

struct HistoryEntry {
    route: Route,
    review_tab: Option<ReviewTab>,
    list: Option<LibraryPlace>,
}

impl HistoryEntry {
    fn people(person: Option<broscribe_core::PersonId>) -> Self {
        Self {
            route: Route::People { person },
            list: None,
            review_tab: None,
        }
    }
}

fn is_meeting_list(route: &Route) -> bool {
    matches!(route, Route::Meetings | Route::LibraryPerson { .. })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrayNoticeKind {
    TrayTip,
    NoTray,
}

impl TrayNoticeKind {
    const fn id(self) -> &'static str {
        match self {
            Self::TrayTip => "tray-tip",
            Self::NoTray => "no-tray",
        }
    }

    const fn key(self) -> Key {
        match self {
            Self::TrayTip => Key::ShellTrayTip,
            Self::NoTray => Key::ShellTrayNoTray,
        }
    }
}

#[derive(Clone, Debug)]
enum CommandNotice {
    Keys {
        title: Key,
        detail: Key,
    },
    /// No reply means the wait for the agent timed out.
    QuitStopFailed(Option<broscribe_ipc::IpcError>),
}

impl CommandNotice {
    fn render_texts(&self, cx: &App) -> (&'static str, SharedString) {
        let locale = i18n::locale(cx);
        match self {
            Self::Keys { title, detail } => (
                i18n::t_in(locale, *title),
                i18n::t_in(locale, *detail).into(),
            ),
            Self::QuitStopFailed(error) => {
                let cause = match error {
                    None => i18n::t_in(locale, Key::QuitStopTimeout).to_owned(),
                    Some(error) if error.code == broscribe_core::lifecycle::STALE_SESSION => {
                        i18n::t_in(locale, Key::FeedbackAgentStaleSession).to_owned()
                    }
                    Some(error) => crate::daemon::agent_error_text_in(locale, error),
                };
                let detail = crate::jobs::failure_text(
                    "",
                    &cause,
                    i18n::t_in(locale, Key::QuitStopFailedHint),
                );
                (i18n::t_in(locale, Key::QuitStopFailedTitle), detail.into())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RetryConfirmationScope {
    Unscoped,
    ActivityVisit(u64),
    MeetingVisit { id: MeetingId, visit: u64 },
}

impl RetryConfirmationScope {
    fn is_live(&self, state: &AppState) -> bool {
        match self {
            Self::Unscoped => true,
            Self::ActivityVisit(visit) => {
                matches!(state.route(), Route::Activity) && state.route_visit() == *visit
            }
            Self::MeetingVisit { id, visit } => {
                state.route().selected_meeting() == Some(id) && state.route_visit() == *visit
            }
        }
    }
}

#[derive(Clone)]
pub(crate) enum PendingLeaveAction {
    Section {
        index: usize,
        arrow: bool,
        focus_place: Option<SidebarPlace>,
    },
    Route(Route),
    ReviewNotes(MeetingId),
    Search,
    Import {
        folder: bool,
    },
}

pub struct MainWindow {
    state: Entity<AppState>,
    deps: SetupDeps,
    library: Entity<LibraryView>,
    meeting: Option<(MeetingId, Entity<MeetingView>)>,
    retry_confirmations: VecDeque<(MeetingId, Option<serde_json::Value>, RetryConfirmationScope)>,
    recording_confirmation_results: VecDeque<MeetingWriteResult>,
    meeting_subscriptions: Option<[Subscription; 2]>,
    library_index_banner: crate::views::library::IndexBannerState,
    imports: Entity<ImportRuns>,
    import: Option<gpui::WeakEntity<ImportSheet>>,
    import_drop: Option<bool>,
    import_drag_paths: Vec<PathBuf>,
    people: Option<Entity<PeopleView>>,
    review: Option<Entity<ReviewView>>,
    actions: crate::views::actions::Surface,
    activity: crate::views::activity::Surface,
    search: crate::views::search::Surface,
    today: crate::views::today::Surface,
    live_page: Entity<crate::views::live::LiveView>,
    import_page: Option<Entity<ImportSheet>>,
    dictation_page: Entity<crate::views::dictation::DictationView>,
    settings: Option<Entity<crate::views::settings::SettingsView>>,
    settings_open: bool,
    last_settings_page: Option<SettingsPage>,
    settings_list_focus: gpui::FocusHandle,
    settings_list_scroll: gpui::ScrollHandle,
    pending_leave: Option<PendingLeaveAction>,
    settings_return_focus: Option<gpui::FocusHandle>,
    last_route: Option<Route>,
    back: VecDeque<HistoryEntry>,
    forward: VecDeque<HistoryEntry>,
    history_target: Option<HistoryEntry>,
    last_meetings_place: Option<LibraryPlace>,
    list_selection: bool,
    keep_sidebar_focus: bool,
    sidebar_visible: bool,
    sidebar_open_narrow: bool,
    sidebar_narrow: bool,
    identify_navigation: bool,
    sidebar_cursor: usize,
    sidebar_rows: [gpui::FocusHandle; SidebarPlace::ALL.len()],
    sidebar_toggle_focus: gpui::FocusHandle,
    pane_layout: PaneLayout,
    toolbar_focus: gpui::FocusHandle,
    recording_control: Entity<record_control::RecordControl>,
    identify_record_controls: Entity<record_control::IdentifyRecordControls>,
    sidebar_record_slot: Entity<record_control::SidebarRecordSlot>,
    sidebar_activity: Entity<SidebarActivity>,
    recording_banners: Entity<record_control::RecordBanners>,
    recording_announcements: Entity<record_control::RecordAnnouncements>,
    host: HostPlatform,
    main_menu_focus: gpui::FocusHandle,
    main_menu: Option<kit::RowPopup>,
    /// Where the Main menu's button is, for the menu below it.
    main_menu_bounds: Rc<std::cell::Cell<gpui::Bounds<gpui::Pixels>>>,
    toolbar_search: Entity<InputState>,
    toolbar_search_button: gpui::FocusHandle,
    keywords_only_focus: gpui::FocusHandle,
    sidebar_focus: gpui::FocusHandle,
    sidebar_overlay_focus: gpui::FocusHandle,
    content_focus: gpui::FocusHandle,
    command_focus_gen: u64,
    last_area_focus: [Option<gpui::WeakFocusHandle>; 4],
    command_notice: Option<CommandNotice>,
    tray_notice: Option<TrayNoticeKind>,
    tray_place: StatusIconPlace,
    /// What was last rendered from the state.
    shown: ShellSnapshot,
    /// The local day the open pages follow.
    day: format::LocalDay,
    _day_watch: gpui::Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl MainWindow {
    fn set_command_notice(view: gpui::AnyView, notice: CommandNotice, cx: &mut App) -> bool {
        let Ok(view) = view.downcast::<Self>() else {
            return false;
        };
        view.update(cx, |view, cx| {
            view.command_notice = Some(notice);
            cx.notify();
        });
        true
    }

    pub(crate) fn show_command_notice_keys(
        view: gpui::AnyView,
        title: Key,
        detail: Key,
        cx: &mut App,
    ) -> bool {
        Self::set_command_notice(view, CommandNotice::Keys { title, detail }, cx)
    }

    pub(crate) fn show_quit_stop_failed_notice(
        view: gpui::AnyView,
        cause: Option<broscribe_ipc::IpcError>,
        cx: &mut App,
    ) -> bool {
        Self::set_command_notice(view, CommandNotice::QuitStopFailed(cause), cx)
    }

    pub fn new(
        state: Entity<AppState>,
        deps: SetupDeps,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        follow_reading_size(&state, cx);
        register_main_window(window, cx);
        let library = cx.new(|cx| {
            let mut library = LibraryView::new(state.clone(), window, cx);
            library.embed();
            library
        });
        let imports = ImportRuns::global(cx);
        let updates = crate::views::update::UpdateView::shared(&state, cx);
        let update_display = |view: &crate::views::update::UpdateView, cx: &App| {
            (view.card_state(cx), view.postponed_version(cx))
        };
        let mut last_update_display = update_display(updates.read(cx), cx);
        let toolbar_search = cx.new(|cx| {
            InputState::new(window, cx).placeholder(i18n::t(Key::ShellSearchPlaceholder, cx))
        });
        let recording_control = cx.new(|cx| record_control::RecordControl::new(state.clone(), cx));
        let identify_record_controls =
            cx.new(|cx| record_control::IdentifyRecordControls::new(&recording_control, cx));
        let sidebar_record_slot =
            cx.new(|cx| record_control::SidebarRecordSlot::new(&recording_control, cx));
        let recording_banners =
            cx.new(|cx| record_control::RecordBanners::new(recording_control.clone(), cx));
        let recording_announcements =
            cx.new(|cx| record_control::RecordAnnouncements::new(recording_control.clone(), cx));
        let mut capturing = recording_control.read(cx).in_capture();
        let keywords_only_focus = cx.focus_handle();
        let subscriptions = vec![
            cx.on_blur(
                &toolbar_search.read(cx).focus_handle(cx),
                window,
                |_, _, cx| {
                    cx.notify();
                },
            ),
            cx.on_blur(&keywords_only_focus, window, |_, _, cx| cx.notify()),
            cx.subscribe_in(&toolbar_search, window, |this, input, event, window, cx| {
                let value = input.read(cx).value();
                let query = value.trim();
                let submit = matches!(event, InputEvent::PressEnter { .. });
                if query.is_empty() {
                    let cleared = matches!(event, InputEvent::Change)
                        && matches!(this.state.read(cx).route(), Route::Search { .. });
                    if submit || cleared {
                        this.clear_toolbar_search(window, cx);
                    }
                } else if submit {
                    let route = Route::Search {
                        query: query.to_owned(),
                    };
                    if this.state.read(cx).route() != &route {
                        this.go(route, cx);
                    }
                }
            }),
            cx.observe(&library, |this, library, cx| {
                let banner = library.read(cx).index_banner_state(cx);
                if this.library_index_banner != banner {
                    this.library_index_banner = banner;
                    cx.notify();
                }
            }),
            cx.observe(&recording_control, move |_, control, cx| {
                let next = control.read(cx).in_capture();
                if capturing != next {
                    capturing = next;
                    cx.notify();
                }
            }),
            cx.observe(&recording_banners, |_, _, cx| cx.notify()),
            cx.observe_in(&updates, window, move |_, updates, window, cx| {
                let next = update_display(updates.read(cx), cx);
                if next != last_update_display {
                    if last_update_display.0.is_some() && next.0 != last_update_display.0 {
                        Self::restore_missing_focus(window, cx);
                    }
                    last_update_display = next;
                    cx.notify();
                }
            }),
            cx.observe_in(&imports, window, |this, _, window, cx| {
                this.sync_import_dialog(window, cx);
                cx.notify();
            }),
            // Follow route changes; repaint only when what the shell shows
            // changed (progress that changes no line repaints nothing).
            cx.observe_in(&state, window, |this, state, window, cx| {
                this.sync_sidebar_targets(cx);
                this.sync_route(window, cx);
                let shown = ShellSnapshot::of(state.read(cx));
                if shown != this.shown {
                    if this.tray_place == StatusIconPlace::NotificationArea
                        && !shown.setup_incomplete
                        && this.shown.setup_incomplete
                    {
                        this.tray_notice = tray_notice(
                            this.tray_place,
                            true,
                            &state.read(cx).paths().data_dir,
                            cx,
                        );
                    }
                    if shown.route != this.shown.route {
                        crate::ui_state::remember_section(&shown.route, cx);
                    }
                    this.shown = shown;
                    cx.notify();
                }
            }),
            cx.subscribe_in(
                &state,
                window,
                |this, _, event: &crate::state::AppEvent, window, cx| {
                    if let crate::state::AppEvent::NewMeetingAction(id) = event
                        && this.state.read(cx).route() == &Route::meeting(id.clone())
                    {
                        this.state
                            .update(cx, |state, cx| state.navigate(Route::Actions, cx));
                        this.sync_route(window, cx);
                        this.actions.begin(Some(id.clone()), window, cx);
                    }
                    if let crate::state::AppEvent::OpenTodayActions { due_today } = event
                        && matches!(this.state.read(cx).route(), Route::Today)
                    {
                        // Filters first: showing the page then reads once.
                        this.actions.show_today(*due_today, window, cx);
                        this.state
                            .update(cx, |state, cx| state.navigate(Route::Actions, cx));
                        this.sync_route(window, cx);
                    }
                    if let crate::state::AppEvent::OpenLinkedActions { meeting, owner } = event {
                        this.actions
                            .show_linked(meeting.clone(), owner.clone(), window, cx);
                        this.state
                            .update(cx, |state, cx| state.navigate(Route::Actions, cx));
                        this.sync_route(window, cx);
                    }
                    if matches!(event, crate::state::AppEvent::MeetingsWithoutSummary)
                        && matches!(this.state.read(cx).route(), Route::Actions | Route::Today)
                    {
                        let today = matches!(this.state.read(cx).route(), Route::Today);
                        this.state
                            .update(cx, |state, cx| state.navigate(Route::Meetings, cx));
                        // Restore the destination before applying the source page’s filters.
                        this.sync_route(window, cx);
                        this.library
                            .update(cx, |view, cx| view.show_without_summary(today, window, cx));
                    }
                    if let crate::state::AppEvent::ConfirmRetriedDeletion {
                        id,
                        recording_plan,
                        activity_visit,
                    } = event
                    {
                        this.prune_stale_retry_confirmations(cx);
                        let incoming_scope = activity_visit.map_or(
                            RetryConfirmationScope::Unscoped,
                            RetryConfirmationScope::ActivityVisit,
                        );
                        let fence = recording_plan
                            .as_ref()
                            .and_then(|plan| plan["recording_fence"].as_str());
                        if let Some((_, _, existing_scope)) = this
                            .retry_confirmations
                            .iter_mut()
                            .find(|(queued_id, queued, _)| {
                                queued_id == id
                                    && queued
                                        .as_ref()
                                        .and_then(|plan| plan["recording_fence"].as_str())
                                        == fence
                            })
                        {
                            if *existing_scope != RetryConfirmationScope::Unscoped
                                && incoming_scope == RetryConfirmationScope::Unscoped
                            {
                                *existing_scope = RetryConfirmationScope::Unscoped;
                                cx.notify();
                            }
                        } else if incoming_scope.is_live(this.state.read(cx))
                            && !this.meeting.as_ref().is_some_and(|(shown, view)| {
                                shown == id
                                    && fence.is_some()
                                    && view.read(cx).recording_confirmation_fence() == fence
                            })
                        {
                            this.retry_confirmations.push_back((
                                id.clone(),
                                recording_plan.clone(),
                                incoming_scope,
                            ));
                            cx.notify();
                        }
                    }
                    if let crate::state::AppEvent::OpenMeetingLine { id, segment } = event {
                        this.sync_sidebar_targets(cx);
                        this.sync_route(window, cx);
                        if let Some((shown, meeting)) = &this.meeting
                            && shown == id
                        {
                            let snippet = this
                                .state
                                .read(cx)
                                .search()
                                .transcript_match(id)
                                .filter(|hit| hit.segment == Some(*segment))
                                .map(|hit| hit.snippet.clone())
                                .unwrap_or_default();
                            meeting.update(cx, |view, cx| {
                                view.open_library_match(*segment, &snippet, true, window, cx)
                            });
                        }
                    }
                    if let crate::state::AppEvent::PreviewPeopleMerge(pair) = event {
                        this.sync_sidebar_targets(cx);
                        this.sync_route(window, cx);
                        if let Some(review) = &this.review {
                            review
                                .update(cx, |view, cx| view.preview_people_merge(pair.clone(), cx));
                        }
                    }
                    if let crate::state::AppEvent::MeetingDeleted(id) = event
                        && this.state.read(cx).route().selected_meeting() == Some(id)
                    {
                        this.library.update(cx, |library, cx| {
                            library.select_after_deleting(id, cx);
                        });
                        this.back
                            .retain(|entry| entry.route.selected_meeting() != Some(id));
                        this.forward
                            .retain(|entry| entry.route.selected_meeting() != Some(id));
                        let entry = if this.back.back().is_some_and(|entry| {
                            is_meeting_list(&entry.route)
                                || matches!(entry.route, Route::Search { .. })
                        }) {
                            let mut entry = this.back.pop_back().expect("list history");
                            if let Some(place) = &mut entry.list {
                                place.replace_deleted_selection(id, this.library.read(cx));
                            }
                            entry
                        } else {
                            HistoryEntry {
                                route: Route::Meetings,
                                review_tab: None,
                                list: None,
                            }
                        };
                        let route = entry.route.clone();
                        this.history_target = Some(entry);
                        this.go(route, cx);
                        this.sync_sidebar_targets(cx);
                        this.sync_route(window, cx);
                    }
                    if matches!(event, crate::state::AppEvent::MeetingDeleted(_)) {
                        this.library.update(cx, |_, cx| cx.notify());
                    }
                    if matches!(event, crate::state::AppEvent::OpenMainWindow) && this.settings_open
                    {
                        this.leave_settings(window, cx);
                    }
                },
            ),
            // Where it was left, for the next time it opens (SHL-39); kept
            // in memory and written when a window closes or the app quits.
            cx.observe_window_bounds(window, |this, window, cx| {
                crate::ui_state::remember_main_window(window, cx);
                this.sync_pane_layout(window, cx);
            }),
            cx.subscribe_in(
                &library,
                window,
                |this, _, event: &LibraryEvent, window, cx| {
                    let (id, segment, action) = match event {
                        LibraryEvent::SelectMeeting {
                            id,
                            segment,
                            action,
                        } => (id, segment, action),
                        LibraryEvent::FocusSearch => {
                            this.focus_toolbar_search(window, cx);
                            return;
                        }
                    };
                    let opening = this.state.read(cx).route().selected_meeting() != Some(id);
                    this.list_selection = opening;
                    if let (None, Some(segment)) = (action, segment) {
                        this.state.update(cx, |state, cx| {
                            state.open_meeting_at_line(id.clone(), *segment, cx)
                        });
                    } else {
                        this.state
                            .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                        this.sync_sidebar_targets(cx);
                        this.sync_route(window, cx);
                        if let Some((_, meeting)) = &this.meeting {
                            if let Some(action) = action {
                                meeting.update(cx, |view, cx| {
                                    view.open_library_command(*action, window, cx)
                                });
                            } else {
                                this.focus_detail_next_frame(window, cx);
                            }
                        }
                    }
                },
            ),
            // Files and settings may have changed while another app was in
            // front.
            cx.observe_window_activation(window, |this, window, cx| {
                crate::menu::window_activation_changed(cx);
                if window.is_window_active() {
                    this.follow_day(cx);
                    let state = this.state.clone();
                    if let Some(daemon) = state.read(cx).daemon() {
                        daemon.read(cx).refresh_capture_access(cx);
                    }
                    if let Some(agent) = state.read(cx).agent_starter() {
                        agent.update(cx, |agent, cx| agent.refresh_service(cx));
                    }
                    if let Some(controller) = state.read(cx).dictation().cloned() {
                        let on_dictation = state.read(cx).route() == &Route::Dictation
                            || this.settings.as_ref().is_some_and(|settings| {
                                settings.read(cx).current_page() == SettingsPage::Dictation
                            });
                        controller.update(cx, |ctl, cx| {
                            ctl.refresh_permissions(cx);
                            if on_dictation {
                                ctl.refresh_recents(cx);
                            }
                        });
                    }
                    state.update(cx, |state, cx| state.window_activated(cx));
                    crate::views::update::UpdateView::shared(&state, cx)
                        .update(cx, |updates, cx| updates.refresh(cx));
                    reload_config(&state, cx);
                }
            }),
            cx.observe_global_in::<i18n::ActiveLocale>(window, |this, window, cx| {
                this.close_main_menu(window, cx);
                let placeholder = i18n::t(Key::ShellSearchPlaceholder, cx);
                this.toolbar_search.update(cx, |input, cx| {
                    input.set_placeholder(placeholder, window, cx);
                });
                this.update_window_title(window, cx);
                cx.notify();
            }),
        ];
        let shown = ShellSnapshot::of(state.read(cx));
        let tray_place = status_icon_place(cx);
        let tray_notice = tray_notice(
            tray_place,
            !shown.setup_incomplete,
            &state.read(cx).paths().data_dir,
            cx,
        );
        let sidebar_visible = crate::ui_state::sidebar_visible(cx);
        let sidebar_rows: [gpui::FocusHandle; SidebarPlace::ALL.len()] =
            std::array::from_fn(|_| cx.focus_handle());
        let weak_shell = cx.weak_entity();
        let activity_focus = sidebar_rows[SidebarPlace::Activity as usize].clone();
        let sidebar_activity = cx.new(|cx| {
            SidebarActivity::new(
                state.clone(),
                activity_focus,
                false,
                false,
                std::rc::Rc::new(move |window, cx| {
                    let _ = weak_shell.update(cx, |this, cx| {
                        this.choose_section(SidebarPlace::Activity as usize, false, window, cx);
                    });
                }),
                cx,
            )
        });
        let sidebar_cursor = SidebarPlace::for_route(&shown.route).unwrap_or(0);
        let mut this = Self {
            state: state.clone(),
            deps,
            library_index_banner: library.read(cx).index_banner_state(cx),
            library: library.clone(),
            meeting: None,
            retry_confirmations: VecDeque::new(),
            recording_confirmation_results: VecDeque::new(),
            meeting_subscriptions: None,
            imports,
            import: None,
            import_drop: None,
            import_drag_paths: Vec::new(),
            people: None,
            review: None,
            actions: crate::views::actions::Surface::new(&state, window, cx),
            activity: crate::views::activity::Surface::new(&state, cx),
            search: crate::views::search::Surface::new(&state, window, cx),
            today: crate::views::today::Surface::new(&state, window, cx),
            live_page: cx.new(|cx| crate::views::live::LiveView::new(state.clone(), cx)),
            import_page: None,
            dictation_page: cx
                .new(|cx| crate::views::dictation::DictationView::new(state.clone(), cx)),
            settings: None,
            settings_open: false,
            last_settings_page: None,
            settings_list_focus: cx.focus_handle(),
            settings_list_scroll: gpui::ScrollHandle::new(),
            pending_leave: None,
            settings_return_focus: None,
            last_route: None,
            back: VecDeque::new(),
            forward: VecDeque::new(),
            history_target: None,
            last_meetings_place: None,
            list_selection: false,
            keep_sidebar_focus: false,
            sidebar_visible,
            sidebar_open_narrow: false,
            sidebar_narrow: Self::is_sidebar_narrow(window),
            identify_navigation: false,
            sidebar_cursor,
            sidebar_rows,
            sidebar_toggle_focus: cx.focus_handle(),
            pane_layout: PaneLayout::for_window(window),
            toolbar_focus: cx.focus_handle(),
            recording_control,
            identify_record_controls,
            sidebar_record_slot,
            sidebar_activity,
            recording_banners,
            recording_announcements,
            host: broscribe_platform_native::NativePlatform::host_platform(),
            main_menu_focus: cx.focus_handle(),
            main_menu: None,
            main_menu_bounds: Rc::default(),
            toolbar_search,
            toolbar_search_button: cx.focus_handle(),
            keywords_only_focus,
            sidebar_focus: cx.focus_handle(),
            sidebar_overlay_focus: cx.focus_handle(),
            content_focus: cx.focus_handle(),
            command_focus_gen: 0,
            last_area_focus: std::array::from_fn(|_| None),
            command_notice: None,
            tray_notice,
            tray_place,
            shown,
            day: format::local_day(),
            _day_watch: cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(DAY_CHECK).await;
                    if this.update(cx, |this, cx| this.follow_day(cx)).is_err() {
                        break;
                    }
                }
            }),
            _subscriptions: subscriptions,
        };
        let overlay_focus = this.sidebar_overlay_focus.clone();
        this._subscriptions
            .push(cx.on_focus_out(&overlay_focus, window, |this, _, _, cx| {
                if this.sidebar_open_narrow {
                    this.sidebar_open_narrow = false;
                    this.sync_sidebar_targets(cx);
                    cx.notify();
                }
            }));
        let settings_list_focus = this.settings_list_focus.clone();
        this._subscriptions.push(kit::on_keyboard_focus(
            &settings_list_focus,
            window,
            cx,
            |this: &mut Self, window, cx| {
                if this.settings_open
                    && let Some(settings) = &this.settings
                {
                    let page = settings.read(cx).current_page();
                    let scroll = this.settings_list_scroll.clone();
                    let child = sidebar::settings_sidebar_child_index(page);
                    window.on_next_frame(move |_, _| scroll.scroll_to_item(child));
                }
            },
        ));
        this.sync_sidebar_targets(cx);
        this.sync_route(window, cx);
        this
    }

    /// The mounted meeting view, if any.
    #[cfg(test)]
    pub(crate) fn meeting_view(&self) -> Option<&Entity<MeetingView>> {
        self.meeting.as_ref().map(|(_, view)| view)
    }

    /// The Actions page the shell shows.
    pub(crate) fn actions_surface(&self) -> &crate::views::actions::Surface {
        &self.actions
    }

    #[cfg(test)]
    pub(crate) fn mark_recorder_connected(&self, cx: &mut App) {
        self.recording_control
            .update(cx, |control, cx| control.mark_connected(cx));
    }

    /// The embedded Library list.
    #[cfg(test)]
    pub(crate) fn library_view(&self) -> &Entity<LibraryView> {
        &self.library
    }

    /// The review queue's view, once it was opened.
    #[cfg(test)]
    pub(crate) fn review_view(&self) -> Option<&Entity<ReviewView>> {
        self.review.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn open_import_for_test(&self) -> Option<Entity<ImportSheet>> {
        self.import_page
            .clone()
            .or_else(|| self.import.as_ref().and_then(|view| view.upgrade()))
    }

    pub(crate) fn settings_entity(&self) -> Option<Entity<crate::views::settings::SettingsView>> {
        self.settings.clone()
    }

    pub(crate) fn is_settings_open(&self) -> bool {
        self.settings_open
    }

    #[cfg(test)]
    pub(crate) fn settings_list_focus(&self) -> &gpui::FocusHandle {
        &self.settings_list_focus
    }

    #[cfg(test)]
    pub(crate) fn history_for_test(&self) -> (Vec<Route>, Vec<Route>) {
        (
            self.back.iter().map(|entry| entry.route.clone()).collect(),
            self.forward
                .iter()
                .map(|entry| entry.route.clone())
                .collect(),
        )
    }

    #[cfg(test)]
    pub(crate) fn navigate_history_for_test(
        &mut self,
        forward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.navigate_history(forward, window, cx);
    }

    #[cfg(test)]
    pub(crate) fn scroll_settings_sidebar_to(&self, page: SettingsPage) {
        self.settings_list_scroll
            .scroll_to_item(sidebar::settings_sidebar_child_index(page));
    }

    #[cfg(test)]
    pub(crate) fn host_for_test(&self) -> HostPlatform {
        self.host
    }

    #[cfg(test)]
    pub(crate) fn set_host_for_test(&mut self, host: HostPlatform, cx: &mut Context<Self>) {
        self.host = host;
        cx.notify();
    }

    fn ensure_settings(
        &mut self,
        page: Option<SettingsPage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<crate::views::settings::SettingsView> {
        if let Some(settings) = &self.settings {
            return settings.clone();
        }
        let initial = page
            .or_else(|| crate::ui_state::settings_page(cx))
            .unwrap_or(SettingsPage::General);
        let settings = cx.new(|cx| {
            crate::views::settings::SettingsView::new_embedded(
                self.state.clone(),
                self.deps.clone(),
                initial,
                window,
                cx,
            )
        });
        self._subscriptions.push(
            cx.observe_in(&settings, window, |this, settings, window, cx| {
                if this.settings_open {
                    let page = settings.read(cx).current_page();
                    this.reveal_settings_page_if_changed(page, window);
                    this.update_window_title(window, cx);
                    cx.notify();
                }
            }),
        );
        self.settings = Some(settings.clone());
        settings
    }

    fn reveal_settings_page_if_changed(&mut self, page: SettingsPage, window: &mut Window) {
        if self.last_settings_page == Some(page) {
            return;
        }
        self.last_settings_page = Some(page);
        let scroll = self.settings_list_scroll.clone();
        let child = sidebar::settings_sidebar_child_index(page);
        window.on_next_frame(move |_, _| scroll.scroll_to_item(child));
    }

    pub(crate) fn open_settings_with_follow_up(
        &mut self,
        page: Option<SettingsPage>,
        focus_content: bool,
        follow_up: crate::views::settings::SettingsPageFollowUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let already_open = self.settings_open;
        if !already_open && self.settings_return_focus.is_none() {
            self.settings_return_focus = (self.main_menu.is_none() && !self.sidebar_open_narrow)
                .then(|| window.focused(cx))
                .flatten();
        }
        self.close_main_menu(window, cx);
        self.close_sidebar_overlay(window, cx);
        let settings = self.ensure_settings(page, window, cx);
        if already_open {
            let target = page.unwrap_or_else(|| settings.read(cx).current_page());
            let changed = settings.update(cx, |view, cx| {
                view.request_page_with_follow_up(target, focus_content, follow_up, window, cx)
            });
            if !changed {
                return;
            }
        } else {
            self.enter_settings(window, cx);
            settings.update(cx, |view, cx| {
                view.on_enter_embedded(page, follow_up, focus_content, window, cx)
            });
        }
        let page = settings.read(cx).current_page();
        self.reveal_settings_page_if_changed(page, window);
        self.sync_sidebar_targets(cx);
        self.update_window_title(window, cx);
        cx.notify();
    }

    fn enter_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = true;
        self.library.update(cx, |view, cx| {
            view.set_covered_by_settings(true, window, cx)
        });
        self.state.update(cx, |state, _| {
            state.cover_meeting(window.window_handle(), true)
        });
        self.activity.suspend();
        self.sync_live_active(window, cx);
        // Settings temporarily replaces the page without changing Route.
        // Never keep a private transcription hidden behind it.
        if self
            .import_page
            .as_ref()
            .is_some_and(|page| page.read(cx).has_private_work())
        {
            self.import_page = None;
            self.settings_return_focus = None;
        }
    }

    pub(crate) fn open_settings_after_guard(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_open {
            return;
        }
        self.enter_settings(window, cx);
        if let Some(settings) = self.settings.clone() {
            let page = settings.update(cx, |view, cx| {
                let follow_up = crate::views::settings::SettingsPageFollowUp::None;
                view.on_enter_embedded(None, follow_up, false, window, cx);
                view.current_page()
            });
            self.reveal_settings_page_if_changed(page, window);
        }
        self.sync_sidebar_targets(cx);
        self.update_window_title(window, cx);
        cx.notify();
    }

    pub(crate) fn select_settings_page(
        &mut self,
        page: SettingsPage,
        focus_content: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(settings) = self.settings.clone() else {
            return false;
        };
        let switched = settings.update(cx, |view, cx| {
            view.request_page(page, focus_content, window, cx)
        });
        let has_dialog = window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
        if self.sidebar_open_narrow && ((focus_content && switched) || (!switched && has_dialog)) {
            self.close_sidebar_overlay(window, cx);
        }
        if switched {
            self.update_window_title(window, cx);
            cx.notify();
        }
        switched
    }

    pub(crate) fn clear_pending_leave(&mut self) {
        self.pending_leave = None;
    }

    pub(crate) fn leave_settings_then(
        &mut self,
        action: PendingLeaveAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.settings_open {
            self.run_pending_leave_action(action, window, cx);
            return true;
        }
        if let Some(settings) = self.settings.clone()
            && settings.update(cx, |view, cx| {
                view.has_blocking_guard_or_dialog(window, cx) || view.library_switch_blocks_leave()
            })
        {
            return false;
        }
        self.pending_leave = Some(action);
        self.leave_settings(window, cx)
    }

    pub(crate) fn leave_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.settings_open {
            return true;
        }
        let ready = if let Some(settings) = self.settings.clone() {
            settings.update(cx, |view, cx| {
                view.prepare_to_leave(window, cx, settings_window::finish_leave_settings)
            })
        } else {
            true
        };
        if ready {
            self.complete_leave_settings(window, cx);
        }
        ready
    }

    pub(crate) fn complete_leave_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.settings_open {
            return;
        }
        if let Some(settings) = &self.settings {
            settings.update(cx, |view, cx| view.on_leave_embedded(window, cx));
        }
        self.settings_open = false;
        self.state.update(cx, |state, _| {
            state.cover_meeting(window.window_handle(), false)
        });
        let route = self.state.read(cx).route().clone();
        self.activity.sync(&route, window, cx);
        self.sync_live_active(window, cx);
        if self.import_page.is_none() && self.state.read(cx).route() == &Route::Import {
            let page = cx.new(|cx| ImportSheet::page(self.state.clone(), window, cx));
            self.settings_return_focus = Some(page.focus_handle(cx));
            self.import_page = Some(page);
        }
        self.last_settings_page = None;
        self.sidebar_open_narrow = false;
        let pending = self.pending_leave.take();
        let prior_focus = self.settings_return_focus.take();
        self.sync_sidebar_targets(cx);
        self.update_window_title(window, cx);
        cx.notify();
        if let Some(action) = pending {
            // The destination first: a Meetings list it replaces is not shown.
            self.run_pending_leave_action(action, window, cx);
            self.uncover_library(window, cx);
            return;
        }
        self.uncover_library(window, cx);
        if let Some(focus) = prior_focus {
            focus.focus(window, cx);
            Self::restore_missing_focus(window, cx);
        } else {
            self.focus_on_open(window, cx);
        }
    }

    fn uncover_library(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.library.update(cx, |view, cx| {
            view.set_covered_by_settings(false, window, cx)
        });
    }

    fn restore_missing_focus(window: &mut Window, cx: &mut Context<Self>) {
        let shell = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = shell.update(cx, |this, cx| {
                let has_dialog =
                    window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
                if !this.settings_open && !has_dialog && window.focused(cx).is_none() {
                    this.focus_on_open(window, cx);
                }
            });
        });
    }

    fn run_pending_leave_action(
        &mut self,
        action: PendingLeaveAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PendingLeaveAction::Section {
                index,
                arrow,
                focus_place,
            } => {
                self.choose_section(index, arrow, window, cx);
                if let Some(place) = focus_place {
                    self.sync_route(window, cx);
                    self.schedule_command_place_focus(place, window, cx);
                }
            }
            PendingLeaveAction::ReviewNotes(id) => {
                self.state.update(cx, |state, _| state.review_notes(&id));
                self.go(Route::meeting(id.clone()), cx);
                self.sync_sidebar_targets(cx);
                self.sync_route(window, cx);
                if let Some((shown, meeting)) = &self.meeting
                    && *shown == id
                {
                    meeting.update(cx, |view, cx| view.focus_notes(window, cx));
                }
            }
            PendingLeaveAction::Route(route) => {
                self.go(route, cx);
                self.uncover_library(window, cx);
                self.sync_sidebar_targets(cx);
                self.sync_route(window, cx);
                self.focus_on_open(window, cx);
            }
            PendingLeaveAction::Search => self.focus_toolbar_search(window, cx),
            PendingLeaveAction::Import { folder } => {
                if let Some(page) = &self.import_page {
                    page.update(cx, |form, cx| form.pick_command(folder, window, cx));
                    return;
                }
                self.library.update(cx, |library, cx| {
                    if folder {
                        library.choose_folder(cx);
                    } else {
                        library.choose_recordings(cx);
                    }
                });
            }
        }
    }

    fn schedule_command_place_focus(
        &mut self,
        place: SidebarPlace,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.command_focus_gen = self.command_focus_gen.wrapping_add(1);
        let focus_gen = self.command_focus_gen;
        let view = cx.weak_entity();
        window.on_next_frame(move |window, cx| {
            let _ = view.update(cx, |this, cx| {
                let dialog_open =
                    window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
                if this.settings_open
                    || this.command_focus_gen != focus_gen
                    || SidebarPlace::for_route(this.state.read(cx).route()) != Some(place as usize)
                    || dialog_open
                {
                    return;
                }
                match place {
                    SidebarPlace::Meetings => this.focus_on_open(window, cx),
                    SidebarPlace::Review => {
                        if let Some(review) = &this.review {
                            review.focus_handle(cx).focus(window, cx);
                        }
                    }
                    SidebarPlace::People => {
                        if let Some(people) = &this.people {
                            people.focus_handle(cx).focus(window, cx);
                        }
                    }
                    SidebarPlace::Today | SidebarPlace::Actions => {
                        this.content_focus.focus(window, cx);
                    }
                    _ => {}
                }
            });
        });
    }

    pub(crate) fn should_close_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(settings) = self.settings.clone() else {
            return true;
        };
        let app_dialog_open = !self.settings_open
            && window.root::<Root>().flatten().is_some()
            && window.has_active_dialog(cx);
        if app_dialog_open {
            return false;
        }
        let ready = settings.update(cx, |view, cx| {
            view.should_close(window, cx, windows::close_window_checked)
        });
        if !ready {
            self.open_settings_after_guard(window, cx);
        }
        ready
    }

    fn sync_import_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.imports.read(cx).has_dialog_request() || window.root::<Root>().flatten().is_none()
        {
            return;
        }
        let paths = self
            .imports
            .update(cx, |runs, _| runs.take_dialog_request());
        if let Some(form) = self.import.as_ref().and_then(|form| form.upgrade())
            && window.has_active_dialog(cx)
        {
            form.update(cx, |form, cx| form.append_paths(paths, window, cx));
        } else if let Some(page) = &self.import_page
            && !self.settings_open
            && !window.has_active_dialog(cx)
        {
            page.update(cx, |form, cx| form.append_paths(paths, window, cx));
        } else if !window.has_active_dialog(cx) {
            let state = self.state.clone();
            let form = cx.new(|cx| ImportSheet::new(state, paths, window, cx));
            let first = std::cell::Cell::new(true);
            self.import = Some(form.downgrade());
            window.open_dialog(cx, move |dialog, window, cx| {
                // BroScribe's dialogs stand on the popover ground, not the desk.
                let dialog = dialog.bg(cx.theme().popover);
                if first.replace(false) {
                    let focus = form.read(cx).initial_focus(cx);
                    focus.focus(window, cx);
                }
                let title = form.read(cx).heading(cx);
                // The design's Import dialog is 36 rem wide, so its text
                // has room at every size (the window caps it).
                dialog
                    .width(window.rem_size() * 36.)
                    .entrance(gpui::component::dialog::DialogEntrance::None)
                    .overlay_closable(false)
                    .close_button(false)
                    .title(crate::ui::kit::described_dialog_heading(
                        crate::ui::title("import-dialog-title", title.clone()),
                        title,
                        None,
                    ))
                    .scroll_body(
                        "import-dialog-body",
                        div()
                            .h(window.viewport_size().height * 0.7)
                            .child(form.clone()),
                    )
            });
        }
    }

    fn update_import_drag(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        if self.import_drag_paths != paths || self.import_drop.is_none() {
            self.import_drag_paths = paths.to_vec();
            self.set_import_drop(Some(accepts_drop(paths)), cx);
        }
    }

    fn set_import_drop(&mut self, target: Option<bool>, cx: &mut Context<Self>) {
        if target.is_none() {
            self.import_drag_paths.clear();
        }
        if self.import_drop != target {
            self.import_drop = target;
            cx.notify();
        }
    }

    /// Creates the view for the current route and drops route-scoped views.
    /// Whether the Live view is what the window shows (its route, not
    /// covered by Settings).
    fn live_presented(&self, cx: &App) -> bool {
        !self.settings_open && self.state.read(cx).route() == &Route::Live
    }

    /// The Live view ticks and reads the calendar only while it is shown.
    fn sync_live_active(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.live_presented(cx);
        self.live_page
            .update(cx, |live, cx| live.set_active(active, window, cx));
    }

    /// Closing the window with Live drafts asks first, as Recording
    /// controls does.
    pub(crate) fn should_close_live(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.live_page
            .update(cx, |live, cx| live.should_close(window, cx))
    }

    /// The one check for a window left open past midnight or taken to another
    /// time zone: "Today" and "Yesterday", the date filters and the toolbar's
    /// date move on together.
    fn follow_day(&mut self, cx: &mut Context<Self>) {
        let today = format::local_day();
        if std::mem::replace(&mut self.day, today) == today {
            return;
        }
        self.library.update(cx, |view, cx| view.follow_day(cx));
        self.actions.follow_day(cx);
        self.today.follow_day(cx);
        cx.notify();
    }

    fn sync_route(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let route = self.state.read(cx).route().clone();
        if self.last_route.as_ref() == Some(&route) {
            return;
        }
        self.identify_navigation = false;
        let previous = self.last_route.clone();
        if self.settings_open
            && let Some(prev) = previous.clone()
        {
            if !self.leave_settings_then(PendingLeaveAction::Route(route.clone()), window, cx) {
                self.state.update(cx, |state, cx| state.navigate(prev, cx));
            }
            return;
        }
        let target = self
            .history_target
            .take()
            .filter(|entry| entry.route == route);
        let traversing = target.is_some();
        let selecting = std::mem::take(&mut self.list_selection);
        let keep_sidebar_focus = std::mem::take(&mut self.keep_sidebar_focus);
        if let Some(previous) = &previous {
            let entry = self.history_entry(previous, cx);
            if *previous == Route::Meetings {
                self.last_meetings_place = entry.list.clone();
            }
            if !traversing {
                // A linked profile can already have returned to the list
                // before the shell observes the route change.
                if entry.route != route {
                    remember_visit(&mut self.back, previous, entry);
                    self.forward.clear();
                } else if self.back.back().is_some_and(|last| last.route == route) {
                    // The profile's Back button returned to this list. Keep
                    // subsequent destinations just as the window's Back does.
                    self.back.pop_back();
                }
            }
        }
        if self.last_meetings_place.is_none() && matches!(route, Route::LibraryPerson { .. }) {
            self.last_meetings_place = Some(self.library.read(cx).place(cx));
        }
        let restore = target.and_then(|entry| entry.list).or_else(|| {
            if route == Route::Meetings {
                self.last_meetings_place.clone()
            } else {
                None
            }
        });
        let restored = restore.is_some();
        if let Some(place) = restore {
            self.library
                .update(cx, |view, cx| view.restore_place(place, window, cx));
        }
        if let Some(index) = SidebarPlace::for_route(&route) {
            self.sidebar_cursor = index;
        }
        self.sync_sidebar_targets(cx);
        self.last_route = Some(route.clone());
        let query = match &route {
            Route::Search { query } => query.as_str(),
            _ => "",
        };
        if self.toolbar_search.read(cx).value().as_ref() != query {
            self.toolbar_search
                .update(cx, |input, cx| input.set_value(query, window, cx));
        }
        let state = self.state.clone();
        if !matches!(&route, Route::Meeting { id } if self.meeting.as_ref().is_some_and(|(m, _)| m == id))
        {
            self.meeting = None;
            self.meeting_subscriptions = None;
        }
        if route.selected_meeting().is_none() {
            self.update_window_title(window, cx);
        }
        self.actions.sync(&route, keep_sidebar_focus, window, cx);
        if matches!(route, Route::Dictation)
            && let Some(controller) = self.state.read(cx).dictation().cloned()
        {
            controller.update(cx, |ctl, cx| ctl.refresh_permissions(cx));
        }
        if !self.settings_open {
            self.activity.sync(&route, window, cx);
        }
        self.search.sync(&route, window, cx);
        self.today.sync(&route, window, cx);
        self.sync_live_active(window, cx);
        // Temporary transcripts belong to one visit. History stores the
        // route, never the draft, result, or a reference to its directory.
        self.import_page = (route == Route::Import).then(|| {
            let page = cx.new(|cx| ImportSheet::page(state.clone(), window, cx));
            if !keep_sidebar_focus && !self.settings_open {
                page.focus_handle(cx).focus(window, cx);
            }
            page
        });
        match route {
            Route::Meeting { id } => {
                if !selecting && !keep_sidebar_focus && previous.is_some() && !self.settings_open {
                    self.focus_detail_next_frame(window, cx);
                }
                if self.meeting.is_none() {
                    let view =
                        cx.new(|cx| MeetingView::new(state, id.clone(), window, cx).embedded());
                    if !self.settings_open {
                        window.set_window_title(&windows::title_for(
                            self.host,
                            &view.read(cx).window_title(cx),
                        ));
                    }
                    self.meeting_subscriptions = Some([
                        cx.observe_in(&view, window, |this, _, window, cx| {
                            this.update_window_title(window, cx);
                            this.publish_menu(window, cx);
                            if !this.retry_confirmations.is_empty() {
                                cx.notify();
                            }
                        }),
                        cx.subscribe_in(&view, window, |this, _, result, _, cx| {
                            // A confirmation for this same meeting can clear
                            // its inline recording result before the next opens.
                            if !this.retry_confirmations.is_empty() {
                                this.recording_confirmation_results
                                    .push_back(result.clone());
                                cx.notify();
                            }
                        }),
                    ]);
                    self.meeting = Some((id, view));
                }
            }
            Route::People { person } => {
                if self.people.is_none() {
                    let deps = self.deps.clone();
                    let people = cx.new(|cx| PeopleView::new(state, window, cx).embedded(deps));
                    crate::views::people::track_open_editor(&people, window, cx);
                    self._subscriptions.push(cx.subscribe_in(
                        &people,
                        window,
                        |this, _, _: &crate::views::people::OpenedFromList, window, cx| {
                            if !this.forward.is_empty() {
                                this.forward.clear();
                                this.publish_menu(window, cx);
                                cx.notify();
                            }
                        },
                    ));
                    let mut pane = None;
                    self._subscriptions.push(cx.observe_in(
                        &people,
                        window,
                        move |this, _, window, cx| {
                            this.publish_menu(window, cx);
                            let next = this.people_history_target(cx);
                            if next != pane {
                                pane = next;
                                cx.notify();
                            }
                        },
                    ));
                    self.people = Some(people);
                }
                if let (Some(id), Some(people)) = (person, &self.people) {
                    people.update(cx, |view, cx| {
                        view.request_selection(id, true, window, cx);
                    });
                } else if let Some(people) = &self.people {
                    let from_profile = matches!(previous, Some(Route::People { person: Some(_) }));
                    let restored = (traversing || from_profile)
                        && people.update(cx, |view, cx| view.restore_history_list(window, cx));
                    if !restored && !keep_sidebar_focus && previous.is_some() {
                        people.focus_handle(cx).focus(window, cx);
                    }
                }
            }
            Route::Review | Route::Identify { .. } => {
                let review = match &self.review {
                    Some(review) => review.clone(),
                    None => {
                        let review = cx.new(|cx| ReviewView::new(state, window, cx).embedded());
                        self._subscriptions.push(cx.observe_in(
                            &review,
                            window,
                            |this, _, window, cx| this.publish_menu(window, cx),
                        ));
                        self.review = Some(review.clone());
                        review
                    }
                };
                // Resolve the tab before picking the focus target, even when
                // this observer runs before the existing Review view.
                review.update(cx, |view, cx| view.apply_requested_tab(cx));
                if !keep_sidebar_focus && previous.is_some() {
                    review.focus_handle(cx).focus(window, cx);
                }
            }
            Route::LibraryPerson { person } => {
                self.library
                    .update(cx, |view, cx| view.on_enter_route(window, cx));
                // Returning from a meeting keeps the live list and its scroll.
                if !restored {
                    self.library.update(cx, |view, cx| {
                        view.show_person_meetings(&person, window, cx);
                    });
                }
                if !keep_sidebar_focus {
                    self.library.read(cx).list_focus(cx).focus(window, cx);
                }
            }
            Route::Meetings => {
                self.library
                    .update(cx, |view, cx| view.on_enter_route(window, cx));
                if !keep_sidebar_focus && previous.is_some() {
                    self.library.read(cx).list_focus(cx).focus(window, cx);
                }
            }
            Route::Today
            | Route::Search { .. }
            | Route::Actions
            | Route::Activity
            | Route::Live
            | Route::Import
            | Route::Dictation => {}
        }
    }

    fn focus_detail_next_frame(&self, window: &mut Window, cx: &mut Context<Self>) {
        let shell = cx.weak_entity();
        window.defer(cx, move |window, cx| {
            let _ = shell.update(cx, |this, cx| {
                let has_dialog =
                    window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
                if this.settings_open || has_dialog {
                    return;
                }
                if let Some((_, meeting)) = &this.meeting {
                    let focus = meeting.read(cx).detail_focus().clone();
                    focus.focus(window, cx);
                }
            });
        });
    }

    fn focus_on_open(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open {
            if let Some(settings) = &self.settings
                && !settings.read(cx).has_pending_focus_target()
            {
                settings.update(cx, |view, cx| view.focus_first_control(window, cx));
            }
            return;
        }
        match self.shown.route {
            Route::Meetings | Route::LibraryPerson { .. } => {
                if self.library.read(cx).has_meetings()
                    || self.state.read(cx).search().loading().is_some()
                {
                    self.library
                        .update(cx, |view, cx| view.focus_list(window, cx));
                } else if self.show_sidebar(self.sidebar_narrow) {
                    self.sidebar_rows[self.sidebar_cursor].focus(window, cx);
                } else {
                    self.sidebar_toggle_focus.focus(window, cx);
                }
            }
            Route::Search { .. } => self.search.focus_handle(cx).focus(window, cx),
            Route::Meeting { .. } => self.focus_detail_next_frame(window, cx),
            Route::Review
            | Route::Identify { .. }
            | Route::People { .. }
            | Route::Today
            | Route::Actions
            | Route::Activity
            | Route::Live
            | Route::Import
            | Route::Dictation => {
                self.focus_next_area(false, window, cx);
            }
        }
    }

    fn is_sidebar_narrow(window: &Window) -> bool {
        window.viewport_size().width / window.rem_size() < SIDEBAR_FULL_BREAKPOINT
    }

    fn resolved_sidebar_mode(&self) -> (SidebarMode, bool) {
        SidebarMode::resolve(
            if self.sidebar_narrow {
                0.0
            } else {
                SIDEBAR_FULL_BREAKPOINT
            },
            self.sidebar_visible,
            self.sidebar_open_narrow,
            self.shows_navigation(),
        )
    }

    fn sync_sidebar_targets(&mut self, cx: &mut Context<Self>) {
        let (mode, overlay) = self.resolved_sidebar_mode();
        let hosts_inline = !self.settings_open && sidebar_hosts_inline(mode, overlay);
        let slot_style = match mode {
            SidebarMode::Full => record_control::SidebarSlotStyle::Full,
            SidebarMode::Rail => record_control::SidebarSlotStyle::Rail,
            SidebarMode::Hidden => record_control::SidebarSlotStyle::CompactToolbar,
        };
        let rail = mode == SidebarMode::Rail;
        let placement = if hosts_inline {
            record_control::CardPlacement::SidebarInline
        } else {
            record_control::CardPlacement::AppBanners
        };
        self.recording_control.update(cx, |control, cx| {
            control.set_card_placement(placement, cx);
            control.set_slot_style(slot_style, cx);
        });
        let activity_tab_stop = self.sidebar_cursor == SidebarPlace::Activity as usize;
        self.sidebar_activity.update(cx, |activity, cx| {
            activity.set_display(activity_tab_stop, rail, cx);
        });
    }

    fn sync_pane_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let layout = PaneLayout::for_window(window);
        let sidebar_narrow = Self::is_sidebar_narrow(window);
        if self.pane_layout != layout || self.sidebar_narrow != sidebar_narrow {
            let closing_overlay = self.sidebar_open_narrow && !sidebar_narrow;
            let sidebar_focused = self.sidebar_focus.contains_focused(window, cx);
            self.pane_layout = layout;
            self.sidebar_narrow = sidebar_narrow;
            if closing_overlay || !sidebar_narrow {
                self.sidebar_open_narrow = false;
                if sidebar_focused && closing_overlay && !self.sidebar_visible {
                    self.sidebar_toggle_focus.focus(window, cx);
                }
            }
            cx.notify();
        }
        self.sync_sidebar_targets(cx);
    }

    fn go(&mut self, route: Route, cx: &mut Context<Self>) {
        let review_tab = self
            .history_target
            .as_ref()
            .and_then(|entry| entry.review_tab);
        self.state.update(cx, |state, cx| match route {
            Route::Review => state.open_review_tab(review_tab.unwrap_or_default(), cx),
            Route::People {
                person: Some(person),
            } => state.open_person(person, cx),
            route => state.navigate(route, cx),
        });
    }

    fn clear_toolbar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.state.read(cx).route(), Route::Search { .. }) {
            self.go(Route::Meetings, cx);
            self.sync_route(window, cx);
        } else {
            self.toolbar_search
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        self.focus_toolbar_search(window, cx);
    }

    fn toolbar_search_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.key != "escape" || event.keystroke.modifiers.modified() {
            return;
        }
        let (mode, overlay) = self.resolved_sidebar_mode();
        if !self.toolbar_search.read(cx).value().is_empty()
            || matches!(self.state.read(cx).route(), Route::Search { .. })
        {
            self.clear_toolbar_search(window, cx);
        } else if self.compact_toolbar_search(window, mode, overlay) {
            self.toolbar_search_button.focus(window, cx);
        } else if is_meeting_list(self.state.read(cx).route()) {
            self.library.read(cx).list_focus(cx).focus(window, cx);
        } else {
            self.content_focus.focus(window, cx);
        }
        cx.stop_propagation();
        window.prevent_default();
    }

    fn prune_stale_retry_confirmations(&mut self, cx: &App) {
        let state = self.state.read(cx);
        self.retry_confirmations
            .retain(|(_, _, scope)| scope.is_live(state));
    }

    fn focus_toolbar_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.command_focus_gen = self.command_focus_gen.wrapping_add(1);
        if self.sidebar_open_narrow {
            self.sidebar_open_narrow = false;
            self.sync_sidebar_targets(cx);
        }
        let search = self.toolbar_search.clone();
        let focus = move |window: &mut Window, cx: &mut App| {
            search.update(cx, |input, cx| {
                input.focus_handle(cx).focus(window, cx);
                input.select_all(window, cx);
            });
        };
        if self.shows_navigation() {
            focus(window, cx);
        } else {
            self.identify_navigation = true;
            window.on_next_frame(focus);
        }
        cx.notify();
    }

    fn window_title_text(&self, cx: &App) -> String {
        let locale = i18n::locale(cx);
        if self.settings_open {
            let page = self
                .settings
                .as_ref()
                .map_or(SettingsPage::General, |settings| {
                    settings.read(cx).current_page()
                });
            return windows::title_for(self.host, page.title_in(locale));
        }
        let route = self.last_route.as_ref().unwrap_or(&self.shown.route);
        let location = match &self.meeting {
            Some((_, view)) => view.read(cx).window_title(cx),
            None => history_destination_in(route, locale).to_owned(),
        };
        windows::title_for(self.host, &location)
    }

    fn update_window_title(&self, window: &mut Window, cx: &App) {
        sync_window_title(window, &self.window_title_text(cx));
    }

    fn history_destination(&self, forward: bool, cx: &App) -> Option<&'static str> {
        let locale = i18n::locale(cx);
        if self.people_history_target(cx) == Some(!forward) {
            return Some(i18n::t_in(locale, Key::NavPeople));
        }
        let routes = if forward { &self.forward } else { &self.back };
        routes
            .back()
            .map(|entry| history_destination_in(&entry.route, locale))
            .or_else(|| {
                if forward {
                    return None;
                }
                match self.shown.route {
                    Route::Meeting { .. } => Some(i18n::t_in(locale, Key::NavMeetings)),
                    Route::Identify { .. } => Some(i18n::t_in(locale, Key::NavReview)),
                    _ => None,
                }
            })
    }

    fn menu_state(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> crate::menu::MainMenuState {
        let dialog = window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
        if self.settings_open {
            return crate::menu::MainMenuState {
                sidebar: self.shows_navigation() && self.show_sidebar(self.sidebar_narrow),
                fullscreen: window.is_fullscreen(),
                target: Some(self.menu_target(window, cx)),
                dialog,
                ..Default::default()
            };
        }
        let view = self.meeting.as_ref().map(|(_, meeting)| meeting.read(cx));
        let dialog = dialog || view.is_some_and(MeetingView::dialog_open);
        let meeting = view.and_then(|view| view.menu_state_for_focus(window, cx));
        crate::menu::MainMenuState {
            back: self.history_destination(false, cx).is_some(),
            forward: self.history_destination(true, cx).is_some(),
            sidebar: self.shows_navigation() && self.show_sidebar(self.sidebar_narrow),
            fullscreen: window.is_fullscreen(),
            meeting,
            target: Some(self.menu_target(window, cx)),
            review_undo: self.shown.route.is_review()
                && self
                    .review
                    .as_ref()
                    .is_some_and(|view| view.read(cx).can_undo_for_focus(window, cx)),
            people_undo: self
                .people
                .as_ref()
                .filter(|_| matches!(self.shown.route, Route::People { .. }))
                .and_then(|people| people.read(cx).undo_for_focus(window, cx)),
            actions_undo: self.actions.undo_generation(cx),
            find: meeting.is_some()
                || matches!(
                    self.shown.route,
                    Route::Meetings
                        | Route::LibraryPerson { .. }
                        | Route::Search { .. }
                        | Route::People { .. }
                        | Route::Actions
                ),
            matches: meeting.is_some_and(|meeting| meeting.find_matches),
            dialog,
            ..Default::default()
        }
    }

    pub(crate) fn menu_target(&self, window: &Window, cx: &App) -> crate::menu::MainMenuTarget {
        let state = self.state.read(cx);
        let view = self.meeting.as_ref().map(|(_, view)| view.read(cx));
        crate::menu::MainMenuTarget {
            view: crate::menu::ViewMenuTarget {
                window: window.window_handle().window_id(),
                library: state.library().root().to_path_buf(),
                route: state.route().clone(),
            },
            recording: view.and_then(|view| view.data()?.meeting.recording.clone()),
            person: self
                .people
                .as_ref()
                .and_then(|people| people.read(cx).selected_person().cloned()),
        }
    }

    pub(crate) fn menu_transcript_line<'a>(
        &self,
        window: &Window,
        cx: &'a App,
    ) -> Option<(usize, &'a broscribe_core::transcript::TranscriptLine)> {
        let view = self.meeting.as_ref()?.1.read(cx);
        let index = view.focused_transcript_row(window)?;
        Some((index, view.data()?.lines.get(index)?))
    }

    pub(crate) fn apply_menu_history(
        view: &Entity<Self>,
        redo: bool,
        id: u64,
        window: &Window,
        cx: &mut App,
    ) -> bool {
        view.read(cx)
            .meeting
            .as_ref()
            .map(|(_, view)| view.clone())
            .is_some_and(|meeting| {
                meeting.update(cx, |view, cx| view.apply_menu_history(redo, id, window, cx))
            })
    }

    pub(crate) fn apply_menu_retention(
        view: &Entity<Self>,
        keep: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let meeting = view.read(cx).meeting.as_ref().map(|(_, view)| view.clone());
        if let Some(meeting) = meeting {
            meeting.update(cx, |view, cx| {
                view.set_recording_keep_choice(keep, window, cx)
            });
        }
    }

    pub(crate) fn apply_menu_playback(
        view: &Entity<Self>,
        pause: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let meeting = view.read(cx).meeting.as_ref().map(|(_, view)| view.clone());
        if let Some(meeting) = meeting {
            meeting.update(cx, |view, cx| view.apply_menu_playback(pause, window, cx));
        }
    }

    pub(crate) fn menu_dispatch_focus(&self, window: &Window, cx: &App) -> gpui::FocusHandle {
        window
            .focused(cx)
            .unwrap_or_else(|| self.content_focus.clone())
    }

    pub(crate) fn publish_menu(&self, window: &mut Window, cx: &mut Context<Self>) {
        let menu = self.menu_state(window, cx);
        crate::menu::publish_main_menu(window.window_handle().window_id(), menu, cx);
    }

    fn meeting_command<A: gpui::Action>(
        cx: &Context<Self>,
        run: impl Fn(&mut MeetingView, &mut Window, &mut Context<MeetingView>) + 'static,
    ) -> impl Fn(&A, &mut Window, &mut App) + 'static {
        cx.listener(move |this, _: &A, window, cx| {
            if !this.settings_open
                && let Some((_, meeting)) = &this.meeting
                && meeting.read(cx).on_current_meeting(cx)
                && !(window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx))
            {
                meeting.update(cx, |view, cx| run(view, window, cx));
                cx.stop_propagation();
            }
        })
    }

    fn people_history_target(&self, cx: &App) -> Option<bool> {
        matches!(self.shown.route, Route::People { person: None })
            .then_some(self.people.as_ref())
            .flatten()
            .and_then(|people| {
                let people = people.read(cx);
                people
                    .can_switch_single_pane()
                    .then(|| people.detail_is_visible())
            })
    }

    fn navigate_history(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let people_pane = self.people_history_target(cx);
        if people_pane == Some(!forward)
            && let Some(people) = &self.people
        {
            people.update(cx, |people, cx| {
                people.show_single_detail(forward, window, cx)
            });
            cx.notify();
            return;
        }
        let current = self.history_entry(&self.shown.route, cx);
        let library = self.state.read(cx).library();
        // One scan serves every entry. Without one, no meeting counts as deleted.
        let lookup = std::cell::LazyCell::new(|| library.meeting_lookup_tolerant().ok());
        let (source, destination) = if forward {
            (&mut self.forward, &mut self.back)
        } else {
            (&mut self.back, &mut self.forward)
        };
        while let Some(entry) = source.pop_back() {
            if entry.route == current.route
                || entry.route.selected_meeting().is_some_and(|id| {
                    lookup
                        .as_ref()
                        .is_some_and(|lookup| matches!(lookup.exists(id), Ok(false)))
                })
            {
                continue;
            }
            if forward {
                remember_visit(destination, &self.shown.route, current);
            } else {
                // Back past the list keeps its local Forward entry behind it.
                if people_pane == Some(false)
                    && let Some(id) = self
                        .people
                        .as_ref()
                        .and_then(|view| view.read(cx).selected_person())
                {
                    push_history(destination, HistoryEntry::people(Some(id.clone())));
                }
                push_history(destination, current);
            }
            let route = entry.route.clone();
            self.history_target = Some(entry);
            self.go(route, cx);
            return;
        }
        if !forward {
            let fallback = match current.route {
                Route::Meeting { .. } => Some(Route::Meetings),
                Route::Identify { .. } => Some(Route::Review),
                _ => None,
            };
            if let Some(route) = fallback {
                push_history(destination, current);
                self.history_target = Some(HistoryEntry {
                    route: route.clone(),
                    review_tab: None,
                    list: None,
                });
                self.go(route, cx);
            }
        }
        cx.notify();
    }

    fn history_entry(&self, route: &Route, cx: &App) -> HistoryEntry {
        if matches!(route, Route::People { .. }) {
            let person = self
                .people
                .as_ref()
                .filter(|people| people.read(cx).detail_is_visible())
                .and_then(|people| people.read(cx).selected_person().cloned());
            return HistoryEntry::people(person);
        }
        let list = is_meeting_list(route).then(|| self.library.read(cx).place(cx));
        let review_tab = if *route == Route::Review {
            self.review.as_ref().map(|view| view.read(cx).active_tab())
        } else {
            None
        };
        HistoryEntry {
            route: route.clone(),
            list,
            review_tab,
        }
    }

    fn show_sidebar(&self, narrow: bool) -> bool {
        if narrow {
            self.sidebar_open_narrow
        } else {
            self.sidebar_visible
        }
    }

    fn shows_navigation(&self) -> bool {
        self.settings_open
            || !matches!(self.shown.route, Route::Identify { .. })
            || self.identify_navigation
    }

    fn toggle_sidebar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sync_pane_layout(window, cx);
        let narrow = self.sidebar_narrow;
        let visible = !self.show_sidebar(narrow);
        if narrow {
            self.sidebar_open_narrow = visible;
            if visible {
                let focus = if self.settings_open {
                    self.settings_list_focus.clone()
                } else {
                    self.sidebar_rows[self.sidebar_cursor].clone()
                };
                window.on_next_frame(move |window, cx| focus.focus(window, cx));
            }
        } else {
            self.sidebar_visible = visible;
            crate::ui_state::remember_sidebar(visible, cx);
        }
        if !visible
            && (self.sidebar_focus.contains_focused(window, cx)
                || (self.settings_open && self.settings_list_focus.contains_focused(window, cx)))
        {
            self.sidebar_toggle_focus.focus(window, cx);
        }
        self.sync_sidebar_targets(cx);
        cx.notify();
    }

    fn choose_section(
        &mut self,
        index: usize,
        arrow: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_open {
            self.leave_settings_then(
                PendingLeaveAction::Section {
                    index,
                    arrow,
                    focus_place: None,
                },
                window,
                cx,
            );
            return;
        }
        let route = SidebarPlace::ALL[index].route();
        self.sidebar_cursor = index;
        let closing = self.sidebar_open_narrow && !arrow;
        if closing {
            self.toggle_sidebar(window, cx);
            self.sidebar_toggle_focus.focus(window, cx);
        } else if arrow {
            self.sidebar_rows[index].focus(window, cx);
        }
        if self.state.read(cx).route() != &route {
            self.keep_sidebar_focus = arrow || closing;
            self.go(route, cx);
        }
        self.sync_sidebar_targets(cx);
        cx.notify();
    }

    fn sidebar_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(current) = self
            .sidebar_rows
            .iter()
            .position(|row| row.is_focused(window))
        else {
            return;
        };
        if event.keystroke.modifiers.modified() {
            return;
        }
        let count = SidebarPlace::ALL.len();
        let (index, arrow) = match event.keystroke.key.as_str() {
            "up" => ((current + count - 1) % count, true),
            "down" => ((current + 1) % count, true),
            "home" => (0, true),
            "end" => (count - 1, true),
            "enter" | "space" => (current, false),
            _ => return,
        };
        self.choose_section(index, arrow, window, cx);
        cx.stop_propagation();
        window.prevent_default();
        cx.notify();
    }

    fn focus_next_area(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let was_sidebar = self.sidebar_focus.contains_focused(window, cx);
        let closed_overlay = if self.sidebar_open_narrow {
            self.sidebar_open_narrow = false;
            self.sync_sidebar_targets(cx);
            cx.notify();
            true
        } else {
            false
        };
        let (mode, _) = self.resolved_sidebar_mode();
        let mut areas = Vec::new();
        let toolbar_has_controls = self.shows_navigation()
            || !crate::menu::has_global_menu_bar(self.host)
            || self.recording_control.read(cx).has_identify_controls();
        if toolbar_has_controls {
            areas.push((
                0,
                self.toolbar_focus.clone(),
                (self.shows_navigation() && mode == SidebarMode::Hidden)
                    .then(|| self.sidebar_toggle_focus.clone()),
            ));
        }
        if self.shows_navigation() && mode != SidebarMode::Hidden {
            if self.settings_open {
                areas.push((
                    1,
                    self.sidebar_focus.clone(),
                    Some(self.settings_list_focus.clone()),
                ));
            } else {
                areas.push((
                    1,
                    self.sidebar_focus.clone(),
                    Some(self.sidebar_rows[self.sidebar_cursor].clone()),
                ));
            }
        }
        if self.settings_open {
            if let Some(settings) = &self.settings {
                areas.push((
                    2,
                    self.content_focus.clone(),
                    Some(settings.read(cx).pane_focus().clone()),
                ));
            }
        } else {
            match self.shown.route {
                Route::Meetings | Route::LibraryPerson { .. } => {
                    let library = self.library.read(cx);
                    areas.push((
                        2,
                        self.content_focus.clone(),
                        library.has_meetings().then(|| library.focus_handle(cx)),
                    ));
                }
                Route::Search { .. } => {
                    areas.push((
                        2,
                        self.content_focus.clone(),
                        Some(self.search.focus_handle(cx)),
                    ));
                }
                Route::Meeting { .. } => {
                    if let Some((_, meeting)) = &self.meeting {
                        areas.push((
                            3,
                            self.content_focus.clone(),
                            Some(meeting.read(cx).detail_focus().clone()),
                        ));
                    }
                }
                Route::People { .. } => {
                    if let Some(people) = &self.people {
                        let people = people.read(cx);
                        if people.list_is_visible() {
                            areas.push((2, people.focus_handle(cx), None));
                        }
                        if people.detail_is_visible() {
                            areas.push((3, people.detail_focus().clone(), None));
                        }
                    }
                }
                Route::Review | Route::Identify { .. } => {
                    if let Some(review) = &self.review {
                        areas.push((2, self.content_focus.clone(), Some(review.focus_handle(cx))));
                    }
                }
                Route::Activity => {
                    areas.push((
                        2,
                        self.content_focus.clone(),
                        Some(self.activity.page_focus(cx)),
                    ));
                }
                Route::Live => {
                    areas.push((
                        2,
                        self.content_focus.clone(),
                        Some(self.live_page.focus_handle(cx)),
                    ));
                }
                Route::Import => {
                    areas.push((
                        2,
                        self.content_focus.clone(),
                        self.import_page.as_ref().map(|page| page.focus_handle(cx)),
                    ));
                }
                Route::Dictation => {
                    areas.push((
                        2,
                        self.content_focus.clone(),
                        Some(self.dictation_page.focus_handle(cx)),
                    ));
                }
                Route::Today | Route::Actions => {
                    areas.push((2, self.content_focus.clone(), None));
                }
            }
        }
        if areas.is_empty() {
            return;
        }
        let next = if closed_overlay && was_sidebar {
            if backwards {
                0
            } else {
                areas
                    .iter()
                    .position(|(area, _, _)| *area >= 2)
                    .unwrap_or(0)
            }
        } else {
            let current = areas
                .iter()
                .position(|(_, focus, _)| focus.contains_focused(window, cx));
            if let Some(index) = current {
                self.last_area_focus[areas[index].0] =
                    window.focused(cx).map(|focus| focus.downgrade());
            }
            match (current, backwards) {
                (Some(index), false) => (index + 1) % areas.len(),
                (Some(index), true) => (index + areas.len() - 1) % areas.len(),
                (None, false) => 0,
                (None, true) => areas.len() - 1,
            }
        };
        let (area, root, target) = &areas[next];
        let last = self.last_area_focus[*area]
            .as_ref()
            .and_then(gpui::WeakFocusHandle::upgrade)
            .filter(|last| root == last || root.contains(last, window));
        last.as_ref()
            .or(target.as_ref())
            .unwrap_or(root)
            .focus(window, cx);
    }

    fn sidebar_element(
        &self,
        mode: SidebarMode,
        overlay: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let shell = cx.weak_entity();
        if self.settings_open {
            let selected = self
                .settings
                .as_ref()
                .map_or(SettingsPage::General, |settings| {
                    settings.read(cx).current_page()
                });
            let props = SettingsSidebarProps {
                mode,
                overlay,
                host: self.host,
                selected,
                sidebar_focus: &self.sidebar_focus,
                sidebar_toggle_focus: &self.sidebar_toggle_focus,
                list_focus: &self.settings_list_focus,
                list_scroll: &self.settings_list_scroll,
                on_toggle_sidebar: std::rc::Rc::new({
                    let shell = shell.clone();
                    move |window, cx| {
                        let _ = shell.update(cx, |this, cx| this.toggle_sidebar(window, cx));
                    }
                }),
                on_select_page: std::rc::Rc::new({
                    let shell = shell.clone();
                    move |page, focus_content, window, cx| {
                        shell
                            .update(cx, |this, cx| {
                                this.select_settings_page(page, focus_content, window, cx)
                            })
                            .unwrap_or(false)
                    }
                }),
                on_back_to_app: std::rc::Rc::new(move |window, cx| {
                    let _ = shell.update(cx, |this, cx| {
                        this.leave_settings(window, cx);
                    });
                }),
            };
            return render_settings_sidebar(props, window, cx).into_any_element();
        }
        let review_error = self
            .shown
            .review_count_error
            .as_ref()
            .map(|error| error.words_in(i18n::locale(cx)));
        let props = SidebarProps {
            mode,
            overlay,
            host: self.host,
            selected_place: SidebarPlace::for_route(&self.shown.route),
            postponed_update: crate::views::update::UpdateView::shared(&self.state, cx)
                .read(cx)
                .postponed_version(cx),
            cursor: self.sidebar_cursor,
            meetings_count: self.shown.meetings_count,
            review_count: self.shown.review_count,
            review_count_error: review_error.as_deref(),
            index_upgrade_progress: self.shown.index_upgrade_progress,
            setup_progress: self.shown.setup_progress,
            in_capture: self.recording_control.read(cx).in_capture(),
            sidebar_focus: &self.sidebar_focus,
            sidebar_toggle_focus: &self.sidebar_toggle_focus,
            sidebar_rows: &self.sidebar_rows,
            record_slot: &self.sidebar_record_slot,
            activity: &self.sidebar_activity,
            on_toggle_sidebar: std::rc::Rc::new({
                let shell = shell.clone();
                move |window, cx| {
                    let _ = shell.update(cx, |this, cx| this.toggle_sidebar(window, cx));
                }
            }),
            on_select_place: std::rc::Rc::new({
                let shell = shell.clone();
                move |index, window, cx| {
                    let _ =
                        shell.update(cx, |this, cx| this.choose_section(index, false, window, cx));
                }
            }),
            on_open_setup: std::rc::Rc::new({
                let shell = shell.clone();
                move |window, cx| {
                    let _ = shell.update(cx, |this, cx| {
                        this.close_sidebar_overlay(window, cx);
                        if let Err(error) = setup_window::show(&this.state, &this.deps, cx) {
                            tracing::error!(%error, "cannot open the setup assistant");
                        }
                    });
                }
            }),
            on_open_settings: std::rc::Rc::new(move |window, cx| {
                let _ = shell.update(cx, |this, cx| {
                    this.close_sidebar_overlay(window, cx);
                    window.dispatch_action(Box::new(crate::menu::OpenSettings), cx);
                });
            }),
        };
        render_sidebar(props, window, cx).into_any_element()
    }

    fn close_sidebar_overlay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sidebar_open_narrow {
            self.toggle_sidebar(window, cx);
            self.sidebar_toggle_focus.focus(window, cx);
        }
    }

    fn toggle_main_menu(&mut self, keyboard: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.main_menu.is_some() {
            self.close_main_menu(window, cx);
        } else if !crate::menu::has_global_menu_bar(self.host) && !window.has_active_dialog(cx) {
            self.open_main_menu(keyboard, window, cx);
        }
    }

    fn close_main_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = self.main_menu.take() {
            open.restore_focus(window, cx);
            cx.notify();
        }
    }

    fn open_main_menu(&mut self, keyboard: bool, window: &mut Window, cx: &mut Context<Self>) {
        // F10 goes back where it was pressed; the button to the button.
        let previous_focus = window.focused(cx);
        let return_focus = previous_focus
            .clone()
            .filter(|_| keyboard)
            .unwrap_or_else(|| self.main_menu_focus.clone());
        // The text context belongs to the opener's rendered frame. The native
        // menu leaves text editing to AppKit and is also published before draw.
        let mut menu_state = self.menu_state(window, cx);
        menu_state.edit_text = window
            .context_stack()
            .iter()
            .any(|context| context.contains("Input"));
        menu_state.copy_selection = crate::menu::has_copyable_selection(window, cx);
        menu_state.popup_line = self
            .menu_transcript_line(window, cx)
            .map(|(index, line)| (index, line.clone()));
        let items = crate::menu::toolbar_menu(self.state.read(cx), menu_state, self.host, cx);
        self.main_menu = Some(
            kit::RowPopup::open_below(
                (self.main_menu_bounds.clone(), gpui::base::Align::End),
                &return_focus,
                i18n::t(Key::ShellMainMenuAria, cx),
                window,
                cx,
                |_| items,
                Self::close_main_menu,
            )
            .protect_anchor(cx)
            .dispatch_from(previous_focus, cx),
        );
        cx.notify();
    }

    fn toolbar_title(&self, cx: &App) -> &'static str {
        let locale = i18n::locale(cx);
        if self.settings_open {
            return self
                .settings
                .as_ref()
                .map_or(SettingsPage::General, |settings| {
                    settings.read(cx).current_page()
                })
                .title_in(locale);
        }
        match &self.shown.route {
            Route::Search { .. } => i18n::t_in(locale, Key::NavSearch),
            route if is_meeting_list(route) => i18n::t_in(locale, Key::NavMeetings),
            route => history_destination_in(&crate::ui_state::Section::of(route).route(), locale),
        }
    }

    fn docked_sidebar_rems(&self, mode: SidebarMode, overlay: bool, window: &Window) -> f32 {
        let rem = window.rem_size();
        if overlay {
            return if self.sidebar_visible {
                sidebar_rail_width(self.host, window.is_fullscreen(), rem) / rem
            } else {
                0.0
            };
        }
        match mode {
            SidebarMode::Full => SIDEBAR_FULL_WIDTH.0,
            SidebarMode::Rail => sidebar_rail_width(self.host, window.is_fullscreen(), rem) / rem,
            SidebarMode::Hidden => 0.0,
        }
    }

    fn compact_toolbar_search(&self, window: &Window, mode: SidebarMode, overlay: bool) -> bool {
        let width = window.viewport_size().width / window.rem_size();
        (width - self.docked_sidebar_rems(mode, overlay, window)) < 46.0
    }

    fn search_field(&self, inline: bool, cx: &Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| "toolbar-search-field".into())
            .flex_none()
            .when(inline, |field| field.w(TOOLBAR_SEARCH_WIDTH))
            .when(!inline, |field| field.w_full().min_w_0())
            .capture_key_down(cx.listener(Self::toolbar_search_key))
            .child(
                Input::new(&self.toolbar_search)
                    .prefix(icons::icon(icons::SEARCH).text_color(cx.theme().muted_foreground))
                    .aria_label(i18n::t(Key::ShellSearchPlaceholder, cx))
                    .bg(brand::brand(cx).field)
                    .cleanable(true)
                    .when_some(
                        crate::views::search::keywords_only_toggle(
                            "toolbar-keywords-only",
                            &self.toolbar_search,
                            &self.state,
                            cx,
                        ),
                        |input, toggle| input.suffix(toggle.track_focus(&self.keywords_only_focus)),
                    ),
            )
    }

    fn main_menu_control(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if crate::menu::has_global_menu_bar(self.host) {
            return None;
        }
        let open = self.main_menu.is_some();
        let track = self.main_menu_bounds.clone();
        Some(
            div()
                .id("toolbar-main-menu")
                .flex()
                .child(
                    Button::new("toolbar-more")
                        .icon(icons::MAIN_MENU)
                        .label(i18n::t(Key::ShellMainMenuButton, cx))
                        .ghost()
                        .selected(open)
                        .aria_expanded(open)
                        .track_focus(&self.main_menu_focus)
                        .debug_selector(|| "toolbar-more".into())
                        .accessibility_label(i18n::t(Key::ShellMainMenuAria, cx))
                        .tooltip(i18n::t(Key::ShellMainMenuTooltip, cx))
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.main_menu.is_some() {
                                this.close_main_menu(window, cx);
                            } else {
                                this.open_main_menu(false, window, cx);
                            }
                        })),
                )
                .on_prepaint(move |bounds, _, _| track.set(bounds))
                .children(self.main_menu.as_ref().map(|menu| menu.render()))
                .into_any_element(),
        )
    }

    /// Keep the main window's controls available above the Identify view
    /// while leaving its navigation out of the focused layout.
    fn identify_toolbar(&self, window: &Window, cx: &Context<Self>) -> AnyElement {
        let controls = div()
            .id("identify-toolbar")
            .debug_selector(|| "identify-toolbar".into())
            .role(Role::Toolbar)
            .aria_label(i18n::t(Key::ShellToolbarAria, cx))
            .track_focus(&self.toolbar_focus)
            .tab_index(0)
            .tab_group()
            .flex()
            .flex_wrap()
            .flex_none()
            .items_center()
            .justify_between()
            .gap(kit::CONTROL_GAP)
            .w_full()
            .min_w_0()
            .px(kit::SPACE_4)
            .py(kit::SPACE_HALF)
            .bg(brand::brand(cx).chrome)
            .child(self.identify_record_controls.clone())
            .children(self.main_menu_control(cx));
        if self.host == HostPlatform::MacOs && !window.is_fullscreen() {
            let min_height = macos_top_titlebar_min_height(window.rem_size());
            div()
                .w_full()
                .flex_none()
                .debug_selector(|| "macos-top-titlebar".into())
                .child(
                    gpui::component::TitleBar::new()
                        .border_b_0()
                        .h_auto()
                        .min_h(min_height)
                        .bg(brand::brand(cx).chrome)
                        .child(controls.flex_1().w_auto()),
                )
                .into_any_element()
        } else {
            controls.into_any_element()
        }
    }

    fn toolbar(
        &self,
        mode: SidebarMode,
        overlay: bool,
        window: &mut Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let locale = i18n::locale(cx);
        let theme = cx.theme();
        let sidebar = (mode == SidebarMode::Hidden).then(|| {
            let sidebar_label = i18n::t_in(locale, Key::ShellSidebarShow);
            Button::new("toggle-sidebar")
                .track_focus(&self.sidebar_toggle_focus)
                .icon(icons::SIDEBAR)
                .accessibility_label(sidebar_label)
                .tooltip_with_action(
                    sidebar_label,
                    &crate::menu::ToggleSidebar,
                    Some("BroScribeMain"),
                )
                .ghost()
                .on_click(cx.listener(move |this, _, window, cx| this.toggle_sidebar(window, cx)))
        });
        let label = self.toolbar_title(cx);
        if self.settings_open {
            let bar = div()
                .flex()
                .flex_wrap()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap(kit::SPACE_HALF)
                .children(sidebar)
                .child(
                    div().flex_1().flex().items_baseline().child(
                        heading("toolbar-title", label)
                            .debug_selector(|| "toolbar-title".into())
                            .aria_level(1)
                            .flex_none()
                            .whitespace_nowrap()
                            .tooltip(kit::title_tooltip(label)),
                    ),
                )
                .children(self.main_menu_control(cx));
            return div()
                .id("main-toolbar")
                .debug_selector(|| "main-toolbar".into())
                .role(Role::Toolbar)
                .aria_label(i18n::t_in(locale, Key::ShellToolbarAria))
                .track_focus(&self.toolbar_focus)
                .tab_index(0)
                .tab_group()
                .flex_none()
                .w_full()
                .flex()
                .flex_col()
                .gap(kit::SPACE_1)
                .bg(theme.background)
                .px(kit::SPACE_4)
                .py(kit::SPACE_1)
                .border_b_1()
                .border_color(theme.border)
                .child(
                    div()
                        .debug_selector(|| "main-toolbar-navigation".into())
                        .child(bar.into_any_element()),
                )
                .into_any_element();
        }
        let rem = window.rem_size();
        let width = window.viewport_size().width / rem;
        let sidebar_rems = self.docked_sidebar_rems(mode, overlay, window);
        let main_width = (width - sidebar_rems).max(0.0);
        let wrap = main_width < 32.0;
        let compact_search = self.compact_toolbar_search(window, mode, overlay);
        let search_focus = self.toolbar_search.read(cx).focus_handle(cx);
        let show_search_row = compact_search
            && (matches!(self.shown.route, Route::Search { .. })
                || search_focus.is_focused(window)
                || self.keywords_only_focus.is_focused(window)
                || self
                    .main_menu
                    .as_ref()
                    .is_some_and(|menu| menu.dispatches_from(&search_focus, cx)));
        let search_in_navigation = wrap && main_width >= 20.;
        let search_button = || {
            Button::new("toolbar-show-search")
                .track_focus(&self.toolbar_search_button)
                .debug_selector(|| "toolbar-show-search".into())
                .icon(icons::SEARCH)
                .label(i18n::t_in(locale, Key::NavSearch))
                .selected(show_search_row)
                .ghost()
                .tooltip_with_action(
                    i18n::t_in(locale, Key::ShellSearchMeetingsTooltip),
                    &crate::menu::SearchMeetings,
                    None,
                )
                .on_click(cx.listener(|this, _, window, cx| this.focus_toolbar_search(window, cx)))
        };
        let bar = div()
            .flex()
            .flex_wrap()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap(kit::SPACE_HALF)
            .children(sidebar)
            .child(self.history_button(false, cx))
            .child(self.history_button(true, cx))
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_baseline()
                    .gap(kit::SPACE_2)
                    .child(
                        heading("toolbar-title", label)
                            .debug_selector(|| "toolbar-title".into())
                            .aria_level(1)
                            .flex_none()
                            .whitespace_nowrap()
                            .tooltip(kit::title_tooltip(label)),
                    )
                    .when(
                        matches!(self.shown.route, Route::Actions) && main_width >= 46.,
                        |title| {
                            title.when_some(self.actions.open_count(cx), |title, count| {
                                title.child(
                                    text_line("actions-open-count", Role::Status, count)
                                        .text_role(TextRole::Caption)
                                        .text_color(theme.muted_foreground)
                                        .min_w_0()
                                        .truncate(),
                                )
                            })
                        },
                    )
                    .when(
                        !compact_search && matches!(self.shown.route, Route::Today),
                        |title| {
                            title.child(
                                text_line(
                                    "toolbar-today-date",
                                    Role::Label,
                                    format::today_banner_date_in(
                                        locale,
                                        chrono::Local::now().date_naive(),
                                    ),
                                )
                                .min_w_0()
                                .truncate()
                                .text_role(TextRole::Caption)
                                .text_color(theme.muted_foreground),
                            )
                        },
                    ),
            )
            .when(compact_search && search_in_navigation, |bar| {
                bar.child(search_button())
            })
            .when(wrap, |bar| bar.children(self.main_menu_control(cx)));
        let end = div()
            .id("toolbar-actions")
            .debug_selector(|| "main-toolbar-actions".into())
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::CONTROL_GAP)
            .min_w_0()
            .when(mode == SidebarMode::Hidden, |end| {
                end.child(self.sidebar_record_slot.clone())
            })
            .when(!compact_search, |end| {
                end.child(self.search_field(true, cx))
            })
            .when(compact_search && !search_in_navigation, |end| {
                end.child(search_button())
            })
            .when(matches!(self.shown.route, Route::Actions), |end| {
                end.child(
                    kit::design_button(
                        "actions-new",
                        i18n::t_in(locale, Key::ActionsNew),
                        kit::ActionStyle {
                            before: Some(icons::ADD),
                            ..Default::default()
                        },
                        cx,
                        |this, window, cx| this.actions.begin(None, window, cx),
                    )
                    .track_focus(&self.actions.new_action_focus(cx)),
                )
            })
            .when(!wrap, |end| end.children(self.main_menu_control(cx)));
        let (bar, extra) = if wrap {
            (bar, Some(end))
        } else {
            (bar.child(end.max_w_full()), None)
        };
        div()
            .id("main-toolbar")
            .debug_selector(|| "main-toolbar".into())
            .role(Role::Toolbar)
            .aria_label(i18n::t_in(locale, Key::ShellToolbarAria))
            .track_focus(&self.toolbar_focus)
            .tab_index(0)
            .tab_group()
            .flex_none()
            .w_full()
            .flex()
            .flex_col()
            .gap(kit::SPACE_1)
            .bg(theme.background)
            // Leave room for both Search and the in-window Menu on the navigation row.
            .px(
                if search_in_navigation && !crate::menu::has_global_menu_bar(self.host) {
                    kit::SPACE_2
                } else {
                    kit::SPACE_4
                },
            )
            .py(kit::SPACE_1)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .debug_selector(|| "main-toolbar-navigation".into())
                    .child(bar.into_any_element()),
            )
            .children(extra)
            .when(show_search_row, |toolbar| {
                toolbar.child(self.search_field(false, cx))
            })
            .into_any_element()
    }

    fn app_banners(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let (recording_banner, recording_controls) =
            self.recording_banners.read(cx).banner_presence(cx);
        let height = window.viewport_size().height;
        let rem = window.rem_size();
        let banner_height = if height < rem * 30. && !self.library_index_banner.has_controls() {
            kit::CONTROL_LG.to_pixels(rem) + 2. * kit::RING_OUTSET
        } else {
            height / 3.
        };
        // Per the scroll-region rules, an area with controls never becomes a
        // stop itself; when banners are text-only, it is a named text region.
        let banner_controls = !self.recording_confirmation_results.is_empty()
            || self.command_notice.is_some()
            || recording_controls
            || self.library_index_banner.has_controls()
            || self.shows_shell_worker_notice()
            || self.tray_notice.is_some();
        let has_banners =
            banner_controls || recording_banner || self.library_index_banner.is_shown();
        let banners = kit::scroll_y("app-banners")
            .debug_selector(|| "app-banners".into())
            .when(!banner_controls, |el| {
                el.text_region(i18n::t(Key::ShellRegionNotices, cx))
            })
            // Room for the focus ring the text region paints outside its edge.
            .when(!banner_controls && has_banners, |el| el.m(kit::RING_OUTSET))
            .flex()
            .flex_col()
            .flex_none()
            .max_h(banner_height)
            .when_some(
                self.recording_confirmation_results.front().cloned(),
                |shell, result| {
                    let locale = i18n::locale(cx);
                    let title =
                        crate::views::meeting::shown_title_in(locale, result.title.as_deref());
                    let dismiss = Button::new("dismiss-meeting-write-result")
                        .label(i18n::t(Key::CommonDismiss, cx))
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.recording_confirmation_results.pop_front();
                            cx.notify();
                        }));
                    let copy = result.details().map(|details| {
                        let details = details.to_owned();
                        Button::new("copy-meeting-write-result")
                            .label(i18n::t(Key::CommonCopyDetails, cx))
                            .ghost()
                            .on_click(move |_, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(details.clone()));
                            })
                            .into_any_element()
                    });
                    shell.child(kit::app_banner(
                        "meeting-write-result",
                        result.kind(),
                        title,
                        result.text_in(locale),
                        std::iter::once(dismiss.into_any_element()).chain(copy),
                        cx,
                    ))
                },
            )
            .when_some(self.command_notice.clone(), |shell, notice| {
                let (title, detail) = notice.render_texts(cx);
                shell.child(
                    kit::app_banner(
                        "command-notice",
                        kit::StatusKind::Failed,
                        title,
                        detail,
                        [Button::new("dismiss-command-notice")
                            .label(i18n::t(Key::CommonDismiss, cx))
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.command_notice = None;
                                cx.notify();
                            }))
                            .into_any_element()],
                        cx,
                    )
                    .id("command-notice-banner")
                    // Leave room either side for floating Recording controls.
                    .max_w(gpui::rems(32.))
                    .mx_auto()
                    .debug_selector(|| "command-notice-banner".into()),
                )
            })
            .child(self.recording_banners.clone())
            .child(crate::views::library::IndexBanner(self.library.clone()))
            .children(self.processing_notice(cx))
            .when_some(self.tray_notice, |shell, kind| {
                shell.child(
                    kit::banner(
                        kind.id(),
                        kit::StatusKind::Info,
                        Role::Note,
                        i18n::t(kind.key(), cx),
                        cx,
                    )
                    .p(kit::SPACE_1)
                    .gap(kit::SPACE_1)
                    .child(
                        Button::new("dismiss-tray-notice")
                            .label(i18n::t(Key::CommonDismiss, cx))
                            .ghost()
                            .self_start()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.tray_notice = None;
                                cx.notify();
                            })),
                    ),
                )
            });
        div()
            .tab_index(2)
            .tab_stop(false)
            .tab_group()
            .flex()
            .flex_col()
            .flex_none()
            .child(banners)
            .into_any_element()
    }

    fn history_button(&self, forward: bool, cx: &Context<Self>) -> Button {
        let locale = i18n::locale(cx);
        let (base_key, to_key) = if forward {
            (Key::NavForward, Key::NavForwardTo)
        } else {
            (Key::NavBack, Key::NavBackTo)
        };
        let target = self.history_destination(forward, cx);
        let label = target.map_or_else(
            || i18n::t_in(locale, base_key).to_owned(),
            |target| i18n::fmt_in(locale, to_key, &[("target", target)]),
        );
        Button::new(if forward {
            "history-forward"
        } else {
            "history-back"
        })
        .icon(if forward {
            gpui::assets::IconName::ArrowRight
        } else {
            gpui::assets::IconName::ArrowLeft
        })
        .accessibility_label(label.clone())
        .ghost()
        .disabled(target.is_none())
        .when(target.is_some(), |button| button.tooltip(label))
        .on_click(
            cx.listener(move |this, _, window, cx| this.navigate_history(forward, window, cx)),
        )
    }

    fn content(&self, cx: &Context<Self>) -> AnyElement {
        if self.settings_open
            && let Some(settings) = &self.settings
        {
            return settings.clone().into_any_element();
        }
        use crate::views::{actions, library, meeting, people, review, search, today};

        match &self.shown.route {
            Route::Actions => actions::Surface::render(&self.actions, cx),
            Route::Search { .. } => search::Surface::render(&self.search, cx),
            Route::Today => today::Surface::render(&self.today, cx),
            Route::Meetings | Route::LibraryPerson { .. } => library::render(&self.library, cx),
            Route::Meeting { .. } => meeting::render(self.meeting.as_ref().map(|(_, view)| view)),
            Route::People { .. } => people::render(self.people.as_ref()),
            Route::Review => review::render(self.review.as_ref()),
            Route::Identify { .. } => review::render_identify(self.review.as_ref()),
            Route::Activity => self.activity.render_page(),
            Route::Live => self.live_page.clone().into_any_element(),
            Route::Import => div()
                .size_full()
                .children(self.import_page.clone())
                .into_any_element(),
            Route::Dictation => self.dictation_page.clone().into_any_element(),
        }
    }

    /// SHL-F85: the global shell worker banner is shown only for
    /// `WorkerNotice::Unavailable` on non-Activity routes. `Restarting` lives
    /// on Activity only, and Activity renders `Unavailable` as the first item
    /// of its `Needs you` group.
    fn shows_shell_worker_notice(&self) -> bool {
        matches!(
            self.shown.worker_notice,
            Some(WorkerNotice::Unavailable { .. })
        ) && (self.settings_open || !matches!(self.shown.route, Route::Activity))
    }

    fn processing_notice(&self, cx: &Context<Self>) -> Option<AnyElement> {
        if !self.shows_shell_worker_notice() {
            return None;
        }
        let locale = i18n::locale(cx);
        let WorkerNotice::Unavailable { crashes } = self.shown.worker_notice.as_ref()? else {
            return None;
        };
        let text = match crashes {
            Some(crashes) => i18n::plural_in(
                locale,
                PluralKey::ShellJobsUnavailableCrashes,
                u64::from(*crashes),
            ),
            None => i18n::t_in(locale, Key::ShellJobsUnavailableCli).to_owned(),
        };
        Some(
            kit::banner(
                "jobs-worker",
                kit::StatusKind::Failed,
                Role::Alert,
                text,
                cx,
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("jobs-worker-retry")
                            .label(i18n::t_in(locale, Key::CommonTryAgain))
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |state, cx| state.kick_jobs(cx));
                            })),
                    )
                    .child(
                        Button::new("jobs-worker-copy")
                            .label(i18n::t_in(locale, Key::CommonCopyDetails))
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let jobs = this.state.read(cx).jobs();
                                let detail = match &jobs.worker {
                                    WorkerState::Unavailable { detail, .. } => Some(detail),
                                    _ => jobs.last_crash.as_ref(),
                                };
                                if let Some(detail) = detail {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        detail.clone(),
                                    ));
                                }
                            })),
                    ),
            )
            .into_any_element(),
        )
    }
}

/// A profile opened inside the list shares its route. When leaving it,
/// remember both pages in Back order. A direct link has its own route.
fn remember_visit(back: &mut VecDeque<HistoryEntry>, route: &Route, entry: HistoryEntry) {
    if matches!(route, Route::People { person: None })
        && matches!(entry.route, Route::People { person: Some(_) })
    {
        push_history(back, HistoryEntry::people(None));
    }
    push_history(back, entry);
}

fn push_history(history: &mut VecDeque<HistoryEntry>, entry: HistoryEntry) {
    if history
        .back()
        .is_none_or(|previous| previous.route != entry.route)
    {
        if history.len() == 50 {
            history.pop_front();
        }
        history.push_back(entry);
    }
}

fn history_destination_in(route: &Route, locale: Locale) -> &'static str {
    let key = match route {
        Route::Today => Key::NavToday,
        Route::Meetings | Route::LibraryPerson { .. } => Key::NavMeetings,
        Route::Meeting { .. } => Key::NavHistoryMeeting,
        Route::People { .. } => Key::NavPeople,
        Route::Review => Key::NavReview,
        Route::Identify { .. } => Key::NavIdentifyVoices,
        Route::Search { .. } => Key::NavSearch,
        Route::Actions => Key::NavActions,
        Route::Activity => Key::NavActivity,
        Route::Live => Key::NavLive,
        Route::Import => Key::NavImport,
        Route::Dictation => Key::NavDictation,
    };
    i18n::t_in(locale, key)
}

/// Reads the saved settings again on the background executor through
/// [`AppState::schedule_config_reload`], which serializes reloads in
/// generation order so equal-revision `models.toml` overrides cannot race.
pub fn reload_config(state: &Entity<AppState>, cx: &mut App) {
    state.update(cx, |state, cx| state.schedule_config_reload(cx));
}

/// The theme's text sizes before a reading size scaled them, and the sizes
/// last set; a theme loaded since (other sizes) becomes the new base.
struct ReadingBase {
    base: (Pixels, Pixels),
    applied: (Pixels, Pixels),
}

impl Global for ReadingBase {}

/// The state whose saved reading size the theme follows.
struct ReadingFollower {
    state: EntityId,
    _subscriptions: [Subscription; 2],
}

impl Global for ReadingFollower {}

/// Scales the theme's base and monospace text sizes (gpui-component sets
/// every window's rem size from them) by `size`. Colours, fonts and mode are
/// untouched; windows repaint only when a size changes.
pub fn apply_reading_size(size: ReadingSize, cx: &mut App) {
    if !cx.has_global::<Theme>() {
        return;
    }
    let current = {
        let theme = cx.theme();
        (theme.font_size, theme.mono_font_size)
    };
    let base = match cx.try_global::<ReadingBase>() {
        Some(scale) if scale.applied == current => scale.base,
        _ => current,
    };
    let target = (base.0 * size.scale(), base.1 * size.scale());
    if target != current {
        Theme::update(cx, |theme| {
            theme.font_size = target.0;
            theme.mono_font_size = target.1;
        });
    }
    cx.set_global(ReadingBase {
        base,
        applied: target,
    });
}

/// Applies `state`'s saved reading size and Appearance (light, dark or the
/// system's) now and whenever its config (applied in revision order) or the
/// theme changes. Once per state: a reopened
/// window does not follow twice.
pub fn follow_reading_size(state: &Entity<AppState>, cx: &mut App) {
    let id = state.entity_id();
    if cx
        .try_global::<ReadingFollower>()
        .is_some_and(|follower| follower.state == id)
    {
        return;
    }
    let shown_now = saved_reading_size(state, cx);
    apply_reading_size(shown_now, cx);
    theme::apply_theme_choice(state.read(cx).config().appearance.theme, cx);
    crate::i18n::apply_locale(
        crate::i18n::resolve_app_language(&state.read(cx).config().app.language, cx),
        cx,
    );
    let mut shown = shown_now;
    let on_config = cx.observe(state, move |state, cx| {
        let now = saved_reading_size(&state, cx);
        if now != shown {
            shown = now;
            apply_reading_size(now, cx);
        }
        // Light, dark or the system's appearance (a repeat costs nothing).
        theme::apply_theme_choice(state.read(cx).config().appearance.theme, cx);
        crate::i18n::apply_locale(
            crate::i18n::resolve_app_language(&state.read(cx).config().app.language, cx),
            cx,
        );
    });
    // A theme loaded over the scaled sizes is scaled again.
    let weak = state.downgrade();
    let on_theme = cx.observe_global::<Theme>(move |cx| {
        if let Some(state) = weak.upgrade() {
            let now = saved_reading_size(&state, cx);
            apply_reading_size(now, cx);
        }
    });
    cx.set_global(ReadingFollower {
        state: id,
        _subscriptions: [on_config, on_theme],
    });
}

fn saved_reading_size(state: &Entity<AppState>, cx: &App) -> ReadingSize {
    state.read(cx).config().appearance.reading_size
}

impl Render for MainWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Reading the modal state here schedules a redraw when it closes.
        // Wait to change routes as well, so the existing dialog can finish.
        let has_dialog = window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
        if !self.retry_confirmations.is_empty() && !has_dialog && !self.settings_open {
            let this = cx.weak_entity();
            window.defer(cx, move |window, cx| {
                let _ = this.update(cx, |this, cx| {
                    let has_dialog =
                        window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
                    if has_dialog {
                        return;
                    }
                    this.prune_stale_retry_confirmations(cx);
                    let Some((id, plan, _scope)) = this.retry_confirmations.front().cloned() else {
                        return;
                    };
                    if this.state.read(cx).route().selected_meeting() != Some(&id) {
                        if this
                            .meeting
                            .as_ref()
                            .is_some_and(|(_, view)| view.read(cx).write_in_flight())
                        {
                            return;
                        }
                        let transfer: Vec<bool> = {
                            let state = this.state.read(cx);
                            this.retry_confirmations
                                .iter()
                                .map(|(_, _, queued_scope)| {
                                    !matches!(queued_scope, RetryConfirmationScope::Unscoped)
                                        && queued_scope.is_live(state)
                                })
                                .collect()
                        };
                        this.state
                            .update(cx, |state, cx| state.open_meeting(id.clone(), cx));
                        let next_scope = RetryConfirmationScope::MeetingVisit {
                            id,
                            visit: this.state.read(cx).route_visit(),
                        };
                        for ((_, _, queued_scope), should_transfer) in
                            this.retry_confirmations.iter_mut().zip(transfer)
                        {
                            if should_transfer {
                                *queued_scope = next_scope.clone();
                            }
                        }
                    }
                    this.sync_sidebar_targets(cx);
                    this.sync_route(window, cx);
                    // Presentation is synchronous. Leave the head in place
                    // while the meeting is loading or has a write in flight.
                    if let Some((_, meeting)) = &this.meeting
                        && meeting.update(cx, |view, cx| {
                            if let Some(plan) = &plan {
                                view.confirm_recording_retry(plan, window, cx)
                            } else {
                                view.confirm_meeting_retry(window, cx)
                            }
                        })
                    {
                        this.retry_confirmations.pop_front();
                        cx.notify();
                    }
                });
            });
        }
        // Reading size can change without a window resize.
        self.sync_pane_layout(window, cx);
        self.publish_menu(window, cx);
        let navigation = self.shows_navigation();
        let width_rems = window.viewport_size().width / window.rem_size();
        let (sidebar_mode, sidebar_overlay) = SidebarMode::resolve(
            width_rems,
            self.sidebar_visible,
            self.sidebar_open_narrow,
            navigation,
        );
        // A platform drag end invalidates the window even when the pointer is
        // no longer over a hitbox (for example, another app took the drag).
        if self.import_drop.is_some() && !cx.has_active_drag() {
            self.import_drop = None;
            self.import_drag_paths.clear();
        }
        let chrome = ToolbarChrome::for_window(self.host, chrome::client_decorated(window));
        let top_bar = if !navigation {
            Some(self.identify_toolbar(window, cx))
        } else if macos_top_titlebar_needed(self.host, window.is_fullscreen(), sidebar_mode) {
            let min_height = macos_top_titlebar_min_height(window.rem_size());
            Some(
                div()
                    .w_full()
                    .flex_none()
                    .debug_selector(|| "macos-top-titlebar".into())
                    .child(
                        gpui::component::TitleBar::new()
                            .border_b_0()
                            .h_auto()
                            .min_h(min_height)
                            .bg(brand::brand(cx).chrome),
                    )
                    .into_any_element(),
            )
        } else {
            None
        };
        let toolbar = navigation.then(|| self.toolbar(sidebar_mode, sidebar_overlay, window, cx));
        let banners = self.app_banners(window, cx);
        let docked_sidebar =
            (navigation && !sidebar_overlay && sidebar_mode != SidebarMode::Hidden)
                .then(|| self.sidebar_element(sidebar_mode, false, window, cx));
        let overlay_sidebar = (navigation && sidebar_overlay)
            .then(|| self.sidebar_element(SidebarMode::Full, true, window, cx));
        let updates = crate::views::update::UpdateView::shared(&self.state, cx);
        let theme = cx.theme();
        let content = self.content(cx);
        let body = div()
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .id("content-area")
                    .track_focus(&self.content_focus)
                    .tab_index(3)
                    .tab_group()
                    .when(!self.settings_open && self.meeting.is_some(), |area| {
                        area.role(Role::Main)
                            .aria_label(i18n::t(Key::NavMeeting, cx))
                    })
                    .when(
                        !self.settings_open
                            && matches!(
                                self.shown.route,
                                Route::Today
                                    | Route::Actions
                                    | Route::Activity
                                    | Route::Live
                                    | Route::Import
                                    | Route::Dictation
                            ),
                        |area| {
                            area.role(Role::Main).aria_label(history_destination_in(
                                &self.shown.route,
                                i18n::locale(cx),
                            ))
                        },
                    )
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(content)
                    .when_some(self.import_drop, |area, accepted| {
                        area.child(
                            div()
                                .absolute()
                                .inset_2()
                                .flex()
                                .justify_center()
                                .items_center()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap_1()
                                        .p_4()
                                        .rounded_lg()
                                        .border_2()
                                        .border_color(theme.foreground)
                                        .bg(theme.popover)
                                        .child(if accepted {
                                            text_line(
                                                "drop-hint-title",
                                                Role::Status,
                                                i18n::t(Key::ShellDropTitle, cx),
                                            )
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                        } else {
                                            kit::status_line(
                                                "drop-hint-title",
                                                kit::StatusKind::Failed,
                                                i18n::t(Key::ShellDropRejected, cx),
                                                cx,
                                            )
                                        })
                                        .when(accepted, |card| {
                                            card.child(
                                                text_line(
                                                    "drop-hint-body",
                                                    Role::Label,
                                                    i18n::t(Key::ShellDropBody, cx),
                                                )
                                                .text_role(TextRole::Label)
                                                .text_color(theme.muted_foreground),
                                            )
                                        }),
                                ),
                        )
                    }),
            );
        let has_left_strip = navigation
            && ((sidebar_mode != SidebarMode::Hidden && !sidebar_overlay)
                || (sidebar_overlay && self.sidebar_visible));
        let has_top_bar = top_bar.is_some();
        let update_card = (navigation && !self.settings_open && !sidebar_overlay)
            .then(|| crate::views::update::UpdateView::main_card(&updates, cx))
            .flatten();
        let main_card = div()
            .id("main-card-gutter")
            .debug_selector(|| "main-card-gutter".into())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .pb(px(8.))
            .pr(px(8.))
            .when(!has_top_bar, |el| el.pt(px(8.)))
            .when(!has_left_strip, |el| el.pl(px(8.)))
            .child(
                div()
                    .id("main-inset-card")
                    .debug_selector(|| "main-inset-card".into())
                    .size_full()
                    .flex()
                    .flex_col()
                    .bg(theme.background)
                    .rounded(kit::RADIUS_INSET)
                    .border_1()
                    .border_color(theme.border)
                    .overflow_hidden()
                    .children(toolbar)
                    .child(banners)
                    .relative()
                    .child(body)
                    .children(update_card),
            );
        let rail_width = sidebar_rail_width(self.host, window.is_fullscreen(), window.rem_size());
        let sidebar_width = if sidebar_mode == SidebarMode::Rail {
            rail_width
        } else {
            SIDEBAR_FULL_WIDTH.to_pixels(window.rem_size())
        };
        let sidebar_column = docked_sidebar.map(|sidebar| {
            div()
                .id("sidebar-pane")
                .flex_none()
                .h_full()
                .w(sidebar_width)
                .max_w_full()
                .child(sidebar)
        });
        let rail_spacer = (navigation && sidebar_overlay && self.sidebar_visible).then(|| {
            div()
                .id("sidebar-rail-spacer")
                .flex_none()
                .h_full()
                .w(rail_width)
        });
        let panes = div()
            .id("main-panes")
            .relative()
            .size_full()
            .flex()
            // Keep the sidebar before the content in focus order, including as an overlay.
            .children(sidebar_column)
            .children(rail_spacer)
            .child(main_card)
            .when_some(overlay_sidebar, |panes, overlay_panel| {
                panes.child(
                    div()
                        .id("sidebar-overlay")
                        .debug_selector(|| "sidebar-overlay".into())
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                            if event.position().x >= window.rem_size() * SIDEBAR_FULL_WIDTH.0 {
                                this.close_sidebar_overlay(window, cx);
                            }
                        }))
                        .child(
                            div()
                                .id("sidebar-overlay-panel")
                                .focus_trap("sidebar-overlay-trap", &self.sidebar_overlay_focus)
                                .h_full()
                                .w(SIDEBAR_FULL_WIDTH)
                                .max_w_full()
                                .occlude()
                                .shadow_lg()
                                .child(overlay_panel),
                        ),
                )
            });
        let shell = div()
            .id("main-window")
            .text_role(TextRole::Body)
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_row()
            .bg(brand::brand(cx).chrome)
            .text_color(theme.foreground)
            .child(panes);
        use crate::menu::*;
        let layout = div()
            .size_full()
            .flex()
            .flex_col()
            .on_drag_move(cx.listener(
                |this, event: &gpui::DragMoveEvent<ExternalPaths>, window, cx| {
                    if window.root::<Root>().flatten().is_some()
                        && !window.has_active_dialog(cx)
                        && event.bounds.contains(&event.event.position)
                    {
                        if let Some(paths) = event.dragged_item().downcast_ref::<ExternalPaths>() {
                            this.update_import_drag(paths.paths(), cx);
                        }
                    } else {
                        this.set_import_drop(None, cx);
                    }
                },
            ))
            .on_file_drop_exit(cx.listener(|this, _, _, cx| this.set_import_drop(None, cx)))
            .on_mouse_up(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.set_import_drop(None, cx);
                }),
            )
            .can_drop({
                let drag = self.import_drop;
                let paths = self.import_drag_paths.clone();
                move |payload, window, cx| {
                    payload
                        .downcast_ref::<ExternalPaths>()
                        .is_some_and(|external| {
                            window.root::<Root>().flatten().is_some()
                                && !window.has_active_dialog(cx)
                                && drag
                                    .filter(|_| paths == external.paths())
                                    .unwrap_or_else(|| accepts_drop(external.paths()))
                        })
                }
            })
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.set_import_drop(None, cx);
                ImportRuns::request_dialog(dropped_paths(paths), cx);
            }))
            .key_context("BroScribeMain")
            .on_action(Self::meeting_command::<ExportMeeting>(
                cx,
                MeetingView::present_export,
            ))
            .on_action(Self::meeting_command::<RenameMeeting>(
                cx,
                MeetingView::start_rename,
            ))
            .on_action(Self::meeting_command::<CopyTranscript>(
                cx,
                |view, _, cx| view.copy_transcript(cx),
            ))
            .on_action(Self::meeting_command::<RevealRecording>(
                cx,
                |view, _, cx| view.reveal_recording(cx),
            ))
            .on_action(Self::meeting_command::<ToggleMeetingPlayback>(
                cx,
                MeetingView::toggle_playback,
            ))
            .on_action(Self::meeting_command::<BackFifteenSeconds>(
                cx,
                |view, window, cx| view.seek_relative(-15., window, cx),
            ))
            .on_action(Self::meeting_command::<ForwardFifteenSeconds>(
                cx,
                |view, window, cx| view.seek_relative(15., window, cx),
            ))
            .on_action(Self::meeting_command::<GenerateMeetingSummary>(
                cx,
                MeetingView::show_summary_controls,
            ))
            .on_action(Self::meeting_command::<CopyMeetingSummary>(
                cx,
                |view, _, cx| view.copy_summary(cx),
            ))
            .on_action(Self::meeting_command::<crate::menu::IdentifyMeetingVoices>(
                cx,
                |view, _, cx| view.identify_meeting_voices(cx),
            ))
            .on_action(Self::meeting_command::<crate::menu::RetranscribeMeeting>(
                cx,
                MeetingView::offer_transcribe_again,
            ))
            .on_action(Self::meeting_command::<crate::menu::PreviousMeeting>(
                cx,
                |view, _, cx| view.open_neighbour(false, cx),
            ))
            .on_action(Self::meeting_command::<crate::menu::NextMeeting>(
                cx,
                |view, _, cx| view.open_neighbour(true, cx),
            ))
            .on_action(Self::meeting_command::<DeleteMeeting>(
                cx,
                MeetingView::present_delete,
            ))
            .on_action(Self::meeting_command::<FindNext>(cx, |view, window, cx| {
                view.step_find_command(true, window, cx)
            }))
            .on_action(Self::meeting_command::<FindPrevious>(
                cx,
                |view, window, cx| view.step_find_command(false, window, cx),
            ))
            .on_mouse_up(
                gpui::MouseButton::Navigate(gpui::NavigationDirection::Back),
                cx.listener(|this, _, window, cx| {
                    if !this.settings_open {
                        this.navigate_history(false, window, cx);
                    }
                }),
            )
            .on_mouse_up(
                gpui::MouseButton::Navigate(gpui::NavigationDirection::Forward),
                cx.listener(|this, _, window, cx| {
                    if !this.settings_open {
                        this.navigate_history(true, window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::NavigateBack, window, cx| {
                    if this.settings_open
                        || window
                            .context_stack()
                            .iter()
                            .any(|context| context.contains("Input"))
                    {
                        cx.propagate();
                        return;
                    }
                    this.navigate_history(false, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::FindInView, window, cx| {
                    if this.settings_open {
                        return;
                    }
                    if matches!(this.shown.route, Route::Actions) {
                        this.actions.focus_words(window, cx);
                    } else if matches!(this.shown.route, Route::People { .. })
                        && let Some(people) = &this.people
                    {
                        people.update(cx, |people, cx| people.focus_search(window, cx));
                    } else if let Some((_, meeting)) = &this.meeting {
                        meeting.update(cx, |view, cx| view.open_find(window, cx));
                    } else if matches!(
                        this.shown.route,
                        Route::Meetings | Route::LibraryPerson { .. } | Route::Search { .. }
                    ) {
                        this.focus_toolbar_search(window, cx);
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &gpui::component::input::Undo, window, cx| {
                    if !this.settings_open
                        && matches!(this.shown.route, Route::Actions)
                        && let Some(generation) = this.actions.undo_generation(cx)
                        && !window.has_focused_input(cx)
                    {
                        this.actions.undo_shown(generation, window, cx);
                    } else {
                        cx.propagate();
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::BeginRecording, window, cx| {
                    // While the Live view is shown, its shortcut starts what its
                    // Start button would: with the header's title and language.
                    let started = this.live_presented(cx)
                        && this
                            .live_page
                            .update(cx, |live, cx| live.begin_recording(window, cx));
                    if !started {
                        cx.propagate();
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::AddBookmark, window, cx| {
                    // As the Live visor's Bookmark: the note draft stays.
                    let marked = this.live_presented(cx)
                        && this
                            .live_page
                            .update(cx, |live, cx| live.bookmark(window, cx));
                    if !marked {
                        cx.propagate();
                    }
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::SearchMeetings, window, cx| {
                    if this.settings_open {
                        return;
                    }
                    this.focus_toolbar_search(window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_action(cx.listener(
                |_: &mut Self, _: &crate::menu::ToggleFullScreen, window, cx| {
                    window.toggle_fullscreen();
                    window.refresh();
                    cx.stop_propagation();
                },
            ))
            .on_action(
                cx.listener(|this, _: &crate::menu::NavigateForward, window, cx| {
                    if this.settings_open
                        || window
                            .context_stack()
                            .iter()
                            .any(|context| context.contains("Input"))
                    {
                        cx.propagate();
                        return;
                    }
                    this.navigate_history(true, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::ToggleSidebar, window, cx| {
                    this.sync_pane_layout(window, cx);
                    if this.shows_navigation() {
                        this.toggle_sidebar(window, cx);
                    } else {
                        this.identify_navigation = true;
                        if this.show_sidebar(this.sidebar_narrow) {
                            let focus = this.sidebar_rows[this.sidebar_cursor].clone();
                            window.on_next_frame(move |window, cx| focus.focus(window, cx));
                            this.sync_sidebar_targets(cx);
                            cx.notify();
                        } else {
                            this.toggle_sidebar(window, cx);
                        }
                    }
                    cx.stop_propagation();
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::ShowMainMenu, window, cx| {
                    this.toggle_main_menu(true, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::FocusNextArea, window, cx| {
                    this.focus_next_area(false, window, cx);
                    cx.stop_propagation();
                }),
            )
            .on_action(
                cx.listener(|this, _: &crate::menu::FocusPreviousArea, window, cx| {
                    this.focus_next_area(true, window, cx);
                    cx.stop_propagation();
                }),
            )
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let modifiers = event.keystroke.modifiers;
                if !modifiers.modified()
                    && !crate::menu::has_global_menu_bar(this.host)
                    && this.main_menu.is_none()
                    && this.main_menu_focus.is_focused(window)
                    && matches!(event.keystroke.key.as_str(), "enter" | "space")
                {
                    this.toggle_main_menu(true, window, cx);
                    cx.stop_propagation();
                    window.prevent_default();
                    return;
                }
                let has_dialog =
                    window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
                if event.keystroke.key == "escape"
                    && !has_dialog
                    && this.main_menu.is_none()
                    && this.shows_navigation()
                    && this.sidebar_open_narrow
                {
                    this.close_sidebar_overlay(window, cx);
                    cx.stop_propagation();
                    window.prevent_default();
                }
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let has_dialog =
                    window.root::<Root>().flatten().is_some() && window.has_active_dialog(cx);
                if this.settings_open
                    && !event.keystroke.modifiers.modified()
                    && event.keystroke.key == "escape"
                    && !has_dialog
                    && this.main_menu.is_none()
                    && !this.sidebar_open_narrow
                {
                    this.leave_settings(window, cx);
                    cx.stop_propagation();
                    window.prevent_default();
                }
            }));
        let layout = layout
            .child(self.activity.render_announcements())
            .child(self.recording_announcements.clone())
            .children(top_bar)
            .child(shell);
        if chrome == ToolbarChrome::Client {
            chrome::framed(self.window_title_text(cx), layout, window)
        } else {
            layout.into_any_element()
        }
    }
}

#[cfg(test)]
pub const NO_TRAY_TEXT: &str =
    "Your desktop doesn't show tray icons. Recording controls are in this window.";
#[cfg(test)]
pub(crate) const TRAY_TIP: &str = "Drag BroScribe from Show hidden icons (^) to the taskbar.";

struct LaunchStatusIconPlace(StatusIconPlace);
impl gpui::Global for LaunchStatusIconPlace {}

pub fn remember_status_icon_place(place: StatusIconPlace, cx: &mut App) {
    cx.set_global(LaunchStatusIconPlace(place));
}

pub(crate) fn status_icon_place(cx: &App) -> StatusIconPlace {
    cx.try_global::<LaunchStatusIconPlace>().map_or_else(
        broscribe_platform_native::NativePlatform::status_icon_place,
        |place| place.0,
    )
}

fn tray_notice(
    place: StatusIconPlace,
    setup_complete: bool,
    data_dir: &std::path::Path,
    cx: &App,
) -> Option<TrayNoticeKind> {
    let kind = match place {
        StatusIconPlace::NotificationArea if setup_complete => TrayNoticeKind::TrayTip,
        StatusIconPlace::NoTrayHost => TrayNoticeKind::NoTray,
        _ => return None,
    };
    let already_seen = crate::ui_state::current(cx)
        .is_some_and(|state| state.seen_notices.iter().any(|id| id == kind.id()));
    (!already_seen && once::claim(data_dir, kind.id())).then_some(kind)
}

/// The window a launch that cannot start shows (an app opened from the
/// Finder has no visible stderr): what failed, the file or folder involved,
/// what to do, and Quit.
pub struct StartupErrorView {
    failure: StartupFailure,
    on_quit: Rc<dyn Fn(&mut App)>,
    retry_focus: gpui::FocusHandle,
    copied: bool,
}

impl StartupErrorView {
    pub fn new(failure: StartupFailure, on_quit: Rc<dyn Fn(&mut App)>, cx: &App) -> Self {
        Self {
            failure,
            on_quit,
            retry_focus: cx.focus_handle(),
            copied: false,
        }
    }

    pub fn failure(&self) -> &StartupFailure {
        &self.failure
    }

    pub fn copy_details(&self, cx: &mut App) {
        cx.write_to_clipboard(ClipboardItem::new_string(
            self.failure.support_report_in(i18n::locale(cx)),
        ));
    }

    pub fn quit(&self, cx: &mut App) {
        (self.on_quit)(cx);
    }
}

impl Render for StartupErrorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let locale = i18n::locale(cx);
        let failure_title = self.failure.title_in(locale);
        let failure_detail = self.failure.detail_in(locale);
        let failure_guidance = self.failure.guidance_in(locale);
        let path = self.failure.path.clone();
        let view = kit::scroll_y("startup-error")
            .key_context(keymap::STARTUP_ERROR)
            .text_role(TextRole::Body)
            .role(Role::Main)
            .aria_label(i18n::t(Key::StartupErrorAria, cx))
            .size_full()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        gpui::svg()
                            .path(assets::WAVEFORM)
                            .size(gpui::rems(1.25))
                            .text_color(theme.foreground),
                    )
                    .child(title("startup-error-title", failure_title)),
            )
            .child(
                // The note is a card on the window's desk.
                kit::card("startup-error-alert", cx)
                    .spoken(Role::Alert, format!("{failure_detail} {failure_guidance}"))
                    .child(text_line(
                        "startup-error-details",
                        Role::Label,
                        i18n::fmt(
                            Key::StartupErrorDetailsLine,
                            &[("detail", failure_detail)],
                            cx,
                        ),
                    ))
                    .child(text_line(
                        "startup-error-guidance",
                        Role::Label,
                        failure_guidance,
                    )),
            )
            .when_some(path.clone(), |el, path| {
                let display = path.display().to_string();
                el.child(
                    text_line(
                        "startup-error-location",
                        Role::Label,
                        i18n::fmt(Key::StartupErrorLocationLine, &[("path", &display)], cx),
                    )
                    .text_role(TextRole::Mono)
                    .font_family(theme.mono_font_family.clone()),
                )
            })
            .on_action(|_: &keymap::RetryStartup, _, cx| cx.restart())
            .on_action(cx.listener(|this, _: &keymap::QuitFailedStartup, _, cx| this.quit(cx)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .items_center()
                    .gap_3()
                    .child(
                        Button::new("startup-error-copy")
                            .label(i18n::t(Key::CommonCopyDetails, cx))
                            .outline()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.copy_details(cx);
                                this.copied = true;
                                cx.notify();
                            })),
                    )
                    .when_some(path, |el, path| {
                        let label = i18n::reveal_label(
                            broscribe_platform_native::NativePlatform::host_platform(),
                            cx,
                        );
                        el.child(
                            Button::new("startup-error-reveal")
                                .label(label)
                                .outline()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copied = false;
                                    cx.reveal_path(&path);
                                    cx.notify();
                                })),
                        )
                    })
                    .child(kit::confirm_actions(
                        Button::new("startup-error-quit")
                            .label(i18n::t(Key::CommonQuitBroscribe, cx))
                            .outline()
                            .on_click(cx.listener(|this, _, _, cx| this.quit(cx))),
                        Button::new("startup-error-retry")
                            .label(i18n::t(Key::CommonTryAgain, cx))
                            .track_focus(&self.retry_focus)
                            .map(|button| kit::primary(button, false, cx))
                            .on_click(|_, _, cx| cx.restart()),
                        cx,
                    )),
            )
            .when(self.copied, |view| {
                view.child(kit::status_line(
                    "startup-error-copied",
                    kit::StatusKind::Done,
                    i18n::t(Key::StartupErrorDetailsCopied, cx),
                    cx,
                ))
            });
        let title = i18n::t(Key::WindowStartupTitle, cx);
        sync_window_title(window, title);
        chrome::framed(title, view, window)
    }
}

/// Informational maintenance screen. No normal state, data inventory or
/// operational controls are mounted here.
struct MaintenanceView {
    data_dir: PathBuf,
    copied: bool,
}

impl Render for MaintenanceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let host = broscribe_platform_native::NativePlatform::host_platform();
        let command = crate::launch::MAINTENANCE_DISABLE_COMMAND;
        let folder_path = self.data_dir.display().to_string();
        let folder: SharedString =
            i18n::fmt(Key::MaintenanceDataFolder, &[("path", &folder_path)], cx).into();
        let view = kit::scroll_y("maintenance")
            .text_role(TextRole::Body)
            .role(Role::Main)
            .aria_label(i18n::t(Key::MaintenanceAria, cx))
            .size_full()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(title(
                "maintenance-heading",
                i18n::t(Key::MaintenanceHeading, cx),
            ))
            .child(
                // The note is a card on the window's desk.
                kit::card("maintenance-note", cx)
                    .gap_3()
                    .child(text_line(
                        "maintenance-summary",
                        Role::Label,
                        i18n::t(Key::MaintenanceSummary, cx),
                    ))
                    .child(
                        text_line("maintenance-folder", Role::Label, folder)
                            .text_role(TextRole::Mono),
                    )
                    .child(text_line(
                        "maintenance-resume",
                        Role::Label,
                        i18n::t(Key::MaintenanceResume, cx),
                    )),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        text_line("maintenance-command", Role::Label, command)
                            .text_role(TextRole::Mono)
                            .bg(cx.theme().muted)
                            .px_2()
                            .py_1(),
                    )
                    .child(
                        Button::new("maintenance-copy")
                            .label(i18n::t(Key::MaintenanceCopyCommand, cx))
                            .outline()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    command.to_owned(),
                                ));
                                this.copied = true;
                                cx.notify();
                            })),
                    ),
            )
            .when(self.copied, |view| {
                view.child(kit::status_line(
                    "maintenance-copied",
                    kit::StatusKind::Done,
                    i18n::t(Key::MaintenanceCommandCopied, cx),
                    cx,
                ))
            })
            .child(text_line(
                "maintenance-after",
                Role::Label,
                i18n::t(Key::MaintenanceAfter, cx),
            ))
            .child(
                Button::new("maintenance-quit")
                    .label(i18n::t(Key::CommonQuitBroscribe, cx))
                    .map(|button| kit::primary(button, false, cx))
                    .on_click(|_, _, cx| cx.quit()),
            );
        let title = windows::title_for(host, windows::maintenance_title_in(locale, host));
        sync_window_title(window, &title);
        chrome::framed(title, view, window)
    }
}

/// The title of the window a second launch shows when the running app
/// didn't come forward in tests (SHL-14).
#[cfg(test)]
pub const ALREADY_RUNNING_TITLE: &str = "BroScribe is already running";

/// What that window says in `locale`: where the running app's icon is, in the
/// platform's own words, or, on a Linux desktop without a tray, what to do
/// instead.
pub fn already_running_text_in(locale: i18n::Locale, place: StatusIconPlace) -> &'static str {
    let key = match place {
        StatusIconPlace::MenuBar => Key::AlreadyRunningMenuBar,
        StatusIconPlace::NotificationArea => Key::AlreadyRunningNotificationArea,
        StatusIconPlace::SystemTray => Key::AlreadyRunningSystemTray,
        StatusIconPlace::NoTrayHost => Key::AlreadyRunningNoTrayHost,
    };
    i18n::t_in(locale, key)
}

/// The notice a second launch shows when the single-instance handoff
/// failed: what happened and one Close button, which quits this launch.
pub struct AlreadyRunningView {
    place: StatusIconPlace,
    on_close: Rc<dyn Fn(&mut App)>,
}

impl AlreadyRunningView {
    pub fn close(&self, cx: &mut App) {
        (self.on_close)(cx);
    }
}

impl Render for AlreadyRunningView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let locale = i18n::locale(cx);
        let heading = i18n::t(Key::AlreadyRunningTitle, cx);
        let view = kit::scroll_y("already-running")
            .role(Role::Main)
            .aria_label(heading)
            .size_full()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .child(title("already-running-heading", heading))
            .child(kit::card("already-running-note", cx).child(text_line(
                "already-running-text",
                Role::Label,
                already_running_text_in(locale, self.place),
            )))
            .child(
                div().flex().justify_end().child(
                    Button::new("already-running-close")
                        .label(i18n::t(Key::CommonClose, cx))
                        .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                ),
            );
        sync_window_title(window, heading);
        chrome::framed(heading, view, window)
    }
}

/// Opens the notice a second launch shows when the running app didn't come
/// forward (480×240); `on_close` runs for its Close button.
pub fn open_already_running_window(
    place: StatusIconPlace,
    on_close: impl Fn(&mut App) + 'static,
    cx: &mut App,
) -> gpui::Result<WindowHandle<Root>> {
    let on_close: Rc<dyn Fn(&mut App)> = Rc::new(on_close);
    let title = i18n::t(Key::AlreadyRunningTitle, cx);
    let handle = cx.open_window_sync(
        fixed_window_options(title, windows::NOTICE_SIZE, windows::NOTICE_SIZE, cx),
        move |window, cx| {
            theme::follow_appearance(window, cx);
            let view = cx.new(|_| AlreadyRunningView { place, on_close });
            cx.new(|cx| {
                cx.observe_window_activation(window, |_, _, cx| {
                    crate::menu::window_activation_changed(cx)
                })
                .detach();
                Root::new(view, window, cx)
            })
        },
    )?;
    windows::track_regular_window(handle.window_id(), cx);
    Ok(handle)
}

pub(crate) fn sync_window_title(window: &mut Window, title: &str) {
    if window.window_title() != title {
        window.set_window_title(title);
    }
}

/// A launch window that remembers nothing: centred at `default`, at least
/// `min`.
fn fixed_window_options(
    title: &str,
    default: (f32, f32),
    min: (f32, f32),
    cx: &App,
) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            windows::px_size(default),
            cx,
        ))),
        window_min_size: Some(windows::px_size(min)),
        titlebar: Some(TitlebarOptions {
            title: Some(title.to_owned().into()),
            ..Default::default()
        }),
        ..crate::ui::assets::window_options(cx)
    }
}

/// Uses the same lightweight startup window as startup failures.
pub fn open_maintenance_window(
    data_dir: PathBuf,
    cx: &mut App,
) -> gpui::Result<WindowHandle<Root>> {
    let title = windows::maintenance_title_in(
        i18n::locale(cx),
        broscribe_platform_native::NativePlatform::host_platform(),
    );
    open_startup_window(
        &windows::title(title),
        move |_, cx| {
            cx.new(|_| MaintenanceView {
                data_dir,
                copied: false,
            })
        },
        cx,
    )
}

/// Opens the startup error window; `on_quit` runs for its Quit button.
pub fn open_startup_error_window(
    failure: StartupFailure,
    on_quit: impl Fn(&mut App) + 'static,
    cx: &mut App,
) -> gpui::Result<WindowHandle<Root>> {
    keymap::bind_startup_error(cx);
    let on_quit: Rc<dyn Fn(&mut App)> = Rc::new(on_quit);
    open_startup_window(
        i18n::t(Key::WindowStartupTitle, cx),
        move |window, cx| {
            cx.new(|cx| {
                let view = StartupErrorView::new(failure, on_quit, cx);
                view.retry_focus.focus(window, cx);
                view
            })
        },
        cx,
    )
}

fn open_startup_window<V: Render + 'static>(
    title: &str,
    view: impl FnOnce(&mut Window, &mut App) -> Entity<V> + 'static,
    cx: &mut App,
) -> gpui::Result<WindowHandle<Root>> {
    let handle = cx.open_window_sync(
        fixed_window_options(title, windows::STARTUP_SIZE, windows::STARTUP_MIN, cx),
        |window, cx| {
            theme::follow_appearance(window, cx);
            window.set_window_title(title);
            let view = view(window, cx);
            cx.new(|cx| {
                cx.observe_window_activation(window, |_, _, cx| {
                    crate::menu::window_activation_changed(cx)
                })
                .detach();
                Root::new(view, window, cx)
            })
        },
    )?;
    windows::track_regular_window(handle.window_id(), cx);
    Ok(handle)
}

/// Tracks open [`MainWindow`] instances so background notification delivery
/// knows whether the main window is open without borrowing window state.
#[derive(Default)]
pub(crate) struct MainWindowPresence {
    open: std::collections::HashSet<gpui::WindowId>,
}

struct GlobalMainWindowPresence(Entity<MainWindowPresence>);

impl gpui::Global for GlobalMainWindowPresence {}

pub(crate) fn main_window_presence(cx: &mut App) -> Entity<MainWindowPresence> {
    if let Some(global) = cx.try_global::<GlobalMainWindowPresence>() {
        return global.0.clone();
    }
    let entity = cx.new(|_| MainWindowPresence::default());
    cx.set_global(GlobalMainWindowPresence(entity.clone()));
    let tracked = entity.clone();
    cx.on_window_closed(move |cx, id| {
        tracked.update(cx, |presence, cx| {
            if presence.open.remove(&id) {
                cx.notify();
            }
        });
    })
    .detach();
    entity
}

pub(crate) fn main_window_is_open(cx: &App) -> bool {
    cx.try_global::<GlobalMainWindowPresence>()
        .is_some_and(|global| !global.0.read(cx).open.is_empty())
}

fn register_main_window(window: &Window, cx: &mut App) {
    let id = window.window_handle().window_id();
    let entity = main_window_presence(cx);
    entity.update(cx, |presence, cx| {
        if presence.open.insert(id) {
            cx.notify();
        }
    });
}

/// Opens the main window (wrapped in gpui-component's [`Root`], which hosts
/// dialogs and sheets).
///
/// It opens where it was left when that is still on a present display
/// (SHL-39), otherwise centred at [`windows::main_default_size`]; it can't
/// be made smaller than [`windows::MAIN_MIN`] (SHL-11).
pub fn open_main_window(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<WindowHandle<Root>> {
    open_main_window_with_focus(state, deps, true, cx)
}

pub fn open_main_window_at_login(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<WindowHandle<Root>> {
    open_main_window_with_focus(state, deps, false, cx)
}

fn open_main_window_with_focus(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    focus: bool,
    cx: &mut App,
) -> gpui::Result<WindowHandle<Root>> {
    let main_state = state.clone();
    let main_deps = deps.clone();
    let mut options = main_window_options(cx);
    options.focus = focus;
    let handle = cx.open_window_sync(options, |window, cx| {
        theme::follow_appearance(window, cx);
        let view = cx.new(|cx| MainWindow::new(main_state, main_deps, window, cx));
        let close_view = view.downgrade();
        windows::register_close_guard(window, cx, move |window, cx| {
            crate::views::people::prepare_to_close(window, cx)
                && close_view
                    .update(cx, |main, cx| {
                        main.should_close_settings(window, cx) && main.should_close_live(window, cx)
                    })
                    .unwrap_or(true)
        });
        if focus {
            let view = view.downgrade();
            window.on_next_frame(move |window, cx| {
                let _ = view.update(cx, |view, cx| {
                    if !view.settings_open {
                        view.focus_on_open(window, cx);
                    }
                    view.sync_import_dialog(window, cx);
                });
            });
        }
        cx.new(|cx| Root::new(view, window, cx))
    })?;
    if let Ok(Some(view)) = handle.read_with(cx, |root, _| {
        root.view().clone().downcast::<MainWindow>().ok()
    }) {
        settings_window::register_main_window(handle, view.downgrade(), cx);
    }
    windows::track_regular_window(handle.window_id(), cx);
    let first_launch =
        crate::ui_state::current(cx).is_none() || crate::ui_state::claim_notice("first-launch", cx);
    if first_launch && setup::should_show_first_run(state.read(cx).config()) {
        let result = if focus {
            setup_window::show(state, deps, cx)
        } else {
            setup_window::show_unfocused(state, deps, cx)
        };
        if let Err(error) = result {
            tracing::error!(%error, "cannot open the setup assistant");
        }
    }
    Ok(handle)
}

pub fn show_setup_window(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<()> {
    setup_window::show(state, deps, cx).map(|_| ())
}

pub fn show_agent_setup_window(
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) -> gpui::Result<()> {
    setup_window::show(state, deps, cx)?;
    setup_window::request_step(setup::Step::Permissions, cx);
    Ok(())
}

/// Where and how the main window opens.
fn main_window_options(cx: &App) -> WindowOptions {
    let unified = broscribe_platform_native::NativePlatform::host_platform() == HostPlatform::MacOs;
    let (window_bounds, display_id) = match crate::ui_state::main_window_bounds(cx) {
        Some((bounds, display)) => (bounds, Some(display)),
        None => (
            WindowBounds::Windowed(Bounds::centered(
                None,
                windows::main_default_size_here(cx),
                cx,
            )),
            None,
        ),
    };
    WindowOptions {
        window_bounds: Some(window_bounds),
        display_id,
        window_min_size: Some(windows::px_size(windows::MAIN_MIN)),
        app_owns_titlebar_drag: unified,
        titlebar: Some(TitlebarOptions {
            title: Some(windows::title(i18n::t(Key::NavMeetings, cx)).into()),
            appears_transparent: unified,
            traffic_light_position: unified.then(|| gpui::point(px(20.), px(18.))),
        }),
        ..crate::ui::assets::window_options(cx)
    }
}

fn activate_existing(existing: WindowHandle<Root>, cx: &mut App) -> bool {
    if gpui::AnyWindowHandle::from(existing)
        .update(cx, |_, window, _| window.activate_window())
        .is_ok()
    {
        return true;
    }
    if cx
        .windows()
        .into_iter()
        .any(|live| live.window_id() == existing.window_id())
    {
        cx.defer(move |cx| {
            let _ = gpui::AnyWindowHandle::from(existing)
                .update(cx, |_, window, _| window.activate_window());
        });
        return true;
    }
    false
}

/// Brings the main window forward, reopening it if the user closed it. A
/// deliberate open: an accessory launch gets its Dock icon first (SHL-15).
pub fn show_main_window(
    window: &mut Option<WindowHandle<Root>>,
    state: &Entity<AppState>,
    deps: &SetupDeps,
    cx: &mut App,
) {
    windows::activate_for_regular_window(cx);
    if window.is_none()
        && let Some(existing) = settings_window::live_main_window(cx)
        && activate_existing(existing, cx)
    {
        *window = Some(existing);
        return;
    }
    let reused = window.as_ref().is_some_and(|w| activate_existing(*w, cx));
    if !reused {
        match open_main_window(state, deps, cx) {
            Ok(handle) => *window = Some(handle),
            Err(e) => {
                tracing::error!("cannot open the main window: {e}");
                windows::settle_presence(cx);
            }
        }
    }
}

pub fn focus_main_content(main: WindowHandle<Root>, cx: &mut App) {
    cx.defer(move |cx| {
        let _ = main.update(cx, |root, window, cx| {
            if let Ok(view) = root.view().clone().downcast::<MainWindow>() {
                view.update(cx, |view, cx| view.focus_on_open(window, cx));
            }
        });
    });
}

pub fn main_window_command(
    main: WindowHandle<Root>,
    command: crate::menu::AppCommand,
    cx: &mut App,
) {
    use crate::menu::AppCommand;
    cx.defer(move |cx| {
        let _ = gpui::AnyWindowHandle::from(main).update(cx, |root, window, cx| {
            let Ok(root) = root.downcast::<Root>() else {
                return;
            };
            if window.has_active_dialog(cx) {
                return;
            }
            let Ok(view) = root.read(cx).view().clone().downcast::<MainWindow>() else {
                return;
            };
            view.update(cx, |this, cx| match command {
                AppCommand::Search => {
                    this.leave_settings_then(PendingLeaveAction::Search, window, cx);
                }
                AppCommand::Import { folder } => {
                    this.leave_settings_then(PendingLeaveAction::Import { folder }, window, cx);
                }
                AppCommand::Today
                | AppCommand::Library
                | AppCommand::ReviewQueue
                | AppCommand::ActionItems
                | AppCommand::People => {
                    let place = match command {
                        AppCommand::Today => SidebarPlace::Today,
                        AppCommand::Library => SidebarPlace::Meetings,
                        AppCommand::ReviewQueue => SidebarPlace::Review,
                        AppCommand::ActionItems => SidebarPlace::Actions,
                        _ => SidebarPlace::People,
                    };
                    if this.settings_open {
                        this.leave_settings_then(
                            PendingLeaveAction::Section {
                                index: place as usize,
                                arrow: false,
                                focus_place: Some(place),
                            },
                            window,
                            cx,
                        );
                        return;
                    }
                    this.choose_section(place as usize, false, window, cx);
                    this.sync_route(window, cx);
                    this.schedule_command_place_focus(place, window, cx);
                }
                _ => {}
            });
        });
    });
}

/// Installs the platform [`Announcer`] used to speak live `Status` and `Alert`
/// changes per window (Q1 Option B), and the [`Root`] plugin that marks every
/// draw of every window opened afterwards. Call it before opening windows.
pub fn install_announcer(announcer: Arc<dyn Announcer>, cx: &mut App) {
    cx.set_global(live_announcer::LiveAnnouncer::new(announcer));
    gpui::base::Root::register_plugin::<live_announcer::LiveFrame>(cx, |_, _| {
        live_announcer::LiveFrame
    });
}

/// Speaks the live nodes that changed between two draws of a window.
///
/// Each draw of a window is one comparison: the `Status` and `Alert` nodes
/// drawn in it against those drawn in the window's previous draw. A node
/// whose text is new or changed is announced once; a node that is no longer
/// drawn is forgotten, so the same text appearing again is announced again.
/// The first draw of a window is its baseline and announces nothing.
///
/// Every window opened through [`Root`] after [`install_announcer`] draws a
/// zero-size frame marker (the `LiveFrame` root plugin), so a draw with no
/// live node at all still counts: it clears the previous nodes, and a window
/// whose first draws had none announces its first alert. Nothing here
/// notifies a view or requests a frame; it only follows draws that happen
/// anyway. A window without the marker (a test window not wrapped in `Root`)
/// is compared only on the draws that contain a live node.
///
/// Nodes are keyed by their probe's [`GlobalElementId`], the path of every
/// identified ancestor (views included), so two live nodes sharing a local id
/// under different identified parents keep separate entries. Limits: two live
/// nodes with the same id under the same identified parent share one entry
/// (GPUI's accessibility tree rejects that case too; tests assert, and the
/// app logs a warning, when their words differ in one draw); a node whose id
/// path
/// changes (an index-based id that shifts) counts as a new node; and a node
/// that is not drawn in a draw (scrolled out of a `list`, or inside a
/// `.cached()` view that was reused) counts as gone, so it is announced again
/// when it is next drawn.
mod live_announcer {
    use gpui::BorrowAppContext as _;

    use super::*;

    /// One live node as drawn: its key, priority and text.
    type LiveNode = (GlobalElementId, AnnouncementPriority, SharedString);

    #[derive(Default)]
    struct WindowLiveState {
        /// The window was compared once: later draws announce changes.
        initialized: bool,
        /// Each live node's text as of the window's last comparison.
        previous: HashMap<GlobalElementId, SharedString>,
        /// The live nodes drawn since the last comparison.
        current: Vec<LiveNode>,
        flush_scheduled: bool,
    }

    pub(super) struct LiveAnnouncer {
        announcer: Arc<dyn Announcer>,
        windows: HashMap<WindowId, WindowLiveState>,
    }

    impl Global for LiveAnnouncer {}

    impl LiveAnnouncer {
        pub(super) fn new(announcer: Arc<dyn Announcer>) -> Self {
            Self {
                announcer,
                windows: HashMap::new(),
            }
        }
    }

    /// The [`Root`] plugin whose overlay draws a [`LiveMarker::Frame`] in
    /// every draw of its window.
    pub(super) struct LiveFrame;

    impl Render for LiveFrame {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            LiveMarker::Frame
        }
    }

    impl gpui::base::RootPlugin for LiveFrame {}

    /// A zero-size element that records, while it is prepainted, either one
    /// draw of its window or one live node's text in that draw.
    pub(super) enum LiveMarker {
        Frame,
        Node {
            priority: AnnouncementPriority,
            text: SharedString,
        },
    }

    impl LiveMarker {
        pub(super) fn node(priority: AnnouncementPriority, text: SharedString) -> Self {
            Self::Node { priority, text }
        }
    }

    impl Element for LiveMarker {
        type RequestLayoutState = ();
        type PrepaintState = ();

        /// A node's probe is identified so its global id, under the live
        /// element's own id, keys it.
        fn id(&self) -> Option<ElementId> {
            match self {
                Self::Frame => None,
                Self::Node { .. } => Some("live-region".into()),
            }
        }

        fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
            None
        }

        fn request_layout(
            &mut self,
            _id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            window: &mut Window,
            cx: &mut App,
        ) -> (LayoutId, Self::RequestLayoutState) {
            let style = Style {
                position: Position::Absolute,
                size: size(px(0.).into(), px(0.).into()),
                ..Default::default()
            };
            (window.request_layout(style, [], cx), ())
        }

        fn prepaint(
            &mut self,
            id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            _bounds: Bounds<Pixels>,
            _request_layout: &mut Self::RequestLayoutState,
            window: &mut Window,
            cx: &mut App,
        ) -> Self::PrepaintState {
            let node = match self {
                Self::Frame => None,
                Self::Node { priority, text } => id.map(|id| (id.clone(), *priority, text.clone())),
            };
            record(window.window_handle().window_id(), node, cx);
        }

        fn paint(
            &mut self,
            _id: Option<&GlobalElementId>,
            _inspector_id: Option<&InspectorElementId>,
            _bounds: Bounds<Pixels>,
            _request_layout: &mut Self::RequestLayoutState,
            _prepaint: &mut Self::PrepaintState,
            _window: &mut Window,
            _cx: &mut App,
        ) {
        }
    }

    /// Records one draw of `window_id` (and, for a probe, its live node) and
    /// schedules that draw's comparison for after it.
    fn record(window_id: WindowId, node: Option<LiveNode>, cx: &mut App) {
        if !cx.has_global::<LiveAnnouncer>() {
            return;
        }
        let schedule = cx.update_global::<LiveAnnouncer, bool>(|state, _| {
            let entry = state.windows.entry(window_id).or_default();
            entry.current.extend(node);
            if entry.flush_scheduled {
                false
            } else {
                entry.flush_scheduled = true;
                true
            }
        });
        if schedule {
            cx.defer(move |cx| flush_window(window_id, cx));
        }
    }

    type PendingAnnouncements = (
        Arc<dyn Announcer>,
        Vec<(SharedString, AnnouncementPriority)>,
    );

    fn flush_window(window_id: WindowId, cx: &mut App) {
        if !cx.has_global::<LiveAnnouncer>() {
            return;
        }
        let open_windows: Vec<WindowId> = cx.windows().into_iter().map(|w| w.window_id()).collect();
        let to_announce: Option<PendingAnnouncements> =
            cx.update_global::<LiveAnnouncer, _>(|state, _| {
                state.windows.retain(|id, _| open_windows.contains(id));
                let entry = state.windows.get_mut(&window_id)?;
                entry.flush_scheduled = false;
                let current = std::mem::take(&mut entry.current);
                let mut next: HashMap<GlobalElementId, SharedString> =
                    HashMap::with_capacity(current.len());
                let mut announcements = Vec::new();
                // One key, one text per draw. Two live nodes with one local
                // id under one identified parent share a key; with different
                // words, every draw would speak both (the later one wins the
                // entry), so they need distinct ids. The same node recorded
                // twice with the same words is fine. Tests assert it; the
                // app only logs it (the element path, never the words), so
                // a debug build never panics in a draw.
                let mut drawn = HashMap::with_capacity(current.len());
                for (id, _, text) in &current {
                    let clash = drawn
                        .insert(id, text)
                        .is_some_and(|earlier| earlier != text);
                    #[cfg(test)]
                    debug_assert!(
                        !clash,
                        "two live nodes share {id:?} with different text in one draw"
                    );
                    #[cfg(not(test))]
                    if clash {
                        tracing::warn!(
                            "two live nodes share {id:?} with different text in one draw"
                        );
                    }
                }
                if entry.initialized {
                    for (id, priority, text) in current {
                        let unchanged = entry.previous.get(&id) == Some(&text);
                        let duplicate_in_frame = next.get(&id) == Some(&text);
                        if !unchanged && !duplicate_in_frame && !text.trim().is_empty() {
                            announcements.push((text.clone(), priority));
                        }
                        next.insert(id, text);
                    }
                } else {
                    for (id, _, text) in current {
                        next.insert(id, text);
                    }
                    entry.initialized = true;
                }
                entry.previous = next;
                Some((state.announcer.clone(), announcements))
            });
        if let Some((announcer, announcements)) = to_announce {
            for (text, priority) in announcements {
                announcer.announce(&text, priority);
            }
        }
    }
}

/// Gives an element its accessible role and the name assistive technology
/// reads for it; the spoken text may differ from what the element shows.
///
/// Name rule: a `Role::Label` carries its text as its `value` only (it is
/// static text: AT-SPI and UI Automation name it from its value, and macOS
/// reads it as AXValue, so a label as well would be read twice); every
/// other role (heading, status, alert, note, …) carries it as its `label`
/// only, which is all those roles are named from.
///
/// Live rule (ACC-01): `Role::Status` sets `Live::Polite` and `Role::Alert`
/// sets `Live::Assertive`; no other role is live. Changes to a live node's
/// text between draws of a window are also forwarded to the platform
/// [`Announcer`] (macOS posts `NSAccessibilityAnnouncementRequested`, while
/// Windows and Linux rely on AccessKit's live-region events); see
/// `live_announcer` for how nodes are compared and its limits.
///
/// GPUI writes a node only for an element with both an ID and a role, so
/// this is for identified elements (a live one needs a non-empty ID); never
/// override the role afterwards.
pub(crate) trait Spoken: StatefulInteractiveElement + ParentElement {
    fn spoken(mut self, role: Role, text: impl Into<SharedString>) -> Self {
        let text = text.into();
        debug_assert!(
            !matches!(role, Role::Status | Role::Alert)
                || self
                    .interactivity()
                    .element_id
                    .as_ref()
                    .is_some_and(|id| !id.to_string().is_empty()),
            "a live {role:?} node needs a non-empty element id"
        );
        let element = self.role(role);
        #[cfg(test)]
        let element = spoken_log::record(element, role, &text);
        let element = match role {
            Role::Status => element.aria_live(gpui::accesskit::Live::Polite),
            Role::Alert => element.aria_live(gpui::accesskit::Live::Assertive),
            _ => element,
        };
        let element = if role == Role::Label {
            element.aria_value(text.clone())
        } else {
            element.aria_label(text.clone())
        };
        match role {
            Role::Status => element.child(live_announcer::LiveMarker::node(
                AnnouncementPriority::Medium,
                text,
            )),
            Role::Alert => element.child(live_announcer::LiveMarker::node(
                AnnouncementPriority::High,
                text,
            )),
            _ => element,
        }
    }
}

impl<E: StatefulInteractiveElement + ParentElement> Spoken for E {}

/// A line of text exposed as itself: `role` named by exactly the text shown.
pub(crate) fn text_line(
    id: impl Into<ElementId>,
    role: Role,
    text: impl Into<SharedString>,
) -> Stateful<Div> {
    let text = text.into();
    div().id(id).spoken(role, text.clone()).child(text)
}

/// A non-live timer (`Role::Timer`) with a stable accessible name (`label`),
/// a changing accessible value (`spoken_value`, e.g. `"8 seconds"`), and
/// visible `shown` text (e.g. `"Saving in 8 s"`). Never live (ACC-18).
pub(crate) fn timer_line(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    spoken_value: impl Into<SharedString>,
    shown: impl Into<SharedString>,
) -> Stateful<Div> {
    let label = label.into();
    let spoken_value = spoken_value.into();
    let shown = shown.into();
    let element = tabular(div())
        .id(id)
        .role(Role::Timer)
        .aria_label(label)
        .child(shown);
    let element = if broscribe_platform_native::NativePlatform::timer_value_uses_description() {
        element.aria_description(spoken_value.clone())
    } else {
        element.aria_value(spoken_value.clone())
    };
    #[cfg(test)]
    let element = spoken_log::record(element, Role::Timer, &spoken_value);
    element
}

pub use format::format_clock;

/// A level-two section heading named by its text.
pub(crate) fn heading(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div> {
    heading_at(id, text, 2, TextRole::Section)
}

/// An in-section heading, in the smaller Label style.
pub(crate) fn subheading(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div> {
    heading_at(id, text, 3, TextRole::Label)
}

fn heading_at(
    id: impl Into<ElementId>,
    text: impl Into<SharedString>,
    level: usize,
    text_role: TextRole,
) -> Stateful<Div> {
    text_line(id, Role::Heading, text)
        .aria_level(level)
        .text_role(text_role)
}

/// A page or window title: a [`heading`] in the display family (Manrope
/// SemiBold) at the largest text size, one per view.
pub(crate) fn title(id: impl Into<ElementId>, text: impl Into<SharedString>) -> Stateful<Div> {
    heading_at(id, text, 1, TextRole::Title)
}

/// What assistive technology gets for `element`, through GPUI's own node
/// writer: its ID, its role and the name it is read by (the `value` of a
/// `Role::Label`, the `label` of every other role); `None` when it gets no
/// node (no ID or no role).
#[cfg(test)]
pub(crate) fn a11y_name<E: gpui::Element>(element: &E) -> Option<(String, Role, String)> {
    let (id, node) = a11y_written(element)?;
    let name = if node.role() == Role::Label {
        node.value()
    } else {
        node.label()
    };
    Some((id, node.role(), name.unwrap_or_default().to_owned()))
}

/// The description GPUI writes for `element` (empty when none). Only the
/// update tests read it.
#[cfg(test)]
pub(crate) fn a11y_description<E: gpui::Element>(element: &E) -> String {
    a11y_written(element)
        .and_then(|(_, node)| node.description().map(str::to_owned))
        .unwrap_or_default()
}

#[cfg(test)]
fn a11y_written<E: gpui::Element>(element: &E) -> Option<(String, gpui::accesskit::Node)> {
    let role = gpui::Element::a11y_role(element)?;
    let id = gpui::Element::id(element)?;
    let mut node = gpui::accesskit::Node::new(role);
    gpui::Element::write_a11y_info(element, &mut node);
    Some((id.to_string(), node))
}

/// A window's accessibility tree as GPUI's node writer built it for its
/// last frame, read through `Window::debug_a11y_tree_json` after
/// `Window::activate_a11y_for_tests` (test windows connect no assistive
/// technology, so they build no tree otherwise). Unlike [`spoken_log`] it
/// holds every node, `.role().aria_label()` ones and gpui-component's
/// included, with its parent.
#[cfg(test)]
pub(crate) mod a11y_tree {
    use gpui::Window;

    /// One node: the element that wrote it, its role (`Debug` of
    /// `accesskit::Role`), the name it is read by and its parent.
    #[derive(Clone, Debug)]
    pub(crate) struct Node {
        pub element_id: Option<String>,
        pub role: String,
        /// Its `label`, else its `value` (a `Role::Label`'s text), else
        /// empty.
        pub name: String,
        pub description: String,
        pub level: Option<u64>,
        /// The actions it supports (`Debug` of `accesskit::Action`).
        pub actions: Vec<String>,
        /// Its place in its set as handed to AccessKit (from 0), and the
        /// set's size.
        pub position_in_set: Option<u64>,
        pub size_of_set: Option<u64>,
        pub parent: Option<usize>,
        pub children: Vec<usize>,
    }

    pub(crate) struct Tree {
        pub nodes: Vec<Node>,
    }

    /// An element ID as the dump writes it (`Name("tag")`,
    /// `NamedInteger("tag", 0)`) as the app writes it (`tag`, `tag-0`).
    fn shown_id(debug: &str) -> String {
        let quoted = |s: &str| s.trim().trim_matches('"').to_owned();
        if let Some(inner) = debug
            .strip_prefix("Name(")
            .and_then(|s| s.strip_suffix(')'))
        {
            quoted(inner)
        } else if let Some(inner) = debug
            .strip_prefix("NamedInteger(")
            .and_then(|s| s.strip_suffix(')'))
            && let Some((name, ix)) = inner.rsplit_once(',')
        {
            format!("{}-{}", quoted(name), ix.trim())
        } else if let Some(inner) = debug
            .strip_prefix("Integer(")
            .and_then(|s| s.strip_suffix(')'))
        {
            inner.to_owned()
        } else {
            debug.to_owned()
        }
    }

    /// Draws `window` with its accessibility tree built and reads the tree.
    pub(crate) fn draw_and_read(window: &mut Window, cx: &mut gpui::App) -> Tree {
        window.activate_a11y_for_tests();
        window.draw(cx).clear(cx);
        let json = window
            .debug_a11y_tree_json()
            .expect("the frame built an accessibility tree");
        Tree::parse(&json)
    }

    impl Tree {
        pub(crate) fn assert_button_label(&self, id: &str, visible_label: &str) -> &Node {
            let node = &self.nodes[self.find(id)];
            assert_eq!(node.role, "Button", "{id}");
            assert!(
                node.name
                    .to_lowercase()
                    .contains(&visible_label.to_lowercase()),
                "{id}: accessible name {:?} must include the visible label {visible_label:?}",
                node.name
            );
            node
        }

        pub(crate) fn assert_title(&self, expected: &str) {
            let titles: Vec<_> = self
                .nodes
                .iter()
                .filter(|node| node.level == Some(1))
                .map(|node| (node.role.as_str(), node.element_id.as_deref()))
                .collect();
            assert_eq!(titles, [("Heading", Some(expected))]);
        }

        pub(crate) fn assert_heading(&self, id: &str, level: u64) {
            let node = &self.nodes[self.find(id)];
            assert_eq!(node.role, "Heading");
            assert_eq!(node.level, Some(level), "{id}");
            assert!(!node.name.is_empty(), "{id}");
        }

        fn parse(json: &str) -> Self {
            let value: serde_json::Value = serde_json::from_str(json).expect("tree JSON");
            let map = value["nodes"].as_object().expect("nodes");
            let keys: Vec<&String> = map.keys().collect();
            let index = |key: &str| keys.iter().position(|k| *k == key);
            let mut nodes: Vec<Node> = map
                .values()
                .map(|node| {
                    let aria = &node["aria"];
                    let text = |field: &str| aria[field].as_str().unwrap_or_default().to_owned();
                    let label = text("label");
                    Node {
                        element_id: node["element_id"].as_str().map(shown_id),
                        role: text("role"),
                        name: if label.is_empty() {
                            text("value")
                        } else {
                            label
                        },
                        description: text("description"),
                        level: aria["level"].as_u64(),
                        actions: aria["on_action"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|action| action.as_str().map(str::to_owned))
                            .collect(),
                        position_in_set: aria["position_in_set"].as_u64(),
                        size_of_set: aria["size_of_set"].as_u64(),
                        parent: None,
                        children: Vec::new(),
                    }
                })
                .collect();
            for (ix, node) in map.values().enumerate() {
                for child in node["children"].as_array().into_iter().flatten() {
                    let child = index(child.as_str().expect("child key")).expect("child node");
                    nodes[child].parent = Some(ix);
                    nodes[ix].children.push(child);
                }
            }
            Self { nodes }
        }

        /// The nodes written by the element `id` (several when views
        /// repeat an ID).
        pub(crate) fn all(&self, id: &str) -> Vec<usize> {
            (0..self.nodes.len())
                .filter(|&ix| self.nodes[ix].element_id.as_deref() == Some(id))
                .collect()
        }

        /// The set the container `id` owns, as a screen reader on Linux or
        /// Windows hears it: AccessKit's adapters add 1 to an item's
        /// position and read the set's size from the container. The
        /// container has `count`; every item under it is at a place from 0
        /// below `count`, no two alike; the drawn ones are `drawn`
        /// (`None`: all of them, `0..count`).
        pub(crate) fn assert_set(&self, id: &str, count: u64, drawn: Option<std::ops::Range<u64>>) {
            let list = self.find(id);
            assert_eq!(
                self.nodes[list].size_of_set,
                Some(count),
                "{id}: the set's size"
            );
            let mut places: Vec<u64> = self
                .subtree(list)
                .into_iter()
                .filter(|&ix| ix != list)
                .filter_map(|ix| self.nodes[ix].position_in_set)
                .collect();
            places.sort_unstable();
            let expected: Vec<u64> = drawn.unwrap_or(0..count).collect();
            assert_eq!(places, expected, "{id}: the items' places, from 0");
        }

        /// The open menu named `name` as a screen reader hears it, and its
        /// commands' names in order (round 16). Every open menu is named;
        /// this one's commands are named, placed from 0 in order, and the
        /// menu has their count; a line between groups is a separator,
        /// (AccessKit's `Splitter`, read as a separator on Linux and
        /// Windows), never a command with no name. A submenu is its own menu.
        pub(crate) fn assert_menu(&self, name: &str) -> Vec<String> {
            const ITEMS: &[&str] = &["MenuItem", "MenuItemCheckBox", "MenuItemRadio"];
            let menus: Vec<usize> = (0..self.nodes.len())
                .filter(|&ix| self.nodes[ix].role == "Menu")
                .collect();
            for &menu in &menus {
                assert!(
                    !self.nodes[menu].name.trim().is_empty(),
                    "an open menu has no accessible name: {self:?}"
                );
            }
            let menu = *menus
                .iter()
                .find(|&&menu| self.nodes[menu].name == name)
                .unwrap_or_else(|| {
                    let names: Vec<_> = menus.iter().map(|&m| &self.nodes[m].name).collect();
                    panic!("no open menu named {name:?}; open menus: {names:?}")
                });
            // The menu's own entries in reading order, not a submenu's.
            let mut entries = Vec::new();
            let mut stack: Vec<usize> = self.nodes[menu].children.iter().rev().copied().collect();
            while let Some(ix) = stack.pop() {
                let node = &self.nodes[ix];
                if ITEMS.contains(&node.role.as_str()) || node.role == "Splitter" {
                    entries.push(ix);
                } else if node.role != "Menu" {
                    stack.extend(node.children.iter().rev());
                }
            }
            let items: Vec<usize> = entries
                .iter()
                .copied()
                .filter(|&ix| ITEMS.contains(&self.nodes[ix].role.as_str()))
                .collect();
            let count = items.len() as u64;
            assert_eq!(
                self.nodes[menu].size_of_set,
                Some(count),
                "menu {name:?}: the menu holds its commands' count"
            );
            for (place, &ix) in items.iter().enumerate() {
                let node = &self.nodes[ix];
                assert!(
                    !node.name.trim().is_empty(),
                    "menu {name:?}: command {place} has no accessible name ({:?})",
                    node.element_id
                );
                assert_eq!(
                    node.position_in_set,
                    Some(place as u64),
                    "menu {name:?}: {:?} is placed from 0 in order",
                    node.name
                );
            }
            for &ix in &menus {
                for n in self.subtree(ix) {
                    let node = &self.nodes[n];
                    assert!(
                        !(ITEMS.contains(&node.role.as_str()) && node.name.trim().is_empty()),
                        "menu {:?}: a {} with no name ({:?}): a line between groups is a separator (AccessKit Splitter)",
                        self.nodes[ix].name,
                        node.role,
                        node.element_id
                    );
                }
            }
            items
                .into_iter()
                .map(|ix| self.nodes[ix].name.clone())
                .collect()
        }

        /// The one node written by the element `id`.
        pub(crate) fn find(&self, id: &str) -> usize {
            match self.all(id).as_slice() {
                [ix] => *ix,
                found => panic!("{} nodes {id}: {self:?}", found.len()),
            }
        }

        /// `(role, name)` of node `ix`.
        pub(crate) fn read(&self, ix: usize) -> (&str, &str) {
            (&self.nodes[ix].role, &self.nodes[ix].name)
        }

        pub(crate) fn parent(&self, ix: usize) -> Option<usize> {
            self.nodes[ix].parent
        }

        /// Node `ix` and every node below it.
        pub(crate) fn subtree(&self, ix: usize) -> Vec<usize> {
            (0..self.nodes.len())
                .filter(|&n| {
                    std::iter::successors(Some(n), |&a| self.nodes[a].parent).any(|a| a == ix)
                })
                .collect()
        }

        /// Nodes under `ix` (not `ix` itself) that have no name. A text
        /// field's own text run is its value and is empty while the field
        /// is; the field is named.
        pub(crate) fn unnamed_under(&self, ix: usize) -> Vec<&Node> {
            self.subtree(ix)
                .into_iter()
                .filter(|&n| n != ix)
                .map(|n| &self.nodes[n])
                .filter(|n| n.name.trim().is_empty())
                .filter(|n| {
                    !(n.role == "TextRun"
                        && n.parent.is_some_and(|p| self.nodes[p].role == "TextInput"))
                })
                .collect()
        }

        /// `(node, ancestor)` pairs under `ix` where a node has the name of
        /// one of the nodes it sits in, which assistive technology would
        /// read twice.
        pub(crate) fn names_repeated_from_ancestors(&self, ix: usize) -> Vec<(&Node, &Node)> {
            let mut out = Vec::new();
            for n in self.subtree(ix) {
                let node = &self.nodes[n];
                if node.name.trim().is_empty() {
                    continue;
                }
                let ancestors = std::iter::successors(node.parent, |&a| self.nodes[a].parent);
                for a in ancestors {
                    if self.nodes[a].name == node.name {
                        out.push((node, &self.nodes[a]));
                    }
                }
            }
            out
        }
    }

    /// The tree in reading order, one indented line per node.
    impl std::fmt::Debug for Tree {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            writeln!(f)?;
            let mut stack: Vec<(usize, usize)> = (0..self.nodes.len())
                .rev()
                .filter(|&ix| self.nodes[ix].parent.is_none())
                .map(|ix| (ix, 0))
                .collect();
            while let Some((ix, depth)) = stack.pop() {
                let node = &self.nodes[ix];
                writeln!(
                    f,
                    "{:indent$}{} {} {:?}",
                    "",
                    node.role,
                    node.element_id.as_deref().unwrap_or("-"),
                    node.name,
                    indent = depth * 2
                )?;
                stack.extend(node.children.iter().rev().map(|&c| (c, depth + 1)));
            }
            Ok(())
        }
    }
}

/// Test-only record of the nodes [`Spoken::spoken`] names while a view
/// builds its elements, so a whole render can be checked for what
/// assistive technology hears (test windows build no accessibility tree).
#[cfg(test)]
pub(crate) mod spoken_log {
    use std::cell::RefCell;

    use gpui::{InteractiveElement, Role, SharedString};

    /// One named node: its ID, role and name.
    pub(crate) type Spoken = (String, Role, String);

    thread_local! {
        static LOG: RefCell<Option<Vec<Spoken>>> = const { RefCell::new(None) };
    }

    pub(super) fn record<E: InteractiveElement>(
        mut element: E,
        role: Role,
        text: &SharedString,
    ) -> E {
        let id = element
            .interactivity()
            .element_id
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_default();
        LOG.with(|log| {
            if let Some(log) = log.borrow_mut().as_mut() {
                log.push((id, role, text.to_string()));
            }
        });
        element
    }

    /// Runs `build` and returns what it built with every node it named.
    pub(crate) fn while_building<R>(build: impl FnOnce() -> R) -> (R, Vec<Spoken>) {
        LOG.with(|log| *log.borrow_mut() = Some(Vec::new()));
        let built = build();
        let named = LOG.with(|log| log.borrow_mut().take()).unwrap_or_default();
        (built, named)
    }

    /// Checks that every node in `named` has an ID and a name, that no two
    /// share an ID, so each text is addressed by its own stable node, and
    /// that no two carry the same text (U08's rule), so none nests a node
    /// with its own words.
    ///
    /// The one exception is a field repeated across rows. `rows` lists the
    /// render's row fields as ID patterns, each a fixed start, the row key
    /// and a fixed end (which may be empty). The row key is `*`, any
    /// non-empty key (`provider-state-*`, `template-*-state`), or the
    /// render's whole row keys listed in braces
    /// (`provider-state-{synthetic|synthetic-agent}`); any other pattern
    /// fails the check. Two nodes may carry the same text only when they
    /// have the same role and one pattern matches both IDs with different
    /// row keys: `provider-state-remote` and `provider-state-synthetic-agent`
    /// may both read "off". As `*` can't tell a row key with `-` parts from
    /// a row key followed by another field, under `*` neither ID may extend
    /// the other with a `-` part (`calendar-google` and
    /// `calendar-google-heading`, even under `calendar-*`); listed keys are
    /// whole, so `provider-state-synthetic` and
    /// `provider-state-synthetic-agent` may share a text under
    /// `provider-state-{synthetic|synthetic-agent}`. Two fields of one row
    /// (`template-1-name`, `template-1-description`), IDs that match no
    /// pattern (`settings-mic-title`, `settings-retention-note`), an empty
    /// row key and nodes of different roles never may.
    // Node names and IDs can include account data. Report the caller and
    // positions in the render instead of writing that data to test logs.
    #[track_caller]
    pub(crate) fn assert_distinct(named: &[Spoken], rows: &[&str]) {
        if let Err(why) = check_distinct(named, rows) {
            panic!("{why}");
        }
    }

    /// [`assert_distinct`]'s check: what is wrong first, if anything.
    fn check_distinct(named: &[Spoken], rows: &[&str]) -> Result<(), String> {
        let rows = rows
            .iter()
            .enumerate()
            .map(|(index, pattern)| {
                RowPattern::parse(pattern).ok_or_else(|| {
                    format!(
                        "row pattern at index {index} needs a fixed start and one row key, \
                         `*` or `{{key|key}}`"
                    )
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let mut ids = std::collections::BTreeSet::new();
        for (ix, (id, role, name)) in named.iter().enumerate() {
            if id.is_empty() {
                return Err(format!("node {ix} ({role:?}) has no ID"));
            }
            if name.trim().is_empty() {
                return Err(format!("node {ix} ({role:?}) has no name"));
            }
            if !ids.insert(id.as_str()) {
                return Err(format!("node {ix} ({role:?}) repeats an ID"));
            }
            for (other_ix, (other, other_role, other_name)) in named[..ix].iter().enumerate() {
                if other_name == name
                    && (other_role != role || !same_field_in_two_rows(&rows, id, other))
                {
                    return Err(format!(
                        "nodes {other_ix} ({other_role:?}) and {ix} ({role:?}) both read the same text"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Whether `id` is `base` followed by more `-` parts.
    fn extends(id: &str, base: &str) -> bool {
        id.strip_prefix(base)
            .is_some_and(|rest| rest.starts_with('-'))
    }

    /// A row field's ID pattern: a fixed start, the row key, a fixed end.
    struct RowPattern<'a> {
        start: &'a str,
        /// The listed whole row keys; `None` for `*`, any non-empty key.
        keys: Option<Vec<&'a str>>,
        end: &'a str,
    }

    impl<'a> RowPattern<'a> {
        /// `start*end` or `start{key|key…}end`, with a non-empty start and
        /// no other `*`, `{`, `}` or `|`.
        fn parse(pattern: &'a str) -> Option<Self> {
            let plain = |s: &str| !s.contains(['*', '{', '}', '|']);
            let (start, keys, end) = match pattern.split_once('{') {
                Some((start, rest)) => {
                    let (keys, end) = rest.split_once('}')?;
                    let keys: Vec<&str> = keys.split('|').collect();
                    if keys.iter().any(|k| k.is_empty() || !plain(k)) {
                        return None;
                    }
                    (start, Some(keys), end)
                }
                None => {
                    let (start, end) = pattern.split_once('*')?;
                    (start, None, end)
                }
            };
            (!start.is_empty() && plain(start) && plain(end)).then_some(Self { start, keys, end })
        }

        /// The row key of `id`, when `id` matches: a non-empty key, and
        /// one of the listed ones when the pattern lists them.
        fn row_key<'id>(&self, id: &'id str) -> Option<&'id str> {
            let key = id
                .strip_prefix(self.start)?
                .strip_suffix(self.end)
                .filter(|key| !key.is_empty())?;
            match &self.keys {
                Some(keys) => keys.contains(&key).then_some(key),
                None => Some(key),
            }
        }
    }

    /// Whether one pattern of `rows` matches both `a` and `b` with different
    /// row keys: the same field in two rows. Under `*`, neither may extend
    /// the other (see [`assert_distinct`]).
    fn same_field_in_two_rows(rows: &[RowPattern<'_>], a: &str, b: &str) -> bool {
        rows.iter().any(|pattern| {
            let whole = pattern.keys.is_some() || !(extends(a, b) || extends(b, a));
            whole
                && matches!(
                    (pattern.row_key(a), pattern.row_key(b)),
                    (Some(x), Some(y)) if x != y
                )
        })
    }

    fn label(id: &str, name: &str) -> Spoken {
        (id.to_owned(), Role::Label, name.to_owned())
    }

    #[test]
    fn the_same_field_may_repeat_its_text_across_rows() {
        assert_distinct(
            &[
                label("provider-state-synthetic-agent", "off"),
                label("provider-state-remote", "off"),
                label("template-1-state", "Generated"),
                label("template-12-state", "Generated"),
            ],
            &["provider-state-*", "template-*-state"],
        );
    }

    /// Even a pattern matching both (`calendar-*`, row keys `google` and
    /// `google-heading`) never lets a node repeat the text of the node its
    /// ID extends.
    #[test]
    #[should_panic(expected = "both read")]
    fn a_node_never_repeats_the_text_of_the_node_it_extends() {
        assert_distinct(
            &[
                label("calendar-google", "Google"),
                label("calendar-google-heading", "Google"),
            ],
            &["calendar-*"],
        );
    }

    /// Listed row keys are whole: provider IDs with `-` parts, one
    /// extending the other, may share a field's text. A key the pattern
    /// doesn't list matches nothing.
    #[test]
    fn listed_row_keys_are_whole() {
        let rows = ["provider-state-{synthetic|synthetic-agent}"];
        let pair = [
            label("provider-state-synthetic", "off"),
            label("provider-state-synthetic-agent", "off"),
        ];
        assert_eq!(check_distinct(&pair, &rows), Ok(()));
        // Under `*` the same pair can't be told from a row and a field
        // after it, and is refused.
        let why = check_distinct(&pair, &["provider-state-*"]).unwrap_err();
        assert!(why.contains("both read"), "{why}");
        // An unlisted key: no match, refused.
        let why = check_distinct(
            &[
                label("provider-state-synthetic", "off"),
                label("provider-state-synthetic-heading", "off"),
            ],
            &rows,
        )
        .unwrap_err();
        assert!(why.contains("both read"), "{why}");
        // Two fields of one listed row, as with `*`.
        let why = check_distinct(
            &[
                label("provider-state-synthetic", "off"),
                label("provider-key-state-synthetic", "off"),
            ],
            &[
                "provider-state-{synthetic|synthetic-agent}",
                "provider-key-state-{synthetic|synthetic-agent}",
            ],
        )
        .unwrap_err();
        assert!(why.contains("both read"), "{why}");
    }

    /// `*` stands for a non-empty row key: an ID with nothing in its place
    /// is no row of that field.
    #[test]
    fn an_empty_row_key_is_no_row() {
        for (pattern, empty, keyed) in [
            (
                "provider-state-*",
                "provider-state-",
                "provider-state-remote",
            ),
            ("template-*-state", "template--state", "template-1-state"),
        ] {
            let why = check_distinct(&[label(empty, "off"), label(keyed, "off")], &[pattern])
                .unwrap_err();
            assert!(why.contains("both read"), "{pattern}: {why}");
        }
    }

    #[test]
    fn only_one_field_in_two_rows_may_share_a_text() {
        let rows = [
            "template-*-name",
            "template-*-description",
            "provider-name-*",
            "provider-state-*",
        ];
        let refused = |a: Spoken, b: Spoken| {
            let why = check_distinct(&[a, b], &rows).unwrap_err();
            assert!(why.contains("both read"), "{why}");
        };
        // Two fields of the same row.
        refused(
            label("template-1-name", "Synthetic"),
            label("template-1-description", "Synthetic"),
        );
        refused(
            label("provider-name-x", "x"),
            label("provider-state-x", "x"),
        );
        // Unrelated IDs, which no pattern matches.
        refused(
            label("settings-mic-title", "Microphone"),
            label("settings-retention-note", "Microphone"),
        );
        // Without the pattern, the same field across rows is refused too.
        assert!(
            check_distinct(
                &[
                    label("provider-key-state-a", "no API key"),
                    label("provider-key-state-b", "no API key"),
                ],
                &rows,
            )
            .is_err()
        );
        // The same field across rows, but in another role.
        refused(
            label("provider-state-a", "off"),
            ("provider-state-b".into(), Role::Status, "off".into()),
        );
        // A pattern needs a fixed start and exactly one row key, `*` or a
        // list of non-empty keys.
        for bad in [
            "*-state",
            "provider-state",
            "provider-*-state-*",
            "{a|b}-state",
            "provider-state-{}",
            "provider-state-{a|}",
            "provider-state-{a",
            "provider-state-{a}}",
            "provider-*-{a|b}",
            "provider-{a|b}-*",
            "provider-state-a|b",
        ] {
            assert!(check_distinct(&[], &[bad]).is_err(), "{bad}");
        }
        for good in [
            "provider-state-*",
            "template-*-state",
            "provider-{a|b-c}-state",
        ] {
            assert_eq!(check_distinct(&[], &[good]), Ok(()), "{good}");
        }
    }

    /// The role and name of the node `id` in `named`; panics when it is
    /// missing.
    #[track_caller]
    pub(crate) fn node<'a>(named: &'a [Spoken], id: &str) -> (Role, &'a str) {
        named
            .iter()
            .find(|(i, ..)| i == id)
            .map(|(_, role, name)| (*role, name.as_str()))
            .expect("missing accessibility node")
    }

    /// Whether `named` has a node `id`.
    pub(crate) fn has(named: &[Spoken], id: &str) -> bool {
        named.iter().any(|(i, ..)| i == id)
    }

    /// Checks that every string in `shown` is exactly the name of a node in
    /// `named`, so each text a render shows is read as written.
    #[track_caller]
    pub(crate) fn assert_shown(named: &[Spoken], shown: &[&str]) {
        for (index, text) in shown.iter().enumerate() {
            assert!(
                named.iter().any(|(_, _, name)| name == text),
                "no node has the expected name at index {index}"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    mod copy_gates;
    #[path = "../../views/search/shell_tests.rs"]
    mod search_tests;

    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use broscribe_core::Library;
    use broscribe_core::config::Config;
    use broscribe_platform::fakes::{FakeMicCapture, FakePaths, FakeSystemInfo};
    use broscribe_platform::resolve_paths;
    use gpui::TestAppContext;

    use super::*;

    use crate::views::activity::{failed_job_text, job_label};
    use crate::views::setup::ASSISTANT_DONE;

    #[gpui::test]
    fn leaving_a_meeting_drops_its_view(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    config,
                    library,
                    dir.path().join("no-such-cli"),
                ),
                cx,
            )
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| MainWindow::new(state.clone(), deps, window, cx));
        let id = MeetingId::parse("m-0000a1").unwrap();
        state.update(cx, |s, cx| s.navigate(Route::meeting(id.clone()), cx));
        cx.run_until_parked();
        let weak = window
            .update(cx, |this, _, cx| {
                assert_eq!(cx.windows().len(), 1);
                this.meeting_view().unwrap().downgrade()
            })
            .unwrap();
        state.update(cx, |s, cx| s.navigate(Route::Meetings, cx));
        cx.run_until_parked();
        window
            .update(cx, |this, _, _| assert!(this.meeting_view().is_none()))
            .unwrap();
        assert!(
            weak.upgrade().is_none(),
            "the meeting view outlived its route"
        );
    }

    /// The terminal or the agent may have removed dictations meanwhile.
    #[gpui::test]
    fn coming_back_to_dictation_reads_its_history_again(cx: &mut TestAppContext) {
        use crate::test_support::{FakeOverlay, attach_dictation, dictation_state, save_recent};
        let dir = tempfile::tempdir().unwrap();
        let state = dictation_state(cx, dir.path(), |_| {});
        let data = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        let fakes = attach_dictation(&state, Rc::new(FakeOverlay::default()), cx);
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| MainWindow::new(state.clone(), deps, window, cx));
        for (route, settings) in [
            (Route::Dictation, None),
            // Settings covers the tab, which is there again when it closes.
            (Route::Dictation, Some(SettingsPage::General)),
            (Route::Today, Some(SettingsPage::Dictation)),
        ] {
            state.update(cx, |s, cx| s.navigate(route.clone(), cx));
            cx.run_until_parked();
            if settings.is_some() {
                window
                    .update(cx, |this, window, cx| {
                        this.open_settings_with_follow_up(
                            settings,
                            false,
                            crate::views::settings::SettingsPageFollowUp::None,
                            window,
                            cx,
                        )
                    })
                    .unwrap();
                cx.run_until_parked();
            }
            let mut other = gpui::VisualTestContext::from_window(window.into(), cx);
            other.deactivate_window();
            save_recent(&data, "Synthetic words.", None, None);
            let shown = |cx: &mut TestAppContext| {
                fakes
                    .controller
                    .read_with(cx, |ctl, _| ctl.recents().map(<[_]>::len))
            };
            let before = shown(cx).unwrap();
            window
                .update(cx, |_, window, _| window.activate_window())
                .unwrap();
            cx.run_until_parked();
            assert_eq!(shown(cx), Some(before + 1), "{route:?}, {settings:?}");
        }
    }

    #[gpui::test]
    fn footer_names_jobs_by_what_they_do(cx: &mut TestAppContext) {
        use crate::generation::{GenerationTarget, WatchedJob};
        let dir = tempfile::tempdir().unwrap();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    Config::default(),
                    Library::open(dir.path().join("lib")).unwrap(),
                    dir.path().join("no-such-cli"),
                ),
                cx,
            )
        });
        state.update(cx, |s, cx| s.set_local_jobs_allowed(false, cx));
        let m = MeetingId::parse("m-0000a1").unwrap();
        let target = GenerationTarget::Template {
            id: "synthetic-notes".into(),
            name: "Synthetic notes".into(),
        };
        let job = target.job_id(&m);
        state.update(cx, |s, cx| {
            s.watch_generation(
                job.clone(),
                WatchedJob {
                    generation_run: None,
                    meeting_id: m.clone(),
                    target,
                    baseline: None,
                    failures_before: 0,
                },
                cx,
            )
        });
        state.read_with(cx, |s, _| {
            assert_eq!(job_label(s, "j", Some("enrich")), "Generating summary");
            assert_eq!(
                job_label(s, "j", Some("refresh-vectors")),
                "Refreshing search"
            );
            assert_eq!(
                job_label(s, job.as_str(), Some("template")),
                "Running Synthetic notes"
            );
            assert_eq!(job_label(s, "other", Some("template")), "Running template");
            assert_eq!(job_label(s, "j", None), "Background job");
        });
    }

    #[gpui::test]
    fn the_shell_repaints_only_when_what_it_shows_changes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    config,
                    Library::open(dir.path().join("lib")).unwrap(),
                    dir.path().join("no-such-cli"),
                ),
                cx,
            )
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(gpui::init);
        let window = cx.add_window(|window, cx| MainWindow::new(state.clone(), deps, window, cx));
        let shell = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        let repaints = Rc::new(std::cell::Cell::new(0));
        let _watch = cx.update(|cx| {
            let repaints = repaints.clone();
            cx.observe(&shell, move |_, _| repaints.set(repaints.get() + 1))
        });
        cx.run_until_parked();
        repaints.set(0);

        // A state change the shell does not show (as a progress event that
        // changes no line) repaints nothing.
        state.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        assert_eq!(repaints.get(), 0);

        state.update(cx, |s, cx| s.navigate(Route::people(), cx));
        cx.run_until_parked();
        assert!(repaints.get() > 0, "a new route is shown");
        window
            .update(cx, |this, _, _| {
                assert_eq!(this.shown.route, Route::people())
            })
            .unwrap();
    }

    /// The library, Actions and Today have their own rules for a new day; the
    /// window only has to tell them, and to draw the toolbar's date again.
    #[gpui::test]
    fn an_open_window_follows_the_local_date(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        state.update(cx, |state, cx| state.navigate(Route::Meetings, cx));
        let (main, visual) = u56_tests::root_shell(&state, cx);
        main.update_in(visual, |main, window, cx| {
            main.library.update(cx, |view, cx| {
                view.show_without_summary(true, window, cx);
            });
        });
        visual.run_until_parked();
        let bounds = |visual: &mut gpui::VisualTestContext| {
            state.read_with(visual, |state, _| {
                let query = state.search().query();
                (query.since, query.until)
            })
        };
        let today = bounds(visual);
        assert!(today.0.is_some());
        let repaints = Rc::new(std::cell::Cell::new(0));
        let _watch = visual.update(|_, cx| {
            let repaints = repaints.clone();
            cx.observe(&main, move |_, _| repaints.set(repaints.get() + 1))
        });
        let wait = |visual: &mut gpui::VisualTestContext| {
            repaints.set(0);
            visual.executor().advance_clock(DAY_CHECK);
            visual.run_until_parked();
        };
        // The same day changes nothing.
        wait(visual);
        assert_eq!(repaints.get(), 0);
        // What midnight leaves behind, and another time zone on the same date.
        let (date, offset) = format::local_day();
        for stale in [(date.pred_opt().unwrap(), offset), (date, None)] {
            state.update(visual, |state, cx| {
                state.search_meetings(broscribe_core::index::SearchQuery::default(), cx)
            });
            visual.run_until_parked();
            main.update(visual, |main, _| main.day = stale);
            wait(visual);
            assert_eq!(bounds(visual), today, "{stale:?}");
            assert!(repaints.get() > 0, "{stale:?}");
        }
    }

    fn bounds_of(window: WindowHandle<Root>, cx: &mut TestAppContext) -> WindowBounds {
        window
            .update(cx, |_, window, _| window.window_bounds())
            .unwrap()
    }

    /// SHL-11, SHL-39: the main window opens centred at its default size,
    /// can't be made smaller than 600×420, and next time opens where it was
    /// left (bounds and section), unless that is no longer on a display.
    #[gpui::test]
    fn the_main_window_opens_where_it_was_left_or_at_its_default(cx: &mut TestAppContext) {
        use crate::ui_state::{FILE_NAME, Section, UiState};

        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui::init);
        let state = shell_state(cx, dir.path());
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(&data_dir).unwrap();
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(|cx| crate::ui_state::install(&data_dir, cx));

        // Nothing remembered: 1120×720 (the 1920×1080 test display is big
        // enough), centred, with its minimum.
        let options = cx.update(|cx| main_window_options(cx));
        assert_eq!(options.window_min_size, Some(size(px(600.), px(420.))));
        let default = Bounds::new(gpui::point(px(320.), px(140.)), size(px(1280.), px(800.)));
        assert_eq!(options.window_bounds, Some(WindowBounds::Windowed(default)));
        let window = cx.update(|cx| open_main_window(&state, &deps, cx)).unwrap();
        assert_eq!(bounds_of(window, cx), WindowBounds::Windowed(default));

        // Resized, on People, then closed: written for the next launch.
        cx.simulate_window_resize(window.into(), size(px(900.), px(600.)));
        state.update(cx, |state, cx| state.navigate(Route::people(), cx));
        cx.run_until_parked();
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();
        let saved = UiState::load(&data_dir.join(FILE_NAME))
            .main_window
            .expect("the main window was remembered");
        assert_eq!(saved.section(), Some(Section::People));
        assert!(saved.sidebar_visible);
        let left = Bounds::new(gpui::point(px(320.), px(140.)), size(px(900.), px(600.)));
        assert_eq!(
            saved.window.as_ref().unwrap().window_bounds(),
            WindowBounds::Windowed(left)
        );

        // The next launch reads it back: the same bounds and section.
        cx.update(|cx| crate::ui_state::install(&data_dir, cx));
        assert_eq!(
            cx.update(|cx| crate::ui_state::main_window_section(cx)),
            Some(Section::People)
        );
        let window = cx.update(|cx| open_main_window(&state, &deps, cx)).unwrap();
        assert_eq!(bounds_of(window, cx), WindowBounds::Windowed(left));
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        cx.run_until_parked();

        // Left where no display is now, or on a display that is gone: the
        // default again.
        let key = cx.update(|cx| crate::ui_state::displays(cx)[0].0.key.clone());
        for (x, display) in [(1821., key.as_str()), (400., "uuid:synthetic-gone")] {
            std::fs::write(
                data_dir.join(FILE_NAME),
                format!(
                    r#"{{"main_window":{{"window":{{"mode":"windowed","frame":{{"x":{x},"y":180,"width":900,"height":600}},"display":"{display}"}}}}}}"#
                ),
            )
            .unwrap();
            cx.update(|cx| crate::ui_state::install(&data_dir, cx));
            let window = cx.update(|cx| open_main_window(&state, &deps, cx)).unwrap();
            assert_eq!(bounds_of(window, cx), WindowBounds::Windowed(default));
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            cx.run_until_parked();
        }
    }

    /// SHL-11: the startup error and maintenance windows open at 560×320
    /// and keep at least 480×280; the already-running notice is 480×240.
    #[gpui::test]
    fn launch_windows_have_their_default_and_minimum_sizes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let startup = fixed_window_options(
                windows::STARTUP_TITLE,
                windows::STARTUP_SIZE,
                windows::STARTUP_MIN,
                cx,
            );
            assert_eq!(startup.window_min_size, Some(size(px(480.), px(280.))));
            assert!(matches!(
                startup.window_bounds,
                Some(WindowBounds::Windowed(bounds)) if bounds.size == size(px(560.), px(320.))
            ));
            let notice = fixed_window_options(
                ALREADY_RUNNING_TITLE,
                windows::NOTICE_SIZE,
                windows::NOTICE_SIZE,
                cx,
            );
            assert_eq!(notice.window_min_size, Some(size(px(480.), px(240.))));
            assert!(matches!(
                notice.window_bounds,
                Some(WindowBounds::Windowed(bounds)) if bounds.size == size(px(480.), px(240.))
            ));
            assert_eq!(
                notice
                    .titlebar
                    .and_then(|titlebar| titlebar.title)
                    .as_deref(),
                Some(ALREADY_RUNNING_TITLE)
            );
        });
    }

    /// SHL-14: when the handoff fails, the second launch says where the
    /// running app's icon is, in each platform's words, or what to do on a
    /// Linux desktop without a tray; Close ends that launch.
    #[gpui::test]
    fn the_already_running_notice_says_where_the_app_is(cx: &mut TestAppContext) {
        for (place, says) in [
            (StatusIconPlace::MenuBar, "in the menu bar"),
            (
                StatusIconPlace::NotificationArea,
                "in the notification area (under ^ on the taskbar)",
            ),
            (StatusIconPlace::SystemTray, "in the system tray"),
        ] {
            let text = already_running_text_in(Locale::EnUs, place);
            assert!(
                text.starts_with(
                    "BroScribe couldn't bring its window forward. Open it from the BroScribe icon "
                ),
                "{text}"
            );
            assert!(text.contains(says), "{text}");
            assert!(text.ends_with("or quit BroScribe there and open it again."));
            for word in ["tray icon", "status icon"] {
                assert!(!text.contains(word), "{text}");
            }
        }
        assert_eq!(
            already_running_text_in(Locale::EnUs, StatusIconPlace::NoTrayHost),
            "BroScribe is running but didn't respond. Wait a moment, then open BroScribe again. \
             If it still doesn't appear, end broscribe-app in your system monitor, then open \
             BroScribe."
        );

        cx.update(gpui::init);
        let closed = Rc::new(std::cell::Cell::new(0));
        let window = cx
            .update(|cx| {
                let closed = closed.clone();
                open_already_running_window(
                    StatusIconPlace::SystemTray,
                    move |_| closed.set(closed.get() + 1),
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            bounds_of(window, cx),
            WindowBounds::Windowed(Bounds::new(
                gpui::point(px(720.), px(420.)),
                size(px(480.), px(240.))
            ))
        );
        let notice = window
            .update(cx, |root, _, _| {
                root.view()
                    .clone()
                    .downcast::<AlreadyRunningView>()
                    .unwrap()
            })
            .unwrap();
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("already-running-text")).1,
                    already_running_text_in(locale, StatusIconPlace::SystemTray)
                );
                assert_eq!(
                    tree.read(tree.find("already-running-close")).1,
                    i18n::t_in(locale, Key::CommonClose)
                );
            });
        }
        notice.update(cx, |notice, cx| notice.close(cx));
        assert_eq!(closed.get(), 1);
    }

    #[gpui::test]
    fn startup_actions_follow_platform_order_and_the_default_and_escape_keys(
        cx: &mut TestAppContext,
    ) {
        use crate::launch::StartupStage;
        use broscribe_platform::{DialogButtonOrder, fakes::FakeDialogButtonOrder};

        cx.update(theme::init);
        for order in [
            DialogButtonOrder::CancelFirst,
            DialogButtonOrder::ActionFirst,
        ] {
            let override_order = FakeDialogButtonOrder::new(order);
            let private =
                "/synthetic/Example Person/test@example.invalid/token-synthetic/config.toml";
            let failure = StartupFailure::new(StartupStage::Config, Some(private.into()));
            let quits = Rc::new(std::cell::Cell::new(0));
            let window = cx.update(|cx| {
                let quits = quits.clone();
                open_startup_error_window(failure, move |_| quits.set(quits.get() + 1), cx).unwrap()
            });
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("startup-error-location")).1,
                    format!("Location: {private}")
                );
                assert!(
                    tree.read(tree.find("startup-error-details"))
                        .1
                        .starts_with("Details: The settings file")
                );
            });
            let copy = job_button(&mut visual, "Copy details").unwrap();
            let quit = job_button(&mut visual, "Quit BroScribe").unwrap();
            let retry = job_button(&mut visual, "Try again").unwrap();
            assert!(copy.origin.x < quit.origin.x.min(retry.origin.x));
            assert_eq!(
                retry.origin.x < quit.origin.x,
                order == DialogButtonOrder::ActionFirst
            );
            visual.simulate_click(copy.center(), Default::default());
            assert!(job_button(&mut visual, "Copy details").is_some());
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("startup-error-copied")),
                    ("Status", "Details copied.")
                );
            });
            let copied = visual
                .read_from_clipboard()
                .and_then(|item| item.text())
                .unwrap();
            assert!(copied.starts_with("Couldn't read BroScribe's settings."));
            assert!(copied.contains("Location: Settings file"));
            for value in [
                "Example Person",
                "test@example.invalid",
                "token-synthetic",
                "/synthetic/",
            ] {
                assert!(!copied.contains(value));
            }

            let mut clicked = cx.expect_restart();
            visual.simulate_click(retry.center(), Default::default());
            assert!(
                clicked.try_recv().unwrap().is_some(),
                "primary button requests restart"
            );
            let mut entered = cx.expect_restart();
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert!(
                    window.focused(cx).is_some(),
                    "the startup window gives its default action focus"
                );
                window.focus_next(cx);
                window.draw(cx).clear(cx);
            });
            visual.simulate_keystrokes("enter");
            assert!(
                entered.try_recv().unwrap().is_some(),
                "Enter requests restart with a button focused"
            );
            visual.simulate_keystrokes("escape");
            assert_eq!(quits.get(), 1);
            drop(override_order);
        }
    }

    #[gpui::test]
    fn maintenance_copies_the_command_without_the_explanatory_text(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            theme::init(cx);
            open_maintenance_window("/synthetic/data".into(), cx).unwrap()
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("maintenance-command")),
                ("Label", "broscribe maintenance disable")
            );
            assert!(
                tree.read(tree.find("maintenance-resume"))
                    .1
                    .ends_with("run this command for this data folder:")
            );
            assert!(
                !tree
                    .read(tree.find("maintenance-summary"))
                    .1
                    .contains("broscribe maintenance disable")
            );
        });
        let button = job_button(&mut visual, "Copy command").unwrap();
        visual.simulate_click(button.center(), Default::default());
        assert_eq!(
            visual
                .read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("broscribe maintenance disable")
        );
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("maintenance-copied")),
                ("Status", "Command copied.")
            );
        });
    }

    pub(super) fn shell_state(cx: &mut TestAppContext, dir: &std::path::Path) -> Entity<AppState> {
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    resolve_paths(&FakePaths::new(dir)).unwrap(),
                    config,
                    Library::open(dir.join("lib")).unwrap(),
                    crate::test_support::native_cli_path(&dir.join("no-such-cli")),
                ),
                cx,
            )
        });
        crate::test_support::open_meetings(&state, cx);
        state
    }

    pub(super) fn shell_state_with_fake_cli(
        cx: &mut TestAppContext,
        dir: &std::path::Path,
        handler: impl crate::test_support::FakeCliFn,
    ) -> Entity<AppState> {
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    resolve_paths(&FakePaths::new(dir)).unwrap(),
                    config,
                    Library::open(dir.join("lib")).unwrap(),
                    handler,
                ),
                cx,
            )
        });
        crate::test_support::open_meetings(&state, cx);
        state
    }

    #[gpui::test]
    fn tray_banners_follow_the_watcher_and_setup_and_stay_dismissed_across_windows(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::FakeStatusIconPlace;

        cx.update(theme::init);
        for (place, id, copy) in [
            (StatusIconPlace::NotificationArea, "tray-tip", TRAY_TIP),
            (StatusIconPlace::SystemTray, "no-tray", NO_TRAY_TEXT),
            (StatusIconPlace::NoTrayHost, "no-tray", NO_TRAY_TEXT),
            (StatusIconPlace::MenuBar, "no-tray", NO_TRAY_TEXT),
        ] {
            let _place = FakeStatusIconPlace::new(place);
            let dir = tempfile::tempdir().unwrap();
            let state = shell_state(cx, dir.path());
            let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
            let (config, ()) = Config::update(&data, |config| {
                config.setup.defer_assistant = true;
                Ok(())
            })
            .unwrap();
            state.update(cx, |state, cx| state.set_config(config, cx));
            let deps = SetupDeps {
                mic: Arc::new(FakeMicCapture::new(16_000)),
                system: Arc::new(FakeSystemInfo::default()),
            };
            let open = |cx: &mut TestAppContext| {
                cx.add_window(|window, cx| MainWindow::new(state.clone(), deps.clone(), window, cx))
            };
            let window = open(cx);
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    !tree.all(id).is_empty(),
                    place == StatusIconPlace::NoTrayHost
                );
            });
            let (config, ()) = Config::update(&data, |config| {
                config.setup.completed_steps.push(ASSISTANT_DONE.into());
                Ok(())
            })
            .unwrap();
            state.update(cx, |state, cx| state.set_config(config, cx));
            visual.run_until_parked();
            let visible = matches!(
                place,
                StatusIconPlace::NotificationArea | StatusIconPlace::NoTrayHost
            );
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                if visible {
                    assert_eq!(tree.read(tree.find(id)), ("Note", copy));
                } else {
                    assert!(tree.all(id).is_empty());
                }
            });
            if visible {
                let dismiss = job_button(&mut visual, "Dismiss").unwrap();
                visual.simulate_click(dismiss.center(), Default::default());
                visual.update(|window, cx| {
                    assert!(a11y_tree::draw_and_read(window, cx).all(id).is_empty())
                });
                assert!(data.join("state").join(format!("{id}-shown")).is_file());
                let reopened = open(cx);
                cx.update_window(reopened.into(), |_, window, cx| {
                    assert!(a11y_tree::draw_and_read(window, cx).all(id).is_empty())
                })
                .unwrap();
            }
        }
    }

    #[gpui::test]
    fn library_action_stays_primary_and_toolbar_start_keeps_its_record_dot(
        cx: &mut TestAppContext,
    ) {
        cx.update(crate::ui::theme::init);
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let window = cx.add_window(|window, cx| MainWindow::new(state, deps, window, cx));
        cx.run_until_parked();
        window
            .update(cx, |view, _, cx| view.mark_recorder_connected(cx))
            .unwrap();
        let painted = cx
            .update_window(window.into(), |_, window, cx| {
                let painted = kit::painted_primary_actions(window, cx);
                let scale = window.scale_factor();
                let dot: gpui::Background = brand::brand(cx).recording.into();
                let size = (window.rem_size() / 2.).scale(scale);
                assert!(window.painted_quads().iter().any(|quad| {
                    quad.background == dot && quad.bounds.size == gpui::size(size, size)
                }));
                painted
            })
            .unwrap();
        assert_eq!(painted, ["library-choose"]);
    }

    #[gpui::test]
    fn shell_capture_dots_use_the_recording_role_in_both_themes(cx: &mut TestAppContext) {
        use gpui::component::{Theme, ThemeMode};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = split_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.recording_control
                .update(cx, |control, cx| control.set_capture_for_test(true, cx));
        });
        visual.simulate_resize(size(px(1440.), px(900.)));

        for mode in [ThemeMode::Light, ThemeMode::Dark] {
            visual.update(|window, cx| {
                Theme::change(mode, None, cx);
                window.draw(cx).clear(cx);
                let scale = window.scale_factor();
                let diameter = (window.rem_size() / 2.).scale(scale);
                let recording = brand::brand(cx).recording.into();
                let snapshots = gpui::base::test_support::snapshots(window);
                let id = "sidebar-record-active";
                let button = snapshots
                    .iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                    })
                    .unwrap_or_else(|| panic!("missing {id}"));
                let bounds = button.bounds().scale(scale);
                assert!(
                    window.painted_quads().iter().any(|quad| {
                        quad.background == recording
                            && quad.bounds.size == size(diameter, diameter)
                            && bounds.contains(&quad.bounds.center())
                    }),
                    "{id} in {mode:?}"
                );
            });
            state.update(visual, |state, cx| {
                state.navigate(Route::Identify { meeting: None }, cx);
            });
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                let scale = window.scale_factor();
                let diameter = (window.rem_size() / 2.).scale(scale);
                let recording = brand::brand(cx).recording.into();
                let snapshots = gpui::base::test_support::snapshots(window);
                let id = "identify-record-active";
                let button = snapshots
                    .iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                    })
                    .unwrap_or_else(|| panic!("missing {id}"));
                let bounds = button.bounds().scale(scale);
                assert!(
                    window.painted_quads().iter().any(|quad| {
                        quad.background == recording
                            && quad.bounds.size == size(diameter, diameter)
                            && bounds.contains(&quad.bounds.center())
                    }),
                    "{id} in {mode:?}"
                );
            });
            state.update(visual, |state, cx| {
                state.navigate(Route::Today, cx);
            });
        }
    }

    /// Round 14, part 4 (K4): in the capture's short window (1170 × 530) at
    /// Largest the toolbar cut the page's name to "Meeti…", and on Search it
    /// disappeared. The name keeps the width it has in a wide window and the
    /// actions make room for it, on Meetings and on Search.
    #[gpui::test]
    fn toolbar_title_keeps_its_width_in_a_short_window(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.host = HostPlatform::Linux;
            cx.notify();
        });
        let saved = save_reading_size(&data, ReadingSize::Largest);
        state.update(visual, |state, cx| state.set_config(saved, cx));
        for route in [
            Route::Meetings,
            Route::Search {
                query: "lantern".into(),
            },
        ] {
            state.update(visual, |state, cx| state.navigate(route.clone(), cx));
            let mut widths = Vec::new();
            for (width, height) in [(1920., 1080.), (1170., 530.)] {
                visual.simulate_resize(size(px(width), px(height)));
                visual.run_until_parked();
                kit::dialog_gate::draw(visual);
                let title = visual
                    .debug_bounds("toolbar-title")
                    .expect("the toolbar names the page");
                if let Some(actions) = visual.debug_bounds("main-toolbar-actions") {
                    assert!(
                        !title.intersects(&actions),
                        "{route:?} at {width}×{height}: the title {title:?} runs into the \
                         actions {actions:?}"
                    );
                }
                widths.push(title.size.width);
            }
            assert!(
                (widths[0] - widths[1]).abs() <= px(0.5),
                "{route:?}: the title is {:?} wide in the short window, {:?} in a wide one",
                widths[1],
                widths[0]
            );
        }

        // At Largest the in-window menu used to wrap below Search in French,
        // leaving too little room for the filters when the meeting list took focus.
        state.update(visual, |state, cx| state.navigate(Route::Meetings, cx));
        visual.simulate_resize(size(px(880.), px(720.)));
        for locale in crate::i18n::Locale::ALL {
            visual.update(|_, cx| crate::i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            let title = visual.debug_bounds("toolbar-title").unwrap();
            let search = visual.debug_bounds("toolbar-show-search").unwrap();
            let menu = visual.debug_bounds("toolbar-more").unwrap();
            let toolbar = visual.debug_bounds("main-toolbar").unwrap();
            assert!(title.right() <= search.left());
            assert!(
                search.center().y == menu.center().y,
                "Menu wrapped ({locale:?})"
            );
            assert!(search.right() <= menu.left() && menu.right() <= toolbar.right());
        }
    }

    #[gpui::test]
    fn toolbar_search_placeholder_fits_at_standard_and_largest(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.host = HostPlatform::Linux;
            cx.notify();
        });
        visual.simulate_resize(size(px(1440.), px(900.)));

        let check_placeholder = |visual: &mut gpui::VisualTestContext| {
            for locale in i18n::Locale::ALL {
                visual.update(|_, cx| i18n::apply_locale(locale, cx));
                visual.run_until_parked();
                visual.update(|window, cx| {
                    let hint = i18n::t_in(locale, Key::ShellSearchPlaceholder);
                    window.draw(cx).clear(cx);
                    let field = gpui::base::test_support::snapshots(window)
                        .into_iter()
                        .find(|node| node.placeholder() == Some(hint))
                        .expect("search field is visible");
                    let run = gpui::TextRun {
                        len: hint.len(),
                        font: gpui::font(cx.theme().font_family.clone()),
                        color: cx.theme().muted_foreground,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    };
                    let width = window
                        .text_system()
                        .shape_line(hint.into(), window.rem_size() * 0.875, &[run], None)
                        .width;
                    assert!(
                        width <= field.bounds().size.width,
                        "the toolbar must fit the whole search prompt ({locale:?})"
                    );
                });
            }
        };
        check_placeholder(visual);
        visual.simulate_resize(size(px(880.), px(720.)));
        check_placeholder(visual);
        visual.simulate_resize(size(px(1440.), px(900.)));

        let saved = save_reading_size(&data, ReadingSize::Largest);
        state.update(visual, |state, cx| state.set_config(saved, cx));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("toolbar-search-field").is_none());
        let search = visual.debug_bounds("toolbar-show-search").unwrap();
        let navigation = visual.debug_bounds("main-toolbar-navigation").unwrap();
        let toolbar = visual.debug_bounds("main-toolbar").unwrap();
        // The idle toolbar has one row at the capture size.
        assert!(search.bottom() <= navigation.bottom());
        assert!(toolbar.size.height <= px(108.), "{toolbar:?}");

        visual.simulate_click(search.center(), Default::default());
        visual.run_until_parked();
        check_placeholder(visual);
        visual.simulate_resize(size(px(880.), px(720.)));
        check_placeholder(visual);
        visual.update(|window, cx| {
            assert!(
                main.read(cx)
                    .toolbar_search
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("toolbar-search-field").is_none());
        visual.update(|window, cx| {
            assert!(main.read(cx).toolbar_search_button.is_focused(window));
        });
    }

    #[gpui::test]
    fn largest_recording_toolbar_keeps_the_menu_with_search(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = split_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.host = HostPlatform::Linux;
            main.recording_control.update(cx, |control, cx| {
                control.set_capture_for_test(true, cx);
            });
            cx.notify();
        });
        visual.update(|window, _| window.set_rem_size(px(32.)));
        visual.simulate_resize(size(px(1440.), px(900.)));
        kit::dialog_gate::draw(visual);

        let search = visual.debug_bounds("toolbar-show-search").unwrap();
        let menu = visual.debug_bounds("toolbar-more").unwrap();
        let toolbar = visual.debug_bounds("main-toolbar").unwrap();
        assert_eq!(search.center().y, menu.center().y, "{search:?}, {menu:?}");
        assert!(search.right() <= menu.left() && menu.right() <= toolbar.right());

        // Narrower Largest window wraps header actions below navigation without clipping.
        visual.simulate_resize(size(px(1000.), px(900.)));
        kit::dialog_gate::draw(visual);
        let search = visual.debug_bounds("toolbar-show-search").unwrap();
        let menu = visual.debug_bounds("toolbar-more").unwrap();
        let toolbar = visual.debug_bounds("main-toolbar").unwrap();
        assert_eq!(search.center().y, menu.center().y, "{search:?}, {menu:?}");
        assert!(search.right() <= menu.left() && menu.right() <= toolbar.right());
    }

    #[gpui::test]
    fn unified_toolbar_is_flush_and_wraps_before_caption_controls_clip(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = split_shell(&state, cx);
        visual.update(|_, cx| {
            main.update(cx, |main, cx| {
                main.host = HostPlatform::MacOs;
                cx.notify();
            })
        });
        let rem = visual.update(|window, _| window.rem_size());
        for (capturing, width, wrapped) in [
            (false, rem * 30., true),
            (true, rem * 60., false),
            (true, rem * 70., false),
        ] {
            visual.update(|_, cx| {
                main.read(cx)
                    .recording_control
                    .clone()
                    .update(cx, |control, cx| {
                        control.set_capture_for_test(capturing, cx);
                    });
            });
            visual.simulate_resize(size(width, px(760.)));
            visual.update(|window, cx| window.draw(cx).clear(cx));
            let toolbar = visual.debug_bounds("main-toolbar").unwrap();
            let navigation = visual.debug_bounds("main-toolbar-navigation").unwrap();
            let actions = visual.debug_bounds("main-toolbar-actions").unwrap();
            assert!(navigation.left() >= toolbar.left() && navigation.right() <= toolbar.right());
            assert!(actions.right() <= toolbar.right());
            assert!(actions.bottom() <= toolbar.bottom());
            if wrapped {
                assert!(
                    actions.top() >= navigation.bottom(),
                    "{actions:?} overlaps {navigation:?}"
                );
            } else {
                assert!(
                    actions.top() < navigation.bottom(),
                    "{actions:?} is below {navigation:?}"
                );
            }
        }
    }

    #[gpui::test]
    fn mac_toolbar_uses_the_native_menu_bar(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = split_shell(&state, cx);
        visual.update(|_, cx| {
            main.update(cx, |main, cx| {
                main.host = HostPlatform::MacOs;
                let bindings = crate::ui::keymap::key_bindings_for(HostPlatform::MacOs, cx);
                cx.bind_keys(bindings);
                cx.notify();
            })
        });
        visual.simulate_keystrokes("f10");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("main-toolbar")),
                ("Toolbar", "BroScribe controls")
            );
            assert!(!tree.nodes.iter().any(|node| node.name == "Main menu"));
            assert!(main.read(cx).main_menu.is_none());
        });
    }

    #[gpui::test]
    fn toolbar_main_menu_uses_f10_and_restores_focus(cx: &mut TestAppContext) {
        toolbar_main_menu_for_host(cx, HostPlatform::Windows, gpui::OperatingSystem::Windows);
    }

    #[gpui::test]
    fn linux_main_menu_uses_f10_and_restores_focus(cx: &mut TestAppContext) {
        toolbar_main_menu_for_host(cx, HostPlatform::Linux, gpui::OperatingSystem::Linux);
    }

    fn toolbar_main_menu_for_host(
        cx: &mut TestAppContext,
        host: HostPlatform,
        os: gpui::OperatingSystem,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        cx.set_platform_info(gpui::PlatformInfo {
            os,
            target: gpui::PlatformTarget::Native,
        });
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            cx.bind_keys(crate::ui::keymap::key_bindings_for(host, cx));
        });
        let main_slot: Rc<std::cell::RefCell<Option<Entity<MainWindow>>>> = Rc::default();
        let slot = main_slot.clone();
        let (_, visual) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                let mut main = MainWindow::new(
                    state,
                    SetupDeps {
                        mic: Arc::new(FakeMicCapture::new(16_000)),
                        system: Arc::new(FakeSystemInfo::default()),
                    },
                    window,
                    cx,
                );
                main.host = host;
                main
            });
            *slot.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        let main = main_slot.borrow().clone().unwrap();
        let focus = visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("main-toolbar")),
                ("Toolbar", "BroScribe controls")
            );
            let menu = gpui::base::test_support::snapshots(window);
            assert!(menu.iter().any(|node| node.label() == Some("Main menu")));
            let focus = main.read(cx).toolbar_focus.clone();
            focus.focus(window, cx);
            focus
        });
        visual.simulate_keystrokes("f10");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.assert_menu("Main menu"),
                [
                    "File",
                    "Edit",
                    "View",
                    "Go",
                    "Meeting",
                    "Recording",
                    "Help",
                    "About BroScribe",
                    "Settings",
                    "Check for updates",
                    "Setup assistant",
                    "Quit BroScribe",
                ]
            );
            assert!(!focus.is_focused(window));
        });
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(!tree.nodes.iter().any(|node| node.name == "Quit BroScribe"));
            assert!(focus.is_focused(window));
        });
        visual.simulate_keystrokes("f10 f10");
        visual.update(|window, _| assert!(focus.is_focused(window)));
        visual.simulate_keystrokes("f10 ctrl-.");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(!tree.nodes.iter().any(|node| node.name == "Quit BroScribe"));
            assert!(focus.is_focused(window));
        });
    }

    /// Round 16 (focus part 6): the Main menu (Windows and Linux) is a
    /// menu named "Main menu" whether F10 or its button opens it; its
    /// commands are counted from 0, its group lines are separators,
    /// Home and End reach its ends, and Tab closes it where focus was.
    #[gpui::test]
    fn r17_main_menu_opens_groups_in_place_and_returns_to_its_opener(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.appearance.reading_size = broscribe_core::config::ReadingSize::Largest;
            state.set_config(config, cx);
        });
        cx.set_platform_info(gpui::PlatformInfo {
            os: gpui::OperatingSystem::Linux,
            target: gpui::PlatformTarget::Native,
        });
        let main_handle = Rc::new(std::cell::Cell::new(None));
        cx.update(|cx| {
            crate::ui::theme::init(cx);
            let main_handle = main_handle.clone();
            crate::menu::install_app_menu(
                Some(&state),
                move |command, cx| {
                    if let Some(handle) = main_handle.get() {
                        main_window_command(handle, command, cx);
                    }
                },
                cx,
            );
            cx.bind_keys(crate::ui::keymap::key_bindings_for(HostPlatform::Linux, cx));
        });
        let main_slot: Rc<std::cell::RefCell<Option<Entity<MainWindow>>>> = Rc::default();
        let slot = main_slot.clone();
        let (_, visual) = cx.add_window_view(move |window, cx| {
            let view = cx.new(|cx| {
                let mut main = MainWindow::new(
                    state,
                    SetupDeps {
                        mic: Arc::new(FakeMicCapture::new(16_000)),
                        system: Arc::new(FakeSystemInfo::default()),
                    },
                    window,
                    cx,
                );
                main.host = HostPlatform::Linux;
                main
            });
            *slot.borrow_mut() = Some(view.clone());
            Root::new(view, window, cx)
        });
        main_handle.set(Some(
            visual.update(|window, _| window.window_handle().downcast::<Root>().unwrap()),
        ));
        let main = main_slot.borrow().clone().unwrap();
        let commands = [
            "File",
            "Edit",
            "View",
            "Go",
            "Meeting",
            "Recording",
            "Help",
            "About BroScribe",
            "Settings",
            "Check for updates",
            "Setup assistant",
            "Quit BroScribe",
        ];
        let assert_open = |visual: &mut gpui::VisualTestContext, how: &str| {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.assert_menu("Main menu"), commands, "{how}");
                assert_eq!(
                    tree.nodes
                        .iter()
                        .filter(|node| node.role == "Splitter")
                        .count(),
                    2,
                    "{how}: {tree:?}"
                );
            });
        };
        kit::resize(visual, 1440., 900.);
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        let focus = visual.update(|window, cx| {
            a11y_tree::draw_and_read(window, cx);
            let focus = main.read(cx).toolbar_focus.clone();
            focus.focus(window, cx);
            focus
        });
        visual.simulate_keystrokes("f10");
        assert_open(visual, "F10");
        kit::assert_menu_scrollbar_is_painted(visual);
        let anchor = visual.debug_bounds("kit-menu").unwrap();
        visual.simulate_keystrokes("right");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.assert_menu("Main menu · File"),
                [
                    "Main menu",
                    "Import recordings…",
                    "Import folder…",
                    "Export meeting…",
                    "Close window",
                ]
            );
            let export = tree
                .nodes
                .iter()
                .find(|node| node.name == "Export meeting…")
                .unwrap();
            assert_eq!(export.description, "Requires an open meeting");
        });
        visual.simulate_keystrokes("left down down down right");
        let assert_group = |visual: &mut gpui::VisualTestContext| {
            let tree = visual.update(a11y_tree::draw_and_read);
            assert_eq!(
                tree.nodes.iter().filter(|node| node.role == "Menu").count(),
                1
            );
            assert_eq!(
                tree.assert_menu("Main menu · Go"),
                [
                    "Main menu",
                    "Back",
                    "Forward",
                    "Today",
                    "Meetings",
                    "Review",
                    "Actions",
                    "People",
                ]
            );
            assert_eq!(
                visual.debug_bounds("kit-menu").unwrap().right(),
                anchor.right()
            );
        };
        assert_group(visual);
        visual.simulate_keystrokes("left");
        assert_open(visual, "Left from Go");
        visual.simulate_keystrokes("enter");
        assert_group(visual);
        visual.simulate_keystrokes("escape");
        assert_open(visual, "Escape from Go");
        visual.simulate_keystrokes("right enter");
        assert_open(visual, "choosing Main menu");
        visual.simulate_keystrokes("right tab");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(!tree.nodes.iter().any(|node| node.role == "Menu"));
            assert!(
                focus.is_focused(window),
                "Tab closes the menu where focus was"
            );
        });
        visual.simulate_keystrokes("f10 down down down right end enter");
        visual.run_until_parked();
        assert_eq!(
            main.read_with(visual, |main, _| main.shown.route.clone()),
            Route::people()
        );
        kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
        assert_open(visual, "its button");
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            assert!(main.read(cx).main_menu_focus.is_focused(window));
        });

        visual.update(|window, cx| {
            main.update(cx, |main, cx| main.focus_toolbar_search(window, cx));
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let search = main.read(cx).toolbar_search.clone();
            search.update(cx, |input, cx| {
                input.set_value("Synthetic edit", window, cx);
                input.select_all(window, cx);
            });
            assert!(search.read(cx).focus_handle(cx).is_focused(window));
        });
        kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
        visual.simulate_keystrokes("home down right down down down enter");
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert_eq!(main.read(cx).toolbar_search.read(cx).value().as_ref(), "");
        });
    }

    #[gpui::test]
    fn r18_find_opens_its_own_menu_with_the_in_window_shortcuts(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        state.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.appearance.reading_size = broscribe_core::config::ReadingSize::Largest;
            state.set_config(config, cx);
        });
        cx.set_platform_info(gpui::PlatformInfo {
            os: gpui::OperatingSystem::Linux,
            target: gpui::PlatformTarget::Native,
        });
        let (main, visual) = split_shell(&state, cx);
        visual.update(|_, cx| {
            main.update(cx, |main, _| main.host = HostPlatform::Linux);
            cx.bind_keys(crate::ui::keymap::key_bindings_for(HostPlatform::Linux, cx));
        });
        kit::resize(visual, 1440., 900.);
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
        visual.simulate_keystrokes("home down right end");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.assert_menu("Main menu · Edit"),
                [
                    "Main menu",
                    "Undo",
                    "Redo",
                    "Cut",
                    "Copy",
                    "Paste",
                    "Select all",
                    "Find"
                ]
            );
        });
        visual.simulate_keystrokes("right");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.assert_menu("Find"),
                [
                    "Search BroScribe",
                    "Find in this view",
                    "Find next",
                    "Find previous"
                ]
            );
            let text = gpui::base::test_support::texts(window);
            for binding in ["ctrl-e", "ctrl-f", "f3", "shift-f3"] {
                let keys =
                    gpui::component::kbd::Kbd::format(&gpui::Keystroke::parse(binding).unwrap());
                assert!(
                    text.iter()
                        .any(|node| node.visible() && node.text() == keys),
                    "{binding}"
                );
            }
        });
        visual.simulate_keystrokes("left");
        let tree = visual.update(a11y_tree::draw_and_read);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.name == "Main menu · Edit")
        );
        assert!(
            !tree
                .nodes
                .iter()
                .any(|node| node.name == "Find" && node.role == "Menu")
        );
    }

    #[test]
    fn r21_neon_search_has_no_current_sidebar_destination() {
        assert_eq!(
            SidebarPlace::for_route(&Route::Search {
                query: "orbit".into()
            }),
            None
        );
        assert!(SidebarPlace::for_route(&Route::Meetings).is_some());
    }

    #[gpui::test]
    fn clearing_toolbar_search_restores_meetings(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        split_meeting(&state, "Synthetic orbit", cx);
        split_meeting(&state, "Synthetic garden", cx);
        let (main, visual) = split_shell(&state, cx);

        let assert_route = |visual: &mut gpui::VisualTestContext, query: Option<&str>| {
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.nodes
                        .iter()
                        .filter(|n| n.role == "TextInput" && n.name == TOOLBAR_SEARCH_LABEL)
                        .count(),
                    1
                );
                assert_eq!(
                    tree.nodes
                        .iter()
                        .any(|n| { n.role == "TextInput" && n.name == "Search within filters" }),
                    query.is_none()
                );
                assert_eq!(
                    main.read(cx).toolbar_search.read(cx).value().as_ref(),
                    query.unwrap_or("")
                );
                let expected = query.map_or(Route::Meetings, |query| Route::Search {
                    query: query.into(),
                });
                assert_eq!(state.read(cx).route(), &expected);
                assert_eq!(state.read(cx).search().query().text, None);
                assert_eq!(state.read(cx).search().results().len(), 2);
                if let Some(query) = query {
                    let search = main.read(cx).search.test_view().read(cx);
                    assert_eq!(search.test_query(), query);
                    assert_eq!(search.test_meeting_ids().len(), 1);
                }
            });
        };
        let submit = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                main.read(cx)
                    .library
                    .read(cx)
                    .list_focus(cx)
                    .focus(window, cx);
                window.draw(cx).clear(cx);
            });
            visual.dispatch_action(crate::menu::FindInView);
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert!(
                    main.read(cx)
                        .toolbar_search
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                );
            });
            visual.simulate_input("orbit");
            visual.simulate_keystrokes("enter");
        };

        assert_route(visual, None);
        submit(visual);
        assert_route(visual, Some("orbit"));
        click(visual, "clean", Role::Button);
        assert_route(visual, None);
        click(visual, "history-back", Role::Button);
        assert_route(visual, Some("orbit"));
        visual.simulate_keystrokes("escape");
        visual.update(|window, cx| {
            assert!(
                main.read(cx)
                    .toolbar_search
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });
        visual.simulate_input("   ");
        visual.simulate_keystrokes("enter");
        assert_route(visual, None);

        submit(visual);
        state.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.update(|_, cx| assert!(main.read(cx).toolbar_search.read(cx).value().is_empty()));
        click(visual, "history-back", Role::Button);
        assert_route(visual, Some("orbit"));
    }

    #[gpui::test]
    fn toolbar_search_runs_meeting_search_and_restores_its_query(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let first = split_meeting(&state, "Synthetic orbit", cx);
        let second = split_meeting(&state, "Synthetic garden", cx);
        let (main, visual) = split_shell(&state, cx);
        for (width, query, expected) in [(700., "orbit", first), (1120., "garden", second)] {
            visual.simulate_resize(size(px(width), px(760.)));
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                main.read(cx).sidebar_toggle_focus.clone().focus(window, cx);
                window.draw(cx).clear(cx);
            });
            visual.dispatch_action(crate::menu::SearchMeetings);
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.name == TOOLBAR_SEARCH_LABEL)
                );
                assert!(
                    main.read(cx)
                        .toolbar_search
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                );
            });
            visual.simulate_input(query);
            visual.simulate_keystrokes("enter");
            visual.run_until_parked();
            visual.update(|_, cx| {
                let search = main.read(cx).search.test_view().read(cx);
                let state = state.read(cx);
                assert_eq!(
                    state.route(),
                    &Route::Search {
                        query: query.into()
                    }
                );
                assert_eq!(search.test_query(), query);
                assert_eq!(search.test_meeting_ids(), [&expected]);
            });
        }
        visual.dispatch_action(crate::menu::NavigateBack);
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert_eq!(
                main.read(cx).toolbar_search.read(cx).value().as_ref(),
                "orbit"
            );
            assert_eq!(
                main.read(cx).search.test_view().read(cx).test_query(),
                "orbit"
            );
        });
        visual.dispatch_action(crate::menu::NavigateForward);
        visual.run_until_parked();
        visual.update(|_, cx| {
            assert_eq!(
                main.read(cx).search.test_view().read(cx).test_query(),
                "garden"
            )
        });
    }

    #[gpui::test]
    fn sidebar_shows_all_destinations_and_footer_controls(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let config = Config::update(&data, |config| {
            config.setup.defer_assistant = true;
            config.setup.completed_steps =
                vec!["languages".into(), "models".into(), "permissions".into()];
            Ok(())
        })
        .unwrap()
        .0;
        state.update(cx, |state, cx| state.set_config(config, cx));
        let (_, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(760.)));
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let sections = tree.find("sidebar-sections");
            assert_eq!(tree.parent(sections), Some(tree.find("sidebar")));
            let names: Vec<_> = tree
                .subtree(sections)
                .into_iter()
                .filter(|&index| tree.nodes[index].role == "ListItem")
                .map(|index| tree.nodes[index].name.as_str())
                .collect();
            let meetings_label = match state.read(cx).meetings_count() {
                Some(count) => format!("Meetings, {count}"),
                None => "Meetings".to_owned(),
            };
            assert_eq!(
                names,
                [
                    "Today",
                    meetings_label.as_str(),
                    "Review",
                    "Actions",
                    "People",
                    "Live",
                    "Transcribe a file",
                    "Dictation",
                    "Activity",
                ]
            );
            assert!(tree.all("setup-banner").is_empty());
            assert_eq!(
                tree.read(tree.find("finish-setup")),
                ("Button", "Finish setup, 2 of 4 essentials completed")
            );
            assert_eq!(tree.read(tree.find("sidebar-brand")).1, "BroScribe");
            assert_eq!(
                tree.read(tree.find("sidebar-section-capture")),
                ("Heading", "Capture")
            );
            assert_eq!(
                tree.read(tree.find("sidebar-section-system")),
                ("Heading", "System")
            );
            assert_eq!(tree.read(tree.find("nav-settings")).1, "Settings");
        });
        for id in [
            "nav-today-icon",
            "nav-meetings-icon",
            "nav-review-icon",
            "nav-actions-icon",
            "nav-people-icon",
            "nav-live-icon",
            "nav-import-icon",
            "nav-dictation-icon",
            "nav-activity-icon",
        ] {
            assert_eq!(
                visual.debug_bounds(id).expect(id).size,
                size(px(16.), px(16.))
            );
        }
    }

    pub(super) fn split_shell<'a>(
        state: &Entity<AppState>,
        cx: &'a mut TestAppContext,
    ) -> (Entity<MainWindow>, &'a mut gpui::VisualTestContext) {
        let state = state.clone();
        cx.update(|cx| {
            theme::init(cx);
            cx.bind_keys(crate::menu::key_bindings(cx));
        });
        cx.add_window_view(move |window, cx| {
            MainWindow::new(
                state,
                SetupDeps {
                    mic: Arc::new(FakeMicCapture::new(16_000)),
                    system: Arc::new(FakeSystemInfo::default()),
                },
                window,
                cx,
            )
        })
    }

    pub(super) fn split_meeting(
        state: &Entity<AppState>,
        title: &str,
        cx: &TestAppContext,
    ) -> MeetingId {
        let library = state.read_with(cx, |state, _| state.library().clone());
        let mut meeting = broscribe_core::schema::Meeting::new(
            MeetingId::random(),
            broscribe_core::schema::Source::Import,
            broscribe_core::schema::now(),
        );
        meeting.title = Some(title.into());
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        meeting.id
    }

    #[gpui::test]
    fn meetings_scroll_restores_beyond_the_second_page(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let library = state.read_with(cx, |state, _| state.library().clone());
        let start = broscribe_core::schema::now() - chrono::TimeDelta::minutes(5);
        for n in 0..233 {
            use broscribe_core::paths::{MEETING_JSON, meeting_rel_dir};
            use broscribe_core::schema::{Meeting, Source};

            let mut meeting = Meeting::new(
                MeetingId::parse(&format!("m-{n:06x}")).unwrap(),
                Source::Import,
                start + chrono::TimeDelta::seconds(n),
            );
            meeting.title = Some(if n == 232 {
                "Synthetic orbit".into()
            } else {
                format!("Synthetic meeting {n}")
            });
            // Seed canonical files directly and rebuild once. This regression
            // exercises list paging, so it needs no per-meeting write journal.
            let path = library.root().join(meeting_rel_dir(
                &meeting.started_at,
                meeting.title.as_deref(),
                &meeting.id,
            ));
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(
                path.join(MEETING_JSON),
                serde_json::to_vec(&meeting).unwrap(),
            )
            .unwrap();
        }
        library
            .write(|tx| broscribe_core::index::Index::rebuild(tx))
            .unwrap();
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1100.), px(640.)));
        visual.run_until_parked();
        let scroll = main.read_with(visual, |main, cx| {
            main.library.read(cx).test_scroll().clone()
        });
        let mut load_page = |expected| {
            state.update(visual, |state, cx| assert!(state.load_more_meetings(cx)));
            visual.run_until_parked();
            visual.update(|window, cx| {
                window.refresh();
                window.draw(cx).clear(cx);
                assert_eq!(state.read(cx).search().results().len(), expected);
                scroll.max_offset().y
            })
        };
        let second_page_end = load_page(200);
        let third_page_end = load_page(233);
        let offset = gpui::point(px(0.), -third_page_end + px(37.));
        assert!(-offset.y > second_page_end);
        visual.update(|window, cx| {
            scroll.set_offset(offset);
            window.refresh();
            window.draw(cx).clear(cx);
            assert_eq!(scroll.offset(), offset);
        });

        // With nothing typed there is nothing to forget: the list stays.
        let data = state.read_with(visual, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(&data).unwrap();
        visual.update(|_, cx| crate::ui_state::install(&data, cx));
        for on in [true, false] {
            state.update(visual, |state, cx| state.toggle_keywords_only(cx));
            visual.run_until_parked();
            visual.update(|window, cx| {
                window.draw(cx).clear(cx);
                assert_eq!(state.read(cx).keywords_only(cx), on);
                assert_eq!(state.read(cx).search().results().len(), 233);
                assert_eq!(scroll.offset(), offset);
            });
        }

        state.update(visual, |state, cx| {
            state.navigate(
                Route::Search {
                    query: "orbit".into(),
                },
                cx,
            )
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(
                main.read(cx)
                    .search
                    .test_view()
                    .read(cx)
                    .test_meeting_ids()
                    .len(),
                1
            );
            assert_eq!(state.read(cx).search().results().len(), 233);
            main.update(cx, |main, cx| main.navigate_history(false, window, cx));
            window.draw(cx).clear(cx);
            assert_eq!(state.read(cx).search().results().len(), 233);
            assert_eq!(scroll.offset(), offset);
        });

        // The global Search route keeps Meetings mounted. A person route
        // changes its query, so Back must reload pages before restoring.
        state.update(visual, |state, cx| {
            state.navigate(
                Route::LibraryPerson {
                    person: broscribe_core::PersonId::random(),
                },
                cx,
            )
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert!(state.read(cx).search().results().is_empty());
            main.update(cx, |main, cx| main.navigate_history(false, window, cx));
            window.draw(cx).clear(cx);
            assert!(state.read(cx).search().results().is_empty());
            assert_eq!(scroll.offset().y, px(0.));
        });

        visual.run_until_parked();
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            assert_eq!(state.read(cx).search().results().len(), 233);
            assert_eq!(scroll.offset(), offset);
        });
    }

    #[gpui::test]
    fn meetings_back_restores_filter_selection_and_scroll_even_after_deletion(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::lifecycle::{DeleteOptions, delete_meeting};
        use broscribe_core::schema::Source;
        use broscribe_platform::fakes::FakeProcessProbe;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        for row in 0..30 {
            split_meeting(&state, &format!("Synthetic meeting {row}"), cx);
        }
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(760.)));
        let list = main.read_with(visual, |main, _| main.library.clone());
        visual.update(|_, cx| {
            list.update(cx, |view, cx| {
                view.set_source_filter(Some(Source::Import), cx)
            })
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.find("library-meetings");
            assert!(main.read(cx).meeting.is_none());
            list.update(cx, |view, cx| view.focus_list(window, cx));
        });
        for _ in 0..10 {
            visual.simulate_keystrokes("down");
        }
        let (id, saved_offset) = visual.update(|window, cx| {
            a11y_tree::draw_and_read(window, cx);
            let list = list.read(cx);
            let offset = list.test_scroll().offset();
            assert!(offset.y < px(0.));
            assert_eq!(state.read(cx).route(), &Route::Meetings);
            (list.selected_meeting().unwrap().clone(), offset)
        });
        let assert_list = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                tree.find("library-meetings");
                assert!(main.read(cx).meeting.is_none());
                let view = list.read(cx);
                assert_eq!(view.filters(cx).source, Some(Source::Import));
                assert_eq!(view.test_scroll().offset(), saved_offset);
                view.selected_meeting().cloned()
            })
        };
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-meetings").is_empty());
            assert_eq!(tree.read(tree.find("toolbar-title")).1, "Meetings");
            assert_eq!(state.read(cx).route().selected_meeting(), Some(&id));
        });
        visual.dispatch_action(crate::menu::NavigateBack);
        visual.run_until_parked();
        assert_eq!(assert_list(visual).as_ref(), Some(&id));
        visual.dispatch_action(crate::menu::NavigateForward);
        visual.run_until_parked();
        visual.update(|_, cx| {
            let lib = state.read(cx).library().clone();
            let opts = DeleteOptions {
                journal_root: dir.path().join("journal"),
                cache_dir: None,
            };
            delete_meeting(&lib, &FakeProcessProbe::new(1), &opts, &id).unwrap();
            state.update(cx, |state, cx| {
                state.meeting_deleted(
                    id.clone(),
                    Some("Synthetic meeting"),
                    0,
                    &serde_json::Value::Null,
                    false,
                    cx,
                );
                state.rerun_search(cx);
            });
        });
        visual.run_until_parked();
        let next = assert_list(visual).expect("selected a neighbouring meeting");
        assert_ne!(next, id);
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::Meetings
        );
    }

    #[gpui::test]
    fn back_scans_the_library_at_most_once(cx: &mut TestAppContext) {
        use broscribe_core::library::{reset_read_counters, scan_meeting_folders_count};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let kept = split_meeting(&state, "Synthetic planning", cx);
        let (main, visual) = split_shell(&state, cx);
        let meeting = |id: MeetingId| HistoryEntry {
            route: Route::Meeting { id },
            review_tab: None,
            list: None,
        };
        let back = |visual: &mut gpui::VisualTestContext, entries: Vec<HistoryEntry>| {
            let scans = visual.update(|window, cx| {
                main.update(cx, |main, cx| {
                    main.back = entries.into();
                    reset_read_counters();
                    main.navigate_history(false, window, cx);
                    scan_meeting_folders_count()
                })
            });
            visual.run_until_parked();
            (
                scans,
                state.read_with(visual, |state, _| state.route().clone()),
            )
        };
        let deleted = || meeting(MeetingId::random());
        let entries = vec![meeting(kept.clone()), deleted(), deleted(), deleted()];
        assert_eq!(
            back(visual, entries),
            (1, Route::Meeting { id: kept.clone() })
        );
        // The page already open is skipped without a look at the library.
        assert_eq!(back(visual, vec![meeting(kept)]), (0, Route::Meetings));
    }

    #[gpui::test]
    fn sidebar_overlay_and_tab_groups_follow_width(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        split_meeting(&state, "Synthetic planning", cx);
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1120.), px(760.)));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert_eq!(shell.pane_layout, PaneLayout::Wide);
            assert_eq!(
                shell.resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Full, false)
            );
            shell
                .toolbar_search
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
        });
        visual.update(|window, cx| {
            let mut visited = Vec::new();
            for _ in 0..32 {
                window.draw(cx).clear(cx);
                let shell = main.read(cx);
                let area = if shell.toolbar_focus.contains_focused(window, cx) {
                    Some(0)
                } else if shell.sidebar_focus.contains_focused(window, cx) {
                    Some(1)
                } else if shell.content_focus.contains_focused(window, cx) {
                    Some(2)
                } else {
                    None
                };
                if let Some(area) = area
                    && visited.last() != Some(&area)
                {
                    visited.push(area);
                    if area == 2 {
                        break;
                    }
                }
                window.focus_next(cx);
            }
            assert_eq!(visited, [0, 1, 2]);
            main.read(cx)
                .toolbar_search
                .read(cx)
                .focus_handle(cx)
                .focus(window, cx);
        });
        visual.simulate_keystrokes("f6");
        visual.update(|window, cx| {
            assert!(main.read(cx).sidebar_rows[SidebarPlace::Meetings as usize].is_focused(window))
        });
        visual.simulate_keystrokes("f6");
        visual.update(|window, cx| {
            assert!(main.read(cx).library.focus_handle(cx).is_focused(window))
        });
        visual.simulate_keystrokes("shift-f6 end");
        visual.update(|window, cx| {
            assert!(main.read(cx).sidebar_rows[SidebarPlace::Activity as usize].is_focused(window));
            assert_eq!(state.read(cx).route(), &Route::Activity);
        });
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert_eq!(
                shell.resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Hidden, false)
            );
            assert!(shell.toolbar_focus.contains_focused(window, cx));
            assert!(shell.sidebar_toggle_focus.is_focused(window));
        });
        assert!(visual.debug_bounds("main-sidebar").is_none());
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        visual.simulate_resize(size(px(999.), px(760.)));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert_eq!(shell.pane_layout, PaneLayout::Split);
            assert_eq!(
                shell.resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Rail, false)
            );
            assert!(!shell.show_sidebar(true));
            assert!(shell.sidebar_toggle_focus.is_focused(window));
        });
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        assert!(visual.debug_bounds("sidebar-overlay").is_some());
        assert_eq!(
            main.read_with(visual, |shell, _| shell.resolved_sidebar_mode()),
            (crate::ui::sidebar::SidebarMode::Full, true)
        );
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let main = main.read(cx);
            assert!(main.sidebar_focus.contains_focused(window, cx));
            assert!(main.sidebar_toggle_focus.is_focused(window));
            assert_eq!(
                main.resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Rail, false)
            );
        });
        assert!(visual.debug_bounds("sidebar-overlay").is_none());
        assert_eq!(PaneLayout::at_width(760. / 16.), PaneLayout::Split);
        assert_eq!(PaneLayout::at_width(1000. / 24.), PaneLayout::Single);
    }

    #[gpui::test]
    fn showing_a_persons_meetings_opens_the_filtered_list(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let person = broscribe_core::PersonId::random();
        state.update(cx, |state, cx| state.open_person(person.clone(), cx));
        let (main, visual) = split_shell(&state, cx);
        let list = main.read_with(visual, |main, _| main.library.clone());
        state.update(visual, |state, cx| {
            state.navigate(
                Route::LibraryPerson {
                    person: person.clone(),
                },
                cx,
            );
        });
        visual.run_until_parked();
        assert_eq!(
            list.read_with(visual, |view, cx| view.filters(cx).person),
            person.to_string()
        );
        state.update(visual, |state, cx| state.navigate(Route::Meetings, cx));
        visual.run_until_parked();
        assert!(list.read_with(visual, |view, cx| view.filters(cx).person.is_empty()));
    }

    #[gpui::test]
    fn r18_edit_copy_needs_an_editor_or_a_focused_transcript_line(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let meeting = split_meeting(&state, "Synthetic copy", cx);
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.host = HostPlatform::Linux;
            cx.notify();
        });
        state.update(visual, |state, cx| state.open_meeting(meeting, cx));
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
        visual.simulate_keystrokes("home down right");
        let copy_reason = |visual: &mut gpui::VisualTestContext| {
            visual
                .update(a11y_tree::draw_and_read)
                .nodes
                .into_iter()
                .find(|node| node.name == "Copy" && node.role == "MenuItem")
                .unwrap()
                .description
        };
        assert_eq!(copy_reason(visual), "Nothing is selected");
        visual.simulate_keystrokes("tab");

        visual.update(|window, cx| {
            cx.bind_keys(crate::ui::keymap::key_bindings_for(HostPlatform::Linux, cx));
            let input = main.read(cx).toolbar_search.clone();
            input.update(cx, |input, cx| {
                input.set_value("Synthetic copy selection", window, cx);
                input.focus(window, cx);
                input.set_selected_range(0..0, cx);
            });
        });
        kit::dialog_gate::draw(visual);
        visual.simulate_keystrokes("f10 home down right");
        assert_eq!(copy_reason(visual), "Nothing is selected");
        visual.simulate_keystrokes("tab");

        visual.update(|window, cx| {
            let input = main.read(cx).toolbar_search.clone();
            input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.set_selected_range(0..9, cx);
            });
        });
        kit::dialog_gate::draw(visual);
        visual.simulate_keystrokes("f10 home down right");
        assert_eq!(copy_reason(visual), "");
        visual.simulate_keystrokes("home down down down down enter");
        visual.run_until_parked();
        assert_eq!(
            visual.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text())),
            Some("Synthetic".to_owned())
        );
    }

    #[gpui::test]
    fn r18_meeting_menu_cannot_delete_a_replacement_meeting(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let first = split_meeting(&state, "Synthetic first meeting", cx);
        let second = split_meeting(&state, "Synthetic second meeting", cx);
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.host = HostPlatform::Linux;
            cx.notify();
        });
        visual.update(|_, cx| crate::menu::install_app_menu(Some(&state), |_, _| {}, cx));
        state.update(visual, |state, cx| state.open_meeting(first, cx));
        visual.run_until_parked();

        let select_delete = |visual: &mut gpui::VisualTestContext| {
            kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
            visual.simulate_keystrokes("home down down down down right end");
            let tree = visual.update(a11y_tree::draw_and_read);
            assert_eq!(
                tree.assert_menu("Main menu · Meeting").last().unwrap(),
                "Delete meeting"
            );
        };
        select_delete(visual);
        visual.update(|window, cx| {
            state.update(cx, |state, cx| state.open_meeting(second.clone(), cx));
            window.dispatch_keystroke(gpui::Keystroke::parse("enter").unwrap(), cx);
        });
        visual.run_until_parked();
        let replacement_has_prompt = |visual: &mut gpui::VisualTestContext| {
            visual.update(|_, cx| {
                let (id, meeting) = main.read(cx).meeting.as_ref().unwrap();
                assert_eq!(id, &second);
                meeting.read(cx).delete_prompt().is_some()
            })
        };
        assert!(!replacement_has_prompt(visual));
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(tree.nodes[tree.find("command-notice")].role, "Alert");
        assert!(!visual.has_pending_prompt());
        kit::dialog_gate::click(visual, "dismiss-command-notice", Role::Button);
        select_delete(visual);
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(replacement_has_prompt(visual));
    }

    #[gpui::test]
    fn r18_recording_menu_cannot_stop_a_replacement_session(cx: &mut TestAppContext) {
        use crate::daemon::{DaemonClient, EventStream, Transport};
        use broscribe_ipc::{Call, IpcError, RecordingState};
        use serde_json::{Value, json};

        #[derive(Default)]
        struct Agent(std::sync::Mutex<Vec<Call>>);

        impl Transport for Agent {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("detached test agent")
            }

            fn call(&self, call: Call) -> Result<Value, IpcError> {
                self.0.lock().unwrap().push(call);
                Ok(json!({}))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let agent = Arc::new(Agent::default());
        let announcer = Arc::new(broscribe_platform::fakes::FakeAnnouncer::new());
        let daemon = cx.update(|cx| {
            install_announcer(announcer.clone(), cx);
            DaemonClient::detached(agent.clone(), cx)
        });
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        main.update(visual, |main, cx| {
            main.host = HostPlatform::Linux;
            cx.notify();
        });
        visual.update(|window, cx| {
            apply_reading_size(ReadingSize::Largest, cx);
            let handle = window.window_handle();
            let daemon = daemon.clone();
            crate::menu::install_app_menu(
                Some(&state),
                move |command, cx| match command {
                    crate::menu::AppCommand::Record(action) => {
                        if let Some(call) = action.call() {
                            daemon.update(cx, |daemon, cx| daemon.send(call, cx));
                        }
                    }
                    crate::menu::AppCommand::MenuRefused(reason) => {
                        assert!(crate::menu::show_menu_refusal(handle, reason, cx));
                    }
                    _ => {}
                },
                cx,
            );
        });
        let recording = |session_id| {
            serde_json::from_value::<RecordingState>(json!({
                "session_id": session_id, "status": "recording", "elapsed_s": 63.,
                "started_at": "2026-11-23T00:00:00Z",
                "health": broscribe_ipc::CaptureHealth::starting(),
            }))
            .unwrap()
        };
        let set_recording = |visual: &mut gpui::VisualTestContext, session_id| {
            daemon.update(visual, |daemon, cx| {
                daemon.connected = true;
                daemon.panel.recording = Some(recording(session_id));
                cx.notify();
            });
        };
        let stop_command = |visual: &mut gpui::VisualTestContext| {
            kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
            visual.simulate_keystrokes("home down down down down down right down down down");
            let tree = visual.update(a11y_tree::draw_and_read);
            assert!(
                tree.assert_menu("Main menu · Recording")
                    .contains(&"Stop and save recording".into())
            );
        };
        set_recording(visual, "synthetic-a");
        stop_command(visual);
        set_recording(visual, "synthetic-b");
        announcer.take();
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(
            agent.0.lock().unwrap().is_empty(),
            "old menu stopped the replacement recording"
        );
        let tree = visual.update(a11y_tree::draw_and_read);
        let notice = &tree.nodes[tree.find("command-notice")];
        let expected = "Menu command unavailable. The recording changed. Open the menu again to see the current controls.";
        assert_eq!(notice.role, "Alert");
        assert_eq!(notice.name, expected);
        let banner = visual.debug_bounds("command-notice-banner").unwrap();
        assert!(
            banner.right() <= px(1440.) && banner.bottom() <= px(900.),
            "{banner:?}"
        );
        assert!(!visual.has_pending_prompt());
        visual.run_until_parked();
        assert!(announcer.take().iter().any(|(words, priority)| {
            words == expected && *priority == AnnouncementPriority::High
        }));
        stop_command(visual);
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(matches!(agent.0.lock().unwrap().as_slice(),
            [Call::RecordStop { session_id }] if session_id == "synthetic-b"));
    }

    #[gpui::test]
    fn r19_native_meeting_choice_cannot_clear_a_different_retention_override(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::schema::RetentionOverride;
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let first = split_meeting(&state, "Synthetic first meeting", cx);
        let second = split_meeting(&state, "Synthetic second meeting", cx);
        let library = state.read_with(cx, |state, _| state.library().clone());
        let recording: broscribe_core::schema::Recording =
            serde_json::from_value(serde_json::json!({
                "state": "available", "handling": "copy", "path": "synthetic.wav",
                "bytes": 44, "sha256": "synthetic", "retention_override": "keep"
            }))
            .unwrap();
        for id in [&first, &second] {
            broscribe_core::ops::with_index(&library, |tx, index| {
                let mut meeting = tx.load_meeting(id)?;
                meeting.recording = Some(recording.clone());
                tx.save_meeting(&meeting)?;
                index.upsert_meeting(tx, &meeting)
            })
            .unwrap();
            std::fs::write(
                library.meeting_dir(id).unwrap().join("synthetic.wav"),
                [0; 44],
            )
            .unwrap();
        }
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.update(|_, cx| crate::menu::install_app_menu(Some(&state), |_, _| {}, cx));
        state.update(visual, |state, cx| state.open_meeting(first.clone(), cx));
        visual.run_until_parked();
        let choose = |visual: &mut gpui::VisualTestContext| {
            visual.update(|_, cx| {
                cx.get_menus()
                    .unwrap()
                    .into_iter()
                    .find(|menu| menu.name.as_ref() == "Meeting")
                    .unwrap()
                    .items
                    .into_iter()
                    .find_map(|item| match item {
                        gpui::OwnedMenuItem::Action {
                            name,
                            action,
                            disabled: false,
                            ..
                        } if name.eq_ignore_ascii_case("Stop keeping this recording") => {
                            Some(action)
                        }
                        _ => None,
                    })
                    .expect("the native menu offers stopping the current retention override")
            })
        };
        let old = choose(visual);
        state.update(visual, |state, cx| state.open_meeting(second.clone(), cx));
        visual.run_until_parked();
        visual.update(|window, cx| window.dispatch_action(old, cx));
        visual.run_until_parked();
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(tree.nodes[tree.find("command-notice")].role, "Alert");
        assert!(!visual.has_pending_prompt());
        kit::dialog_gate::click(visual, "dismiss-command-notice", Role::Button);
        let kept = |id| {
            library
                .load_meeting(id)
                .unwrap()
                .recording
                .unwrap()
                .retention_override
        };
        assert_eq!(kept(&first), Some(RetentionOverride::Keep));
        assert_eq!(kept(&second), Some(RetentionOverride::Keep));
        let current = choose(visual);
        visual.update(|window, cx| window.dispatch_action(current, cx));
        visual.run_until_parked();
        assert_eq!(kept(&second), None);
    }

    #[gpui::test]
    fn r19_in_window_settings_survives_a_recording_change(cx: &mut TestAppContext) {
        use crate::daemon::{DaemonClient, EventStream, Transport};
        use broscribe_ipc::{Call, IpcError, RecordingState};
        use serde_json::{Value, json};

        #[derive(Default)]
        struct Agent(std::sync::Mutex<Vec<Call>>);

        impl Transport for Agent {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("detached test agent")
            }

            fn call(&self, call: Call) -> Result<Value, IpcError> {
                self.0.lock().unwrap().push(call);
                Ok(json!({}))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let agent = Arc::new(Agent::default());
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.host = HostPlatform::Linux;
            cx.notify();
        });
        let opened = Rc::new(std::cell::Cell::new(false));
        visual.update(|_, cx| {
            let opened = opened.clone();
            crate::menu::install_app_menu(
                Some(&state),
                move |command, _| {
                    if command == crate::menu::AppCommand::Settings {
                        opened.set(true);
                    }
                },
                cx,
            );
        });
        let recording = |session_id| {
            serde_json::from_value::<RecordingState>(json!({
                "session_id": session_id, "status": "recording", "elapsed_s": 63.,
                "started_at": "2026-11-23T00:00:00Z",
                "health": broscribe_ipc::CaptureHealth::starting(),
            }))
            .unwrap()
        };
        let set_recording = |visual: &mut gpui::VisualTestContext, session_id| {
            daemon.update(visual, |daemon, cx| {
                daemon.connected = true;
                daemon.panel.recording = Some(recording(session_id));
                cx.notify();
            });
        };
        set_recording(visual, "synthetic-a");
        kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
        visual.simulate_keystrokes("end up up up");
        set_recording(visual, "synthetic-b");
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(
            opened.get(),
            "an unrelated recording change blocked Settings"
        );
    }

    #[gpui::test]
    fn focused_identify_keeps_recording_activity_and_main_menu_reachable(cx: &mut TestAppContext) {
        use crate::daemon::{DaemonClient, EventStream, Transport};
        use broscribe_ipc::{Call, IpcError, RecordingState};
        use serde_json::{Value, json};

        #[derive(Default)]
        struct Agent(std::sync::Mutex<Vec<Call>>);

        impl Transport for Agent {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("detached test agent")
            }

            fn call(&self, call: Call) -> Result<Value, IpcError> {
                self.0.lock().unwrap().push(call);
                Ok(json!({}))
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let agent = Arc::new(Agent::default());
        let daemon = cx.update(|cx| DaemonClient::detached(agent.clone(), cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.host = HostPlatform::Linux;
            cx.notify();
        });
        state.update(visual, |state, cx| state.open_identify(None, cx));
        daemon.update(visual, |daemon, cx| {
            daemon.connected = true;
            daemon.panel.recording = Some(
                serde_json::from_value::<RecordingState>(json!({
                    "session_id": "synthetic-identify",
                    "status": "recording",
                    "elapsed_s": 63.,
                    "started_at": "2026-11-23T00:00:00Z",
                    "health": broscribe_ipc::CaptureHealth::starting(),
                }))
                .unwrap(),
            );
            cx.notify();
        });
        state.update(visual, |state, cx| {
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: "synthetic-background-job".into(),
                    kind: "record-final".into(),
                    phase: "progress".into(),
                    meeting_id: None,
                    fraction: Some(0.42),
                    failure_attempt: None,
                    message: None,
                },
                cx,
            );
        });
        visual.simulate_resize(size(px(1440.), px(900.)));
        visual.update(|window, _| window.set_rem_size(px(32.)));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("toggle-sidebar").is_empty());
            assert_eq!(
                tree.read(tree.find("identify-record-active")),
                ("Button", "Recording · 1:03 · show recording controls")
            );
            assert_eq!(
                tree.read(tree.find("identify-record-pause")),
                ("Button", "Pause")
            );
            assert_eq!(
                tree.read(tree.find("identify-record-stop")),
                ("Button", "Stop and save recording")
            );
            assert!(tree.all("nav-activity").is_empty());
            tree.find("toolbar-more");
        });
        let strip = visual.debug_bounds("identify-toolbar").unwrap();
        let heading = visual.debug_bounds("identify-title").unwrap();
        assert!(strip.bottom() <= heading.top());
        visual.update(|window, _| {
            let controls = gpui::base::test_support::snapshots(window);
            for id in [
                "identify-record-active",
                "identify-record-pause",
                "identify-record-stop",
                "toolbar-more",
            ] {
                let control = controls
                    .iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                    })
                    .unwrap_or_else(|| panic!("missing {id}"));
                let bounds = control.bounds();
                assert!(
                    strip.contains(&bounds.origin) && strip.contains(&bounds.bottom_right()),
                    "{id}: {bounds:?} outside {strip:?}"
                );
            }
        });
        kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
        visual.simulate_keystrokes("home down down down down down right");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("toggle-sidebar").is_empty());
            assert!(
                tree.assert_menu("Main menu · Recording")
                    .contains(&"Show recording window".to_owned())
            );
            assert!(
                tree.assert_menu("Main menu · Recording")
                    .contains(&"Add note".to_owned())
            );
            let note = tree
                .nodes
                .iter()
                .find(|node| node.role == "MenuItem" && node.name == "Add note")
                .unwrap();
            assert!(note.actions.iter().any(|action| action == "Click"));
        });
        kit::dialog_gate::click(visual, "toolbar-more", Role::Button);
        let stop_position = |visual: &mut gpui::VisualTestContext| {
            kit::dialog_gate::draw(visual);
            visual.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == "identify-record-stop")
                    })
                    .unwrap()
                    .bounds()
                    .center()
            })
        };
        let stop = stop_position(visual);
        visual.simulate_mouse_down(stop, gpui::MouseButton::Left, Default::default());
        daemon.update(visual, |daemon, cx| {
            daemon.panel.recording.as_mut().unwrap().session_id = "synthetic-next".into();
            cx.notify();
        });
        let stop = stop_position(visual);
        visual.simulate_mouse_up(stop, gpui::MouseButton::Left, Default::default());
        visual.run_until_parked();
        assert!(
            agent.0.lock().unwrap().is_empty(),
            "a held stop reached the replacement recording"
        );

        visual.simulate_mouse_down(stop, gpui::MouseButton::Left, Default::default());
        daemon.update(visual, |daemon, cx| {
            daemon.panel.recording.as_mut().unwrap().status =
                broscribe_ipc::RecordingStatus::Paused;
            cx.notify();
        });
        let stop = stop_position(visual);
        visual.simulate_mouse_up(stop, gpui::MouseButton::Left, Default::default());
        visual.run_until_parked();
        assert!(
            agent.0.lock().unwrap().is_empty(),
            "a held stop survived the change to paused controls"
        );

        kit::dialog_gate::click(visual, "identify-record-stop", Role::Button);
        assert!(matches!(
            agent.0.lock().unwrap().as_slice(),
            [Call::RecordStop { session_id }] if session_id == "synthetic-next"
        ));

        daemon.update(visual, |daemon, cx| {
            let recording = daemon.panel.recording.as_mut().unwrap();
            recording.status = broscribe_ipc::RecordingStatus::Recording;
            recording.auto_stop = broscribe_ipc::AutoStopStatus {
                enabled: true,
                app: None,
                generation: 1,
                reader_available: false,
                pending: Some(broscribe_ipc::AutoStopPending {
                    reason: broscribe_ipc::AutoStopReason::MicReleasedTimeout,
                    remaining_s: 5,
                }),
                candidates: vec![],
            };
            cx.notify();
        });
        let standard = visual.update(|window, _| window.rem_size());
        let data_dir = state.read_with(visual, |state, _| state.paths().data_dir.clone());
        std::fs::create_dir_all(&data_dir).unwrap();
        let (saved, ()) = broscribe_core::config::Config::update(&data_dir, |config| {
            config.appearance.reading_size = broscribe_core::config::ReadingSize::Largest;
            Ok(())
        })
        .unwrap();
        state.update(visual, |state, cx| state.set_config(saved, cx));
        visual.simulate_resize(size(px(600.), px(900.)));
        visual.run_until_parked();
        visual.update(|window, cx| window.draw(cx).clear(cx));
        assert_eq!(visual.update(|window, _| window.rem_size()), standard * 2.);
        let strip = visual.debug_bounds("identify-toolbar").unwrap();
        let heading = visual.debug_bounds("identify-title").unwrap();
        assert!(
            strip.right() <= px(600.),
            "identify-toolbar overflowed 600px width: {strip:?}"
        );
        assert!(strip.bottom() <= heading.top());
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("identify-record-saving-status")),
                ("Label", "Saving in 5 s")
            );
            let controls = gpui::base::test_support::snapshots(window);
            for id in [
                "identify-record-active",
                "identify-record-pause",
                "identify-record-stop",
                "identify-record-saving",
                "toolbar-more",
            ] {
                let control = controls
                    .iter()
                    .find(|node| {
                        node.path()
                            .last()
                            .is_some_and(|part| part.to_string() == id)
                    })
                    .unwrap_or_else(|| panic!("missing {id}"));
                let bounds = control.bounds();
                assert!(
                    strip.contains(&bounds.origin) && strip.contains(&bounds.bottom_right()),
                    "{id}: {bounds:?} outside {strip:?}"
                );
            }
        });
    }

    #[gpui::test]
    fn identify_history_restores_its_meeting_scope(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let id = split_meeting(&state, "Synthetic planning", cx);
        let (main, visual) = split_shell(&state, cx);
        let focused = |visual: &gpui::VisualTestContext| {
            main.read_with(visual, |main, cx| {
                main.review
                    .as_ref()
                    .is_some_and(|review| review.read(cx).focused_mode().is_some())
            })
        };
        state.update(visual, |state, cx| {
            state.open_review_tab(ReviewTab::Dismissed, cx)
        });
        state.update(visual, |state, cx| {
            state.open_identify(Some(id.clone()), cx)
        });
        visual.run_until_parked();
        assert!(focused(visual));
        visual.dispatch_action(crate::menu::NavigateBack);
        visual.run_until_parked();
        assert!(!focused(visual));
        visual.update(|window, cx| {
            let review = main.read(cx).review_view().unwrap();
            assert_eq!(review.read(cx).active_tab(), ReviewTab::Dismissed);
            assert!(review.focus_handle(cx).is_focused(window));
        });
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::Review
        );
        visual.dispatch_action(crate::menu::NavigateForward);
        visual.run_until_parked();
        assert!(focused(visual));
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::Identify { meeting: Some(id) }
        );
    }

    #[gpui::test]
    fn routes_history_back_and_forward_preserve_new_shell_destinations(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_main, visual) = split_shell(&state, cx);
        let visits = [
            (Route::Today, "Back to Today", "Forward to Today"),
            (Route::Actions, "Back to Actions", "Forward to Actions"),
            (Route::Activity, "Back to Activity", "Forward to Activity"),
            (Route::Live, "Back to Live", "Forward to Live"),
            (
                Route::Import,
                "Back to Transcribe a file",
                "Forward to Transcribe a file",
            ),
            (
                Route::Dictation,
                "Back to Dictation",
                "Forward to Dictation",
            ),
        ];
        for (route, _, _) in &visits {
            state.update(visual, |state, cx| state.navigate(route.clone(), cx));
            visual.run_until_parked();
        }
        for (route, back, _) in visits[..visits.len() - 1].iter().rev() {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find("history-back")).1, *back);
            });
            kit::dialog_gate::click(visual, "history-back", Role::Button);
            visual.run_until_parked();
            assert_eq!(
                state.read_with(visual, |state, _| state.route().clone()),
                *route
            );
        }
        for (route, _, forward) in visits.iter().skip(1) {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find("history-forward")).1, *forward);
            });
            kit::dialog_gate::click(visual, "history-forward", Role::Button);
            visual.run_until_parked();
            assert_eq!(
                state.read_with(visual, |state, _| state.route().clone()),
                *route
            );
        }
    }

    #[gpui::test]
    fn history_caps_both_stacks_and_a_new_visit_clears_forward(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = split_shell(&state, cx);
        let read_history = |window: &mut Window, cx: &mut App| {
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.read(tree.find("history-back")).1.to_owned()
        };
        assert_eq!(visual.update(read_history), "Back");
        for _ in 0..60 {
            state.update(visual, |state, cx| state.navigate(Route::Review, cx));
            state.update(visual, |state, cx| state.navigate(Route::people(), cx));
        }
        assert_eq!(visual.update(read_history), "Back to Review");
        assert_eq!(main.read_with(visual, |main, _| main.back.len()), 50);
        for _ in 0..50 {
            visual.update(|window, cx| {
                main.update(cx, |main, cx| main.navigate_history(false, window, cx))
            });
        }
        assert_eq!(
            main.read_with(visual, |main, _| (main.back.len(), main.forward.len())),
            (0, 50)
        );
        state.update(visual, |state, cx| state.navigate(Route::Meetings, cx));
        assert!(main.read_with(visual, |main, _| main.forward.is_empty()));
    }

    #[gpui::test]
    fn review_count_has_words_and_a_badge_only_when_nonzero(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(760.)));
        let review_label = |window: &mut Window, cx: &mut App| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let (role, words) = tree.read(tree.find("nav-review"));
            assert_eq!(role, "ListItem");
            words.to_owned()
        };
        assert_eq!(visual.update(review_label), "Review");
        assert!(visual.debug_bounds("nav-review-badge").is_none());
        visual.update(|_, cx| {
            main.update(cx, |main, cx| {
                main.shown.review_count = Some(3);
                cx.notify();
            })
        });
        assert_eq!(visual.update(review_label), "Review, 3 decisions to review");
        // The count is amber, because it counts decisions waiting.
        let badge = visual.debug_bounds("nav-review-badge").unwrap();
        visual.update(|window, cx| {
            let amber = crate::ui::brand::brand(cx).badge;
            let scale = window.scale_factor();
            assert!(window.painted_quads().iter().any(|quad| {
                quad.bounds == badge.scale(scale) && quad.background == amber.into()
            }));
        });
        visual.update(|_, cx| {
            main.update(cx, |main, cx| {
                main.shown.index_upgrade_progress =
                    crate::state::IndexUpgrade::Updating.progress_key();
                cx.notify();
            })
        });
        assert_eq!(
            visual.update(review_label),
            "Review, Updating the library index…"
        );
        assert!(visual.debug_bounds("nav-review-badge").is_none());
        visual.update(|_, cx| {
            main.update(cx, |main, cx| {
                main.shown.index_upgrade_progress = None;
                main.shown.review_count_error = Some(crate::state::ReviewFailure::read(
                    &broscribe_core::Error::Schema("The index is unavailable".into()),
                ));
                cx.notify();
            })
        });
        assert_eq!(visual.update(review_label), "Review, count unavailable");
        assert!(visual.debug_bounds("nav-review-badge").is_none());
    }

    #[gpui::test]
    fn people_list_and_linked_profiles_follow_window_history(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::{click, draw};
        use broscribe_core::{PersonId, index::Index, schema::Person};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let person = Person::new(PersonId::random(), "Jo Fiction");
        lib.write(|tx| {
            tx.save_person(&person)?;
            Index::open(tx.root())?.upsert_person(tx, &person)
        })
        .unwrap();
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1250.), px(900.)));
        state.update(visual, |s, cx| s.navigate(Route::people(), cx));
        visual.run_until_parked();
        draw(visual);
        let row = visual.debug_bounds("people-row-0").unwrap().center();
        visual.simulate_click(row, gpui::Modifiers::none());
        visual.run_until_parked();
        click(visual, "person-back", Role::Button);

        // Back across sections keeps both the list and the profile in order.
        click(visual, "history-back", Role::Button);
        click(visual, "history-forward", Role::Button);
        assert!(main.read_with(visual, |m, cx| {
            m.people.as_ref().unwrap().read(cx).list_is_visible()
        }));
        click(visual, "history-forward", Role::Button);
        assert_eq!(
            state.read_with(visual, |s, _| s.route().clone()),
            Route::People {
                person: Some(person.id.clone()),
            }
        );
        click(visual, "person-back", Role::Button);

        // A new destination replaces the local Forward entry.
        let search = Route::Search { query: "Jo".into() };
        state.update(visual, |s, cx| s.navigate(search.clone(), cx));
        visual.run_until_parked();
        click(visual, "history-back", Role::Button);
        click(visual, "history-forward", Role::Button);
        assert_eq!(state.read_with(visual, |s, _| s.route().clone()), search);

        // A profile opened from Search must not replace the earlier list.
        state.update(visual, |s, cx| s.open_person(person.id.clone(), cx));
        visual.run_until_parked();
        click(visual, "history-back", Role::Button);
        click(visual, "history-back", Role::Button);
        assert!(main.read_with(visual, |m, cx| {
            m.people.as_ref().unwrap().read(cx).list_is_visible()
        }));
        click(visual, "history-forward", Role::Button);
        assert_eq!(state.read_with(visual, |s, _| s.route().clone()), search);

        // A fresh row visit supersedes Search even though the route stays People.
        click(visual, "history-back", Role::Button);
        assert!(main.read_with(visual, |m, cx| m.history_destination(true, cx).is_some()));
        draw(visual);
        visual.simulate_click(row, gpui::Modifiers::none());
        visual.run_until_parked();
        assert!(
            main.read_with(visual, |m, cx| m.people_history_target(cx) == Some(true)
                && m.history_destination(true, cx).is_none())
        );

        // Leaving the local profile must keep the list just before it.
        state.update(visual, |s, cx| s.navigate(Route::Actions, cx));
        visual.run_until_parked();
        click(visual, "history-back", Role::Button);
        assert!(main.read_with(visual, |m, cx| {
            m.people.as_ref().unwrap().read(cx).detail_is_visible()
        }));
        click(visual, "history-back", Role::Button);
        assert_eq!(
            state.read_with(visual, |s, _| s.route().clone()),
            Route::people()
        );
        assert!(main.read_with(visual, |m, cx| {
            m.people.as_ref().unwrap().read(cx).list_is_visible()
        }));
    }

    #[gpui::test]
    fn people_route_links_ask_before_replacing_a_dirty_person_editor(cx: &mut TestAppContext) {
        use crate::ui::kit::dialog_gate::click;
        use broscribe_core::{PersonId, schema::Person};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let library = state.read_with(cx, |state, _| state.library().clone());
        let first = Person::new(PersonId::random(), "Aster Example");
        let second = Person::new(PersonId::random(), "Briar Example");
        library
            .write(|tx| {
                tx.save_person(&first)?;
                tx.save_person(&second)
            })
            .unwrap();
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1250.), px(900.)));
        let navigate = |person, visual: &mut gpui::VisualTestContext| {
            state.update(visual, |state, cx| {
                state.navigate(
                    Route::People {
                        person: Some(person),
                    },
                    cx,
                );
            });
            visual.run_until_parked();
        };
        navigate(first.id.clone(), visual);
        click(visual, "person-edit", Role::Button);
        visual.simulate_input(" Draft");
        navigate(second.id.clone(), visual);
        let selected_person = |visual: &gpui::VisualTestContext| {
            main.read_with(visual, |main, cx| {
                main.people
                    .as_ref()
                    .unwrap()
                    .read(cx)
                    .selected_person()
                    .cloned()
            })
        };
        assert_eq!(selected_person(visual), Some(first.id.clone()));
        click(visual, "person-keep-editing", Role::Button);
        assert_eq!(selected_person(visual), Some(first.id.clone()));
        navigate(second.id.clone(), visual);
        click(visual, "person-discard-changes", Role::Button);
        assert_eq!(selected_person(visual), Some(second.id.clone()));
        assert_eq!(library.load_person(&first.id).unwrap().name, first.name);
    }

    #[gpui::test]
    fn sidebar_uses_its_fixed_rem_width_with_legacy_pane_widths(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("ui-state.json"),
            br#"{"main_window":{"sidebar_width":235,"library_width":350}}"#,
        )
        .unwrap();
        let state = shell_state(cx, dir.path());
        cx.update(|cx| crate::ui_state::install(dir.path(), cx));
        let (_, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1250.), px(720.)));
        visual.run_until_parked();
        assert_eq!(
            visual.debug_bounds("main-sidebar").unwrap().size.width,
            px(232.)
        );
        visual.update(|_, cx| {
            assert!(crate::ui_state::sidebar_visible(cx));
        });
        let saved = crate::ui_state::UiState::load(&dir.path().join("ui-state.json"))
            .main_window
            .unwrap();
        assert_eq!(
            (saved.sidebar_width, saved.library_width),
            (Some(235.), Some(350.))
        );
    }

    #[gpui::test]
    fn r53_activity_retry_names_the_meeting_in_the_delete_confirmation(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, Target};

        let dir = tempfile::tempdir().unwrap();
        let meeting_slot = Arc::new(std::sync::OnceLock::<MeetingId>::new());
        let state = shell_state_with_fake_cli(cx, dir.path(), {
            let meeting_slot = meeting_slot.clone();
            move |req, _| {
                let id = meeting_slot
                    .get()
                    .ok_or_else(|| crate::jobs::CliError::new("io", "meeting not ready"))?;
                let key = Target::Meeting(id.clone()).key();
                let all = req.full_joined();
                if all.contains(&format!("cleanup retry {key}")) {
                    Ok(serde_json::json!({"target": key, "state": "confirm_meeting"}))
                } else if all.contains(&format!("delete {id} --dry-run")) {
                    Ok(serde_json::json!({
                        "state": "planned",
                        "preview_confirmation": "fresh-token"
                    }))
                } else {
                    crate::test_support::cli_result_raw(0, b"")
                }
            }
        });
        let id = split_meeting(&state, "Synthetic planning", cx);
        meeting_slot.set(id.clone()).unwrap();
        let target = Target::Meeting(id.clone());
        state.update(cx, |state, cx| {
            let entry = serde_json::json!({
                "target": target, "title": "Old synthetic title",
                "items": [{"path": "synthetic/meeting.json", "reason": Doubt::Unreadable}],
                "advice": cleanup::ADVICE, "at": broscribe_core::schema::now(),
                "untouched": true, "preview_only": true,
            });
            state
                .library()
                .write(|tx| cleanup::put_pending(tx, &serde_json::from_value(entry).unwrap()))
                .unwrap();
            state.refresh_activity(cx);
        });
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        open_activity(visual);
        kit::dialog_gate::click(visual, "job-try-again", Role::Button);
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("delete-meeting-title")),
                ("Heading", "Delete “Synthetic planning” permanently?")
            );
            assert_eq!(
                tree.read(tree.find("delete-meeting-confirm")).1,
                "Delete meeting"
            );
            assert!(state.read(cx).library().meeting_exists(&id).unwrap());
        });
    }

    #[gpui::test]
    fn r55_activity_can_dismiss_a_refused_meeting_preview(cx: &mut TestAppContext) {
        r55_meeting_preview_activity(cx, false);
    }

    #[gpui::test]
    fn r55_activity_retry_then_cancel_leaves_the_meeting_and_clears_the_row(
        cx: &mut TestAppContext,
    ) {
        r55_meeting_preview_activity(cx, true);
    }

    fn r55_meeting_preview_activity(cx: &mut TestAppContext, retry: bool) {
        use broscribe_core::{
            cleanup,
            ledger::{Owner, Store},
            lifecycle::{DeleteOptions, remember_delete_refusal},
        };
        use broscribe_platform::fakes::FakeProcessProbe;

        let dir = tempfile::tempdir().unwrap();
        let cli_state = Arc::new(std::sync::OnceLock::<(std::path::PathBuf, String)>::new());
        let state = shell_state_with_fake_cli(cx, dir.path(), {
            let cli_state = cli_state.clone();
            move |req, _| {
                let Some((pending, target)) = cli_state.get() else {
                    return Err(crate::jobs::CliError::new("io", "fixture not ready"));
                };
                let verb = if retry { "retry" } else { "dismiss" };
                if req
                    .full_joined()
                    .contains(&format!("cleanup {verb} {target}"))
                {
                    std::fs::remove_file(pending)
                        .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                    if retry {
                        Ok(serde_json::json!({"state": "confirm_meeting", "target": target}))
                    } else {
                        Ok(serde_json::json!({"state": "dismissed"}))
                    }
                } else {
                    Ok(serde_json::json!({
                        "state": "planned",
                        "preview_confirmation": "fresh-token"
                    }))
                }
            }
        });
        let id = split_meeting(&state, "Synthetic planning", cx);
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let ledger = Store::library(lib.root()).file(&Owner::Meeting(id.clone()));
        let backup = std::fs::read(&ledger).unwrap();
        std::fs::write(&ledger, b"{ damaged").unwrap();
        let opts = DeleteOptions {
            journal_root: dir.path().join("journal"),
            cache_dir: None,
        };
        let refused = remember_delete_refusal(&lib, &FakeProcessProbe::new(1), &opts, &id).unwrap();
        assert!(refused.pending.unwrap().preview_only);
        let pending = lib.root().join(cleanup::PENDING_FILE);
        let target = format!("meeting:{id}");
        if retry {
            std::fs::write(&ledger, &backup).unwrap();
        }
        cli_state.set((pending.clone(), target.clone())).unwrap();
        state.update(cx, |state, cx| state.refresh_activity(cx));
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        open_activity(visual);
        if retry {
            kit::dialog_gate::click(visual, "job-try-again", Role::Button);
            kit::dialog_gate::click(visual, "delete-meeting-cancel", Role::Button);
        } else {
            kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        }
        visual.run_until_parked();
        assert!(!pending.exists());
        assert!(lib.meeting_exists(&id).unwrap());
        visual.update(|_, cx| {
            let feed = state.read(cx).activity().read(cx);
            assert!(
                feed.pending_removals()
                    .all(|row| row.id != format!("cleanup-{target}"))
            );
        });
        let expected = if retry {
            backup.as_slice()
        } else {
            b"{ damaged"
        };
        assert_eq!(std::fs::read(&ledger).unwrap(), expected);
    }

    #[gpui::test]
    fn r33_recording_confirmations_keep_their_order(cx: &mut TestAppContext) {
        r33_recording_confirmations(cx, false);
    }

    #[gpui::test]
    fn r33_recording_confirmation_waits_for_a_meeting_write(cx: &mut TestAppContext) {
        r33_recording_confirmations(cx, true);
    }

    #[gpui::test]
    fn r41_queued_recording_confirmations_keep_the_in_flight_write_result(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let first = split_meeting(&state, "Lunar planning", cx);
        let second = split_meeting(&state, "Observatory review", cx);
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        state.update(visual, |s, cx| s.open_meeting(first.clone(), cx));
        visual.run_until_parked();
        visual.update(|_, cx| {
            let view = main.read(cx).meeting_view().unwrap().clone();
            view.update(cx, |view, cx| {
                view.set_recording_confirmation_test_busy(true, cx)
            });
            state.update(cx, |state, cx| {
                for id in [&first, &second] {
                    let meeting = state.library().load_meeting(id).unwrap();
                    let plan = serde_json::json!({
                        "verdict": "delete", "reason": "override", "recording_fence": "synthetic",
                        "meeting_title": meeting.title, "meeting_started_at": meeting.started_at,
                    });
                    assert!(state.open_cleanup_retry_confirmation(
                        &serde_json::json!({
                            "target": format!("recording:{id}"),
                            "state": "confirm_recording",
                            "recording_preview": plan,
                        }),
                        cx,
                    ));
                }
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::meeting(first.clone()));
            assert!(!window.has_active_dialog(cx));
            let view = main.read(cx).meeting_view().unwrap().clone();
            view.update(cx, |view, cx| {
                view.set_recording_confirmation_test_busy(false, cx);
                view.emit_test_recording_result(cx);
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::meeting(first.clone()));
            assert!(window.has_active_dialog(cx));
        });
        kit::dialog_gate::click(visual, "delete-recording-cancel", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::meeting(second));
            assert!(window.has_active_dialog(cx));
        });
        kit::dialog_gate::click(visual, "delete-recording-cancel", Role::Button);
        visual.run_until_parked();
        for locale in [i18n::Locale::EnUs, i18n::Locale::PtBr, i18n::Locale::FrFr] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                let words = tree.read(tree.find("meeting-write-result")).1;
                assert!(words.contains("Lunar planning"), "{words}");
                assert!(
                    words.contains(i18n::t_in(locale, Key::MaintenanceSavedOverride)),
                    "{words}"
                );
                assert!(!words.contains("/synthetic/"));
            });
        }
        kit::dialog_gate::click(visual, "copy-meeting-write-result", Role::Button);
        visual.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()),
                Some("Synthetic recording cleanup details".into())
            );
        });
        kit::dialog_gate::click(visual, "dismiss-meeting-write-result", Role::Button);
        // A transcript edit finished in the old meeting. Its queued result
        // still belongs to that meeting after navigating and switching language.
        for locale in [i18n::Locale::FrFr, i18n::Locale::PtBr, i18n::Locale::EnUs] {
            visual.update(|_, cx| i18n::apply_locale(locale, cx));
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                let words = tree.read(tree.find("meeting-write-result")).1;
                assert!(words.contains("Lunar planning"));
                assert!(words.contains(i18n::t_in(locale, Key::MeetingEditUndone)));
                assert!(tree.all("copy-meeting-write-result").is_empty());
            });
        }
        kit::dialog_gate::click(visual, "dismiss-meeting-write-result", Role::Button);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("meeting-write-result").is_empty());
        });
    }

    #[gpui::test]
    fn r41_layout_wraps_the_long_title_and_keeps_actions_reachable(cx: &mut TestAppContext) {
        let title: String = "Planning and rehearsal "
            .repeat(9)
            .chars()
            .take(200)
            .collect();
        assert!(broscribe_core::ops::validate_title(&title).is_ok());
        r36_layout_recording_confirmation(cx, &title, |visual, _, _| {
            let scroll = visual.debug_bounds("kit-dialog-text-scroll").unwrap();
            let action = visual.debug_bounds("delete-recording-confirm").unwrap();
            let subject = visual.debug_bounds("delete-recording-title").unwrap();
            assert!(subject.size.height > px(80.) && subject.top() >= scroll.top());
            assert!(scroll.size.height >= px(64.), "{scroll:?}");
            assert!(scroll.bottom() <= action.top() && action.bottom() <= px(420.));
            assert!(kit::assert_text_region(
                visual,
                "Delete recording with a long title at Largest",
                "confirm-dialog-body",
                "Explanation",
            ));
            visual.simulate_keystrokes("end");
            kit::dialog_gate::draw(visual);
            let irreversible = visual.debug_bounds("confirmation-irreversible").unwrap();
            assert!(irreversible.top() >= scroll.top());
            assert!(irreversible.bottom() <= scroll.bottom());
        });
    }

    #[gpui::test]
    fn r43_changed_recording_plan_names_the_retained_file_once(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        state.update(cx, |state, cx| {
            let saved = save_reading_size(&state.paths().data_dir, ReadingSize::Largest);
            state.set_config(saved, cx);
        });
        let title: String = "Planning and rehearsal for the community lantern walk "
            .repeat(4)
            .chars()
            .take(198)
            .collect();
        let id = split_meeting(&state, &title, cx);
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        kit::resize(visual, 600., 420.);
        kit::use_text_size(visual, ReadingSize::Largest);
        state.update(visual, |state, cx| {
            let meeting = state.library().load_meeting(&id).unwrap();
            assert!(state.open_cleanup_retry_confirmation(
                &serde_json::json!({
                    "target": format!("recording:{id}"),
                    "state": "confirm_recording",
                    "recording_preview": {
                        "verdict": "delete", "reason": "override", "recording_fence": "changed",
                        "meeting_title": meeting.title, "meeting_started_at": meeting.started_at,
                        "preview_changed": true, "audio_stays": true, "items_to_remove": 2,
                        "left_in_place": [{"path": "audio.m4a", "reason": "changed"}],
                    },
                }),
                cx,
            ));
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let dialog = tree
                .nodes
                .iter()
                .position(|node| node.role == "AlertDialog")
                .unwrap();
            let notice = tree.find("delete-recording-plan-changed");
            assert!(tree.subtree(dialog).contains(&notice));
            assert_eq!(
                tree.read(notice).1,
                "The deletion plan changed. Review it before confirming again."
            );
            assert_eq!(
                tree.read(tree.find("delete-recording-retained")).1,
                "The recording file “audio.m4a” will stay in place because it changed since BroScribe created it."
            );
            assert!(
                tree.read(tree.find("delete-recording-keep-override"))
                    .1
                    .contains("Choose Stop keeping to use the Storage rule again.")
            );
            assert!(tree.all("delete-recording-effect").is_empty());
            assert_eq!(
                tree.read(tree.find("delete-recording-removes")).1,
                "2 related files or folders will be removed."
            );
        });
        assert!(kit::tab_to(visual, "Explanation"));
        visual.simulate_keystrokes("end");
        kit::dialog_gate::draw(visual);
        let scroll = visual.debug_bounds("kit-dialog-text-scroll").unwrap();
        let footer = visual.debug_bounds("delete-recording-confirm").unwrap();
        let notice = visual
            .debug_bounds("delete-recording-plan-changed")
            .unwrap();
        assert!(
            notice.top() >= scroll.top() && notice.bottom() <= scroll.bottom(),
            "notice {notice:?} outside scroll body {scroll:?}"
        );
        assert!(
            notice.bottom() <= footer.top(),
            "{notice:?} overlaps {footer:?}"
        );
    }

    #[gpui::test]
    fn r36_layout_queued_confirmation_names_an_untitled_recording_by_start_time(
        cx: &mut TestAppContext,
    ) {
        r36_layout_recording_confirmation(cx, " ", |visual, state, id| {
            let started = state.read_with(visual, |s, _| {
                s.library().load_meeting(id).unwrap().started_at
            });
            for locale in [i18n::Locale::EnUs, i18n::Locale::PtBr, i18n::Locale::FrFr] {
                visual.update(|_, cx| i18n::apply_locale(locale, cx));
                visual.run_until_parked();
                let name = crate::ui::format::recording_from_in(locale, &started);
                let expected = i18n::fmt_in(
                    locale,
                    Key::MeetingRecordingDeleteNamed,
                    &[("meeting", &name)],
                );
                visual.update(|window, cx| {
                    let tree = a11y_tree::draw_and_read(window, cx);
                    assert_eq!(tree.read(tree.find("delete-recording-title")).1, expected);
                });
            }
        });
    }

    fn r36_layout_recording_confirmation(
        cx: &mut TestAppContext,
        title: &str,
        check: impl FnOnce(&mut gpui::VisualTestContext, &Entity<AppState>, &MeetingId),
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        state.update(cx, |state, cx| {
            let saved = save_reading_size(&state.paths().data_dir, ReadingSize::Largest);
            state.set_config(saved, cx);
        });
        let id = split_meeting(&state, title, cx);
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(600.), px(420.)));
        kit::use_text_size(visual, broscribe_core::config::ReadingSize::Largest);
        state.update(visual, |state, cx| {
            let meeting = state.library().load_meeting(&id).unwrap();
            assert!(state.open_cleanup_retry_confirmation(
                &serde_json::json!({
                    "target": format!("recording:{id}"),
                    "state": "confirm_recording",
                    "recording_preview": {
                        "verdict": "delete", "reason": "override", "recording_fence": "synthetic",
                        "meeting_title": meeting.title, "meeting_started_at": meeting.started_at,
                    },
                }),
                cx,
            ));
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        if !title.trim().is_empty() {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                let expected = format!("Delete the recording of “{title}”?");
                assert_eq!(tree.read(tree.find("delete-recording-title")).1, expected);
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.role == "AlertDialog" && node.name == expected)
                );
            });
        }
        check(visual, &state, &id);
    }

    fn r33_recording_confirmations(cx: &mut TestAppContext, busy: bool) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let first = split_meeting(&state, "Lunar planning", cx);
        let second = split_meeting(&state, "Observatory review", cx);
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(gpui::size(px(1440.), px(900.)));
        state.update(visual, |s, cx| s.open_meeting(first.clone(), cx));
        visual.run_until_parked();
        let meeting = visual.update(|window, cx| {
            window.open_alert_dialog(cx, |dialog, _, _| {
                dialog.title(crate::ui::heading("r33-blocking-dialog", "Existing dialog"))
            });
            let meeting = main.read(cx).meeting.as_ref().unwrap().1.clone();
            meeting.update(cx, |view, cx| view.set_recording_confirmation_test_busy(busy, cx));
            state.update(cx, |state, cx| {
                for id in [&first, &second, &first] {
                    let meeting = state.library().load_meeting(id).unwrap();
                    assert!(state.open_cleanup_retry_confirmation(
                        &serde_json::json!({
                            "target": format!("recording:{id}"),
                            "state": "confirm_recording",
                            "recording_preview": {
                                "verdict": "delete", "reason": "override", "recording_fence": "synthetic",
                                "meeting_title": meeting.title, "meeting_started_at": meeting.started_at,
                            },
                        }),
                        cx,
                    ));
                }
            });
            meeting
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            a11y_tree::draw_and_read(window, cx).find("r33-blocking-dialog");
            window.close_dialog(cx);
        });
        visual.run_until_parked();
        if busy {
            visual.update(|window, cx| {
                assert!(!window.has_active_dialog(cx));
                assert_eq!(main.read(cx).retry_confirmations.len(), 2);
                meeting.update(cx, |view, cx| {
                    view.set_recording_confirmation_test_busy(false, cx)
                });
            });
            visual.run_until_parked();
        }
        for (id, name) in [(first, "Lunar planning"), (second, "Observatory review")] {
            visual.update(|window, cx| {
                assert_eq!(state.read(cx).route(), &Route::meeting(id));
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("delete-recording-title")).1,
                    format!("Delete the recording of “{name}”?"),
                );
            });
            kit::dialog_gate::click(visual, "delete-recording-cancel", Role::Button);
            visual.run_until_parked();
        }
        visual.update(|window, cx| assert!(!window.has_active_dialog(cx)));
    }

    #[gpui::test]
    fn window_titles_follow_sections_meetings_and_launch_states(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let meeting = split_meeting(&state, "Synthetic lunar planning", cx);
        let untitled = split_meeting(&state, "", cx);
        let (main, visual) = split_shell(&state, cx);
        for host in [
            HostPlatform::MacOs,
            HostPlatform::Windows,
            HostPlatform::Linux,
        ] {
            visual.update(|_, cx| main.update(cx, |main, _| main.host = host));
            for (route, title) in [
                (Route::Review, "Review"),
                (Route::people(), "People"),
                (Route::Meetings, "Meetings"),
                (Route::meeting(meeting.clone()), "Synthetic lunar planning"),
                (Route::meeting(untitled.clone()), "Untitled meeting"),
            ] {
                state.update(visual, |state, cx| state.navigate(route, cx));
                visual.run_until_parked();
                let expected = if host == HostPlatform::MacOs {
                    title.into()
                } else {
                    format!("{title} - BroScribe")
                };
                assert_eq!(visual.window_title(), Some(expected));
            }
            assert_eq!(
                windows::title_for(host, windows::maintenance_title(host)),
                if host == HostPlatform::MacOs {
                    "Maintenance Mode"
                } else {
                    "Maintenance mode - BroScribe"
                }
            );
        }
        let (error, maintenance, running) = cx.update(|cx| {
            let failure = StartupFailure::new(crate::launch::StartupStage::Config, None);
            (
                open_startup_error_window(failure, |_| {}, cx).unwrap(),
                open_maintenance_window(dir.path().into(), cx).unwrap(),
                open_already_running_window(StatusIconPlace::MenuBar, |_| {}, cx).unwrap(),
            )
        });
        let host = broscribe_platform_native::NativePlatform::host_platform();
        for locale in [Locale::EnUs, Locale::PtBr, Locale::FrFr] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            cx.run_until_parked();
            for (window, title) in [
                (
                    error,
                    i18n::t_in(locale, Key::WindowStartupTitle).to_owned(),
                ),
                (
                    maintenance,
                    windows::title(windows::maintenance_title_in(locale, host)),
                ),
                (
                    running,
                    i18n::t_in(locale, Key::AlreadyRunningTitle).to_owned(),
                ),
            ] {
                let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
                visual.update(|window, cx| window.draw(cx).clear(cx));
                assert_eq!(visual.window_title(), Some(title));
            }
        }
    }

    fn job_button(visual: &mut gpui::VisualTestContext, label: &str) -> Option<Bounds<Pixels>> {
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            gpui::base::test_support::snapshots(window)
                .iter()
                .find(|node| node.label() == Some(label))
                .map(|node| node.bounds())
        })
    }

    fn authorize_daemon_for_tests(state: &Entity<AppState>, visual: &mut gpui::VisualTestContext) {
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        feed.update(visual, |feed, cx| {
            feed.authorize_daemon_for_tests(
                crate::jobs::activity::DaemonActivitySnapshot::default(),
                cx,
            );
            feed.set_queue_snapshot_state_for_tests(
                crate::jobs::activity::QueueSnapshotState::Loaded {
                    queue_unreadable: false,
                    unreadable_job_ids: std::collections::HashSet::new(),
                },
                cx,
            );
        });
    }

    fn authorize_daemon_for_tests_app(state: &Entity<AppState>, cx: &mut TestAppContext) {
        let feed = state.read_with(cx, |state, _| state.activity().clone());
        feed.update(cx, |feed, cx| {
            feed.authorize_daemon_for_tests(
                crate::jobs::activity::DaemonActivitySnapshot::default(),
                cx,
            );
            feed.set_queue_snapshot_state_for_tests(
                crate::jobs::activity::QueueSnapshotState::Loaded {
                    queue_unreadable: false,
                    unreadable_job_ids: std::collections::HashSet::new(),
                },
                cx,
            );
        });
    }

    fn open_activity(visual: &mut gpui::VisualTestContext) {
        kit::dialog_gate::draw(visual);
        let mut trigger = visual.debug_bounds("nav-activity").unwrap();
        if let Some(sidebar) = visual.debug_bounds("main-sidebar")
            && (trigger.bottom() > sidebar.bottom() || trigger.top() < sidebar.top())
        {
            visual.simulate_event(gpui::ScrollEvent {
                position: sidebar.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(
                    px(0.),
                    sidebar.center().y - trigger.center().y,
                )),
                ..Default::default()
            });
            kit::dialog_gate::draw(visual);
            trigger = visual.debug_bounds("nav-activity").unwrap();
        }
        visual.simulate_click(trigger.center(), gpui::Modifiers::default());
        visual.run_until_parked();
    }

    fn legacy_discard_state(cx: &mut TestAppContext, dir: &std::path::Path) -> Entity<AppState> {
        use broscribe_core::cleanup::{self, Doubt, Target};

        let state = shell_state_with_fake_cli(cx, dir, |_, _| {
            Ok(serde_json::json!({
                "target": "session:s-0000a2",
                "discard_preview": {
                    "files": ["synthetic/track.f32"],
                    "token": "synthetic-preview"
                }
            }))
        });
        state.update(cx, |state, cx| {
            let entry = serde_json::json!({
                "target": Target::Session("s-0000a2".into()), "title": "Synthetic recording",
                "items": [{"path": "synthetic/track.f32", "reason": Doubt::ConfirmDiscard}],
                "advice": cleanup::DISCARD_CONFIRM_ADVICE, "at": broscribe_core::schema::now(),
            });
            state
                .library()
                .write(|tx| cleanup::put_pending(tx, &serde_json::from_value(entry).unwrap()))
                .unwrap();
            state.refresh_activity(cx);
        });
        state
    }

    #[gpui::test]
    fn r52_cancel_review_discard_restores_activity_and_button_focus(cx: &mut TestAppContext) {
        use gpui::component::WindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let state = legacy_discard_state(cx, dir.path());
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(gpui::size(px(1440.), px(900.)));
        visual.run_until_parked();
        open_activity(visual);
        let label = "Review discard for Synthetic recording, Discard needs confirmation";
        let bounds = job_button(visual, label).unwrap();
        visual.simulate_click(bounds.center(), gpui::Modifiers::default());
        visual.run_until_parked();
        assert!(visual.update(|window, cx| window.has_active_dialog(cx)));
        kit::dialog_gate::click(visual, "cleanup-dismiss-cancel", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(!window.has_active_dialog(cx));
            window.draw(cx).clear(cx);
            let button = gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| node.label() == Some(label))
                .expect("Review discard is visible in Activity again");
            assert_eq!(button.focused(), Some(true));
        });
    }

    #[gpui::test]
    fn r52_activity_presents_discard_as_needing_confirmation(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = legacy_discard_state(cx, dir.path());
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.run_until_parked();
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.read(tree.find("nav-activity"))
                    .1
                    .contains("1 needs you")
            );
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.name.contains("Discard needs confirmation"))
            );
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| node.role == "Alert" && node.name.contains("Discard"))
            );
        });
    }

    #[cfg(unix)]
    #[gpui::test]
    fn r45_activity_asks_to_restore_an_unreadable_person_profile(cx: &mut TestAppContext) {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let state = shell_state(cx, &root);
        let library = state.read_with(cx, |state, _| state.library().clone());
        let id = library.new_person_id();
        let person = broscribe_core::schema::Person::new(id.clone(), "Synthetic Person");
        library.write(|tx| tx.save_person(&person)).unwrap();
        let profile = library.person_dir(&id).join("person.md");
        fs::set_permissions(&profile, fs::Permissions::from_mode(0o000)).unwrap();

        let err = broscribe_core::ops::with_index(&library, |tx, index| {
            broscribe_core::ops::forget_person(tx, index, id.as_str())
        })
        .unwrap_err();
        assert_eq!(err.code(), "cleanup_pending");
        assert!(profile.is_file());

        state.update(cx, |state, cx| state.refresh_activity(cx));
        let (_, visual) = split_shell(&state, cx);
        visual.run_until_parked();
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let words = tree.read(tree.find("job-failure")).1;
            assert!(
                words.contains("Restore access to the person profile, then choose Try again."),
                "{words}"
            );
        });
    }

    #[gpui::test]
    fn r42_activity_opens_with_only_the_copied_profile_notice(cx: &mut TestAppContext) {
        use broscribe_core::maintenance::{PROFILE_MARKER, profile_id};

        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original");
        let copy = dir.path().join("copy");
        let original_data = resolve_paths(&FakePaths::new(&original)).unwrap().data_dir;
        let copy_data = resolve_paths(&FakePaths::new(&copy)).unwrap().data_dir;
        let _original = crate::test_support::admission(&original_data);
        std::fs::create_dir_all(&copy_data).unwrap();
        for file in [PROFILE_MARKER, ".broscribe-profile-location"] {
            std::fs::copy(original_data.join(file), copy_data.join(file)).unwrap();
        }
        let state = shell_state(cx, &copy);
        assert_ne!(
            profile_id(&original_data).unwrap(),
            profile_id(&copy_data).unwrap()
        );
        state.update(cx, |state, cx| {
            state.navigate(crate::state::Route::Today, cx);
            state.refresh_activity(cx);
        });
        let (_, visual) = split_shell(&state, cx);
        visual.run_until_parked();
        state.read_with(visual, |state, cx| {
            let [item] = state.activity().read(cx).items() else {
                panic!("expected one Activity row");
            };
            assert_eq!(item.id, "profile-copy");
        });
        open_activity(visual);
        for locale in i18n::Locale::ALL {
            visual.update(|window, cx| {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                let (role, label) = tree.read(tree.find("activity-job-profile-copy"));
                assert_eq!(role, "ListItem");
                assert!(label.contains(i18n::t_in(locale, i18n::Key::ActivityReceiptCopied)));
                assert!(label.contains(i18n::t_in(locale, i18n::Key::ActivityBadgeDone)));
                assert!(
                    tree.nodes.iter().any(|node| node.name
                        == i18n::t_in(locale, i18n::Key::ActivityReceiptCopiedScope))
                );
            });
        }
    }

    #[gpui::test]
    fn r69_activity_shows_captions_kept_during_speaker_recheck(cx: &mut TestAppContext) {
        use broscribe_core::learning;
        use broscribe_core::queue::Queue;
        use broscribe_core::schema::{self, Meeting, ProcessingStatus, Source};
        use broscribe_pipeline::reresolve::{self, ReresolveAdmission};
        use broscribe_platform::fakes::FakeProcessProbe;

        for confirmed in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let state = shell_state(cx, dir.path());
            let (lib, data) = state.read_with(cx, |state, _| {
                (state.library().clone(), state.paths().data_dir.clone())
            });
            let config = Config::load(&data).unwrap();
            let id = lib.new_meeting_id().unwrap();
            let mut meeting = Meeting::new(id.clone(), Source::Import, schema::now());
            meeting.processing.status = ProcessingStatus::Done;
            lib.write(|tx| {
                tx.create_meeting_dir(&meeting)?;
                tx.save_meeting(&meeting)
            })
            .unwrap();
            let captions = lib.meeting_dir(&id).unwrap().join("captions.jsonl");
            std::fs::write(&captions, b"synthetic unproven captions").unwrap();
            if confirmed {
                let (plans, _, _) = reresolve::re_resolve_confirmed(&lib, || {
                    let preview = reresolve::preview(
                        &lib,
                        &config.profile.speaker_embedding,
                        None,
                        &config.live,
                        config.readers.speaker_activity_mode(),
                    )?;
                    assert!(preview.meetings.is_empty());
                    Ok(ReresolveAdmission {
                        config,
                        search: String::new(),
                        preview: Some(preview),
                    })
                })
                .unwrap();
                assert!(plans.is_empty());
            } else {
                let request = lib
                    .write(|tx| learning::request(tx, &config.profile.speaker_embedding, None))
                    .unwrap();
                let lease = Queue::open(lib.root())
                    .unwrap()
                    .claim(&lib, &request.job_id, &FakeProcessProbe::new(1))
                    .unwrap()
                    .unwrap();
                let result =
                    broscribe_pipeline::reidentify::run(&lib, &lease, &data, 2, &mut |_| {})
                        .unwrap();
                lease.release(&lib).unwrap();
                assert!(!result.continues);
                assert!(result.changed.is_empty());
            }
            assert_eq!(
                std::fs::read(&captions).unwrap(),
                b"synthetic unproven captions"
            );

            state.update(cx, |state, cx| state.refresh_activity(cx));
            let (_, visual) = split_shell(&state, cx);
            visual.run_until_parked();
            open_activity(visual);
            let tree = visual.update(a11y_tree::draw_and_read);
            let row = tree.find("activity-job-saved-captions");
            assert!(tree.subtree(row).into_iter().any(|ix| {
                tree.nodes[ix]
                    .name
                    .contains("Kept captions.jsonl in place without using it.")
            }));
        }
    }

    #[gpui::test]
    fn deletion_relabels_the_library_and_activity_but_keeps_support_details(
        cx: &mut TestAppContext,
    ) {
        use crate::i18n::{self, Key, Locale};
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let report = serde_json::json!({
            "left_in_place": [{"path": "/synthetic/private/audio.m4a", "reason": "changed"}],
            "left_in_place_details": "synthetic diagnostic"
        });
        state.update(cx, |state, cx| {
            state.meeting_deleted(MeetingId::random(), None, 2, &report, true, cx);
        });
        for locale in [Locale::FrFr, Locale::PtBr, Locale::EnUs] {
            cx.update(|cx| i18n::apply_locale(locale, cx));
            cx.run_until_parked();
            state.read_with(cx, |state, cx| {
                let (words, attention, details, _) = state.meeting_deletion(locale).unwrap();
                assert!(
                    attention && words.contains(i18n::t_in(locale, Key::CommonUntitledMeeting))
                );
                assert!(words.contains(i18n::t_in(locale, Key::DeleteManualSaveFailed)));
                assert!(words.contains("2 ") && !words.contains("private"));
                let feed = state.activity().read(cx);
                let item = feed
                    .items()
                    .iter()
                    .find(|row| row.id.starts_with("removal-result:"))
                    .unwrap();
                assert!(words.starts_with(&item.label));
                assert!(
                    item.progress.words.contains("audio.m4a")
                        && words.contains(&item.progress.words)
                );
                assert_eq!(details, Some("synthetic diagnostic"));
                assert_eq!(feed.cleanup_details(&item.id), details);
            });
        }
        state.update(cx, |state, cx| {
            state.meeting_deleted(
                MeetingId::random(),
                Some("{n}"),
                1,
                &serde_json::Value::Null,
                false,
                cx,
            );
            assert!(
                state
                    .meeting_deletion(Locale::EnUs)
                    .unwrap()
                    .0
                    .starts_with("Deleted “{n}”. 1 leftover file ")
            );
        });
    }

    #[gpui::test]
    fn r38_activity_opens_with_only_completed_retention_results(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_, visual) = split_shell(&state, cx);
        let activity = state.read_with(visual, |state, _| state.activity().clone());
        activity.update(visual, |feed, cx| {
            for name in ["Planning", "Check-in"] {
                feed.maintenance_removal_completed(
                    format!("/synthetic/{name}.wav"),
                    None,
                    move |_| {
                        (
                            format!("Retention · {name}"),
                            format!("These items were left in place. {name}.wav."),
                        )
                    },
                    cx,
                );
            }
        });
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            for name in ["Planning", "Check-in"] {
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.name == format!("Retention · {name}"))
                );
                assert!(
                    tree.nodes
                        .iter()
                        .any(|node| node.name.contains(&format!("{name}.wav")))
                );
            }
        });
    }

    #[gpui::test]
    fn r26_today_summary_tooltip_fits_and_stays_behind_activity(cx: &mut TestAppContext) {
        let clock = cx.executor().clone();
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (data_dir, library) = state.read_with(cx, |state, _| {
            (state.paths().data_dir.clone(), state.library().clone())
        });
        let now = chrono::Utc::now().fixed_offset();
        let id = MeetingId::random();
        let mut meeting = broscribe_core::schema::Meeting::new(
            id.clone(),
            broscribe_core::schema::Source::Import,
            now,
        );
        meeting.title = Some("Synthetic observatory report".into());
        meeting.enrichment = Some(serde_json::from_value(serde_json::json!({
            "provider": "synthetic",
            "created_at": now,
            "summary": "Volunteers will compare the telescope measurements at sunrise and send the resulting charts. ".repeat(3),
        })).unwrap());
        broscribe_core::ops::with_index(&library, |tx, index| {
            tx.create_meeting_dir(&meeting)?;
            tx.save_meeting(&meeting)?;
            index.upsert_meeting(tx, &meeting)
        })
        .unwrap();
        let saved = save_reading_size(&data_dir, ReadingSize::Largest);
        state.update(cx, |state, cx| {
            state.set_config(saved, cx);
            state.navigate(Route::Today, cx);
        });
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        kit::resize(visual, 1440., 900.);
        authorize_daemon_for_tests(&state, visual);
        state.update(visual, |state, cx| {
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: "j-synthetic".into(),
                    kind: "record-final".into(),
                    meeting_id: None,
                    phase: "started".into(),
                    fraction: None,
                    failure_attempt: None,
                    message: None,
                },
                cx,
            )
        });
        kit::dialog_gate::draw(visual);
        let card_bounds = |visual: &mut gpui::VisualTestContext| {
            visual.update(|window, cx| {
                crate::ui::a11y_tree::draw_and_read(window, cx);
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.label().is_some_and(|label| {
                            label.starts_with("Open Synthetic observatory report")
                        })
                    })
                    .unwrap()
                    .bounds()
            })
        };
        let page = visual.debug_bounds("today-page").unwrap();
        let card = card_bounds(visual);
        if card.center().y > page.bottom() - px(20.) {
            visual.simulate_event(gpui::ScrollEvent {
                position: page.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(
                    px(0.),
                    page.center().y - card.center().y,
                )),
                ..Default::default()
            });
            kit::dialog_gate::draw(visual);
        }
        let card = card_bounds(visual);
        let hover = gpui::point(card.right() - px(2.), card.center().y);
        let tooltips = |visual: &mut gpui::VisualTestContext| {
            visual.simulate_mouse_move(hover, None, gpui::Modifiers::none());
            visual.run_until_parked();
            clock.advance_clock(std::time::Duration::from_secs(2));
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
                tree.nodes.into_iter().any(|node| node.role == "Tooltip")
            })
        };
        assert!(
            tooltips(visual),
            "hovering {hover:?} in card {card:?} and page {page:?} must show the summary"
        );
        let tip = visual.debug_bounds("meeting-preview-tooltip").unwrap();
        let viewport =
            visual.update(|window, _| Bounds::new(Default::default(), window.viewport_size()));
        assert_eq!(viewport.intersect(&tip), tip);
        assert!(tip.size.height > px(64.), "summary must wrap: {tip:?}");
        open_activity(visual);
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::Activity
        );
        assert!(
            !tooltips(visual),
            "navigating to Activity must hide the meeting summary tooltip"
        );
        visual.dispatch_action(crate::menu::NavigateBack);
        visual.run_until_parked();
        assert!(
            tooltips(visual),
            "returning from Activity restores the summary tooltip"
        );
        visual.update(|window, cx| {
            main.update(cx, |main, cx| {
                main.host = HostPlatform::Linux;
                main.open_main_menu(true, window, cx);
            });
            let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("meeting-preview-tooltip").is_empty());
        });
    }

    #[gpui::test]
    fn r27_activity_names_the_target_and_kind_of_each_removal(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let name = "Synthetic person";
        let other_name = "Synthetic colleague";
        let person = broscribe_core::PersonId::parse("p-000001").unwrap();
        let other = broscribe_core::PersonId::parse("p-000002").unwrap();
        state.update(cx, |state, cx| {
            let lib = state.library();
            for (target, name, reason) in [
                (Target::Person(person.clone()), name, Doubt::Unreadable),
                (Target::Readings(person.clone()), name, Doubt::InUse),
                (Target::Person(other), other_name, Doubt::Unreadable),
            ] {
                let entry = PendingEntry {
                    target,
                    title: Some(name.into()),
                    items: vec![PendingItem {
                        path: lib.root().join("synthetic"),
                        reason,
                    }],
                    advice: cleanup::ADVICE.into(),
                    at: broscribe_core::schema::now(),
                    profile: None,
                    origin_profile: None,
                    dismissed_at: None,
                    identity: Default::default(),
                    capture_files: None,
                    delete_now: false,
                    untouched: false,
                    preview_only: false,
                };
                lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
            }
            state
                .activity()
                .update(cx, |feed, cx| feed.refresh(lib, cx));
        });
        let (_, visual) = split_shell(&state, cx);
        visual.run_until_parked();
        open_activity(visual);
        for (name, operation) in [
            (name, "Forgetting a person needs attention"),
            (name, "Kept voice readings removal waiting"),
            (other_name, "Forgetting a person needs attention"),
        ] {
            for action in ["Try again", "Copy details"] {
                assert!(job_button(visual, &format!("{action} for {name}, {operation}")).is_some());
            }
            assert!(job_button(visual, &format!("Dismiss for {name}, {operation}")).is_none());
        }
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let waits: usize = tree
                .all("job-progress-words")
                .into_iter()
                .map(|node| {
                    tree.read(node)
                        .1
                        .matches("Waiting for the job to finish.")
                        .count()
                })
                .sum();
            assert_eq!(waits, 1);
            for node in tree.all("job-failure") {
                assert!(
                    tree.read(node)
                        .1
                        .contains("Some items may already have been removed.")
                );
            }
        });
    }

    #[gpui::test]
    fn r25_activity_dismisses_the_request_and_shows_a_later_occurrence(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

        let dir = tempfile::tempdir().unwrap();
        let pending = dir.path().join("lib").join(cleanup::PENDING_FILE);
        let state = shell_state_with_fake_cli(cx, dir.path(), {
            let pending = pending.clone();
            move |req, _| {
                if req
                    .full_joined()
                    .contains("cleanup dismiss person:p-000001")
                {
                    std::fs::remove_file(&pending)
                        .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                }
                Ok(serde_json::json!({"state": "dismissed"}))
            }
        });
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let path = lib.root().join("synthetic");
        std::fs::write(&path, "keep").unwrap();
        let mut entry = PendingEntry {
            target: Target::Person(broscribe_core::PersonId::parse("p-000001").unwrap()),
            title: Some("Synthetic person".into()),
            items: vec![PendingItem {
                path: path.clone(),
                reason: Doubt::Unreadable,
            }],
            advice: cleanup::ADVICE.into(),
            at: broscribe_core::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: true,
            preview_only: false,
        };
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        state.update(cx, |state, cx| state.refresh_activity(cx));
        let (_, visual) = split_shell(&state, cx);
        visual.run_until_parked();
        open_activity(visual);
        kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        visual.run_until_parked();
        assert!(!pending.is_file(), "Dismiss must drop the pending request");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "keep");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-feedback")),
                ("Status", "Removal request dismissed. Nothing was removed.")
            );
        });
        entry.at += std::time::Duration::from_secs(2);
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        for action in ["Try again", "Dismiss"] {
            assert!(
                job_button(
                    visual,
                    &format!("{action} for Synthetic person, Forgetting a person needs attention")
                )
                .is_some()
            );
        }
    }

    #[gpui::test]
    fn r58_activity_reports_storage_receipt_dismissal(cx: &mut TestAppContext) {
        use broscribe_core::activity::CleanupReceipt;

        let dir = tempfile::tempdir().unwrap();
        let receipt_slot = Arc::new(std::sync::OnceLock::<std::path::PathBuf>::new());
        let state = shell_state_with_fake_cli(cx, dir.path(), {
            let receipt_slot = receipt_slot.clone();
            move |req, _| {
                if req
                    .full_joined()
                    .contains("cleanup dismiss scheduled-storage")
                {
                    let Some(receipt) = receipt_slot.get() else {
                        return Err(crate::jobs::CliError::new("io", "receipt not ready"));
                    };
                    std::fs::remove_file(receipt)
                        .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                    Ok(serde_json::json!({"state": "dismissed", "target": "scheduled-storage"}))
                } else {
                    crate::test_support::cli_result_raw(0, b"")
                }
            }
        });
        let lib = state.read_with(cx, |state, _| state.library().clone());
        CleanupReceipt::publish_scheduled_storage(
            &lib,
            "Synthetic stop".into(),
            "".into(),
            true,
            &(),
        )
        .unwrap();
        let receipt_dir = lib.cleanup_data_dir().map_or_else(
            || lib.root().join(broscribe_core::paths::INDEX_DIR),
            |data| data.join(CleanupReceipt::DIR),
        );
        let receipt = std::fs::read_dir(receipt_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json"))
            .unwrap();
        receipt_slot.set(receipt.clone()).unwrap();
        state.update(cx, |state, cx| state.refresh_activity(cx));
        let (_, visual) = split_shell(&state, cx);
        visual.run_until_parked();
        open_activity(visual);
        kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        visual.run_until_parked();
        assert!(!receipt.exists());
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-feedback")),
                ("Status", "Storage rule receipt dismissed.")
            );
            assert!(tree.all("job-dismiss").is_empty());
        });
    }

    #[gpui::test]
    fn r62_activity_older_recordings_notice_opens_library_and_ok_dismisses_forever(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::{
            config::{Config, Retention},
            ledger::{Kind, Owner, Store, older},
            schema::{
                self, Handling, Meeting, ProcessingStatus, Recording, RecordingState, Source,
            },
        };

        let dir = tempfile::tempdir().unwrap();
        let notice_slot = Arc::new(std::sync::OnceLock::<std::path::PathBuf>::new());
        let state = shell_state_with_fake_cli(cx, dir.path(), {
            let notice_slot = notice_slot.clone();
            move |req, _| {
                if req
                    .full_joined()
                    .contains(&format!("cleanup dismiss {}", older::ROW))
                {
                    let Some(notice) = notice_slot.get() else {
                        return Err(crate::jobs::CliError::new("io", "notice not ready"));
                    };
                    std::fs::write(notice, r#"{"shown":true,"dismissed":true}"#)
                        .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                    Ok(serde_json::json!({"state": "dismissed", "target": older::ROW}))
                } else {
                    crate::test_support::cli_result_raw(0, b"")
                }
            }
        });
        let (lib, data_dir) = state.read_with(cx, |state, _| {
            (state.library().clone(), state.paths().data_dir.clone())
        });
        for title in ["Legacy one", "Legacy two"] {
            let id = lib.new_meeting_id().unwrap();
            let mut meeting = Meeting::new(id.clone(), Source::Import, schema::now());
            meeting.title = Some(title.into());
            meeting.processing.status = ProcessingStatus::Done;
            meeting.recording = Some(Recording {
                path: std::path::PathBuf::from("audio.m4a"),
                handling: Handling::Copy,
                state: RecordingState::Available,
                original_path: None,
                sha256: "a".repeat(64),
                source_sha256: None,
                bytes: 64,
                retention_override: None,
                delete_after: None,
                sources: Vec::new(),
            });
            let meeting_dir = lib
                .write(|tx| {
                    let dir = tx.create_meeting_dir(&meeting)?;
                    tx.save_meeting(&meeting)?;
                    Ok(dir)
                })
                .unwrap();
            let audio = meeting_dir.join("audio.m4a");
            std::fs::write(&audio, b"synthetic legacy audio").unwrap();
            let store = Store::library(lib.root());
            let owner = Owner::Meeting(id);
            store.record(&owner, &audio, Kind::Recording).unwrap();
            store
                .update(&owner, |ledger| {
                    ledger
                        .entries
                        .iter_mut()
                        .for_each(|entry| entry.legacy = Some(true));
                })
                .unwrap();
        }
        let mut config = Config::default();
        config.library = Some(lib.root().to_path_buf());
        config.retention = Retention::DeleteAfterDays { days: 30 };
        config.save(&data_dir).unwrap();

        let activity_dir = data_dir.join(broscribe_core::activity::CleanupReceipt::DIR);
        state.update(cx, |state, cx| state.refresh_activity(cx));
        let (_, visual) = split_shell(&state, cx);
        visual.run_until_parked();
        let notice_file = std::fs::read_dir(&activity_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("cleanup-receipt-older-recordings-")
            })
            .expect("notice state file written in profile data dir");
        notice_slot.set(notice_file).unwrap();

        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.nodes.iter().any(|node| {
                node.name.contains(
                    "Your Storage rule applies to recordings made after you updated BroScribe. 2 older recordings stay on your disk; delete them yourself if you no longer need them.",
                )
            }));
            assert_eq!(
                tree.read(tree.find("job-show-folder")),
                ("Button", "Show folder, Older recordings")
            );
            assert_eq!(
                tree.read(tree.find("job-ok")),
                ("Button", "OK, Older recordings")
            );
            assert!(tree.all("job-copy-details").is_empty());
            assert!(tree.all("job-review").is_empty());
            assert!(tree.all("job-not-now").is_empty());
        });

        // Show folder opens the library folder.
        let _ = crate::views::export::take_last_file_action();
        kit::dialog_gate::click(visual, "job-show-folder", Role::Button);
        visual.run_until_parked();
        assert_eq!(
            crate::views::export::take_last_file_action(),
            Some(crate::views::export::LastFileAction::OpenWithSystem(
                lib.root().to_path_buf(),
            ))
        );

        // OK dismisses the notice forever.
        kit::dialog_gate::click(visual, "job-ok", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-feedback")),
                ("Status", "Older recordings notice dismissed.")
            );
            assert!(tree.all("job-ok").is_empty());
            assert!(tree.all("job-show-folder").is_empty());
        });
        visual.update(|_window, cx| {
            state.update(cx, |state, cx| state.refresh_activity(cx));
        });
        visual.run_until_parked();
        visual.update(|_window, cx| {
            assert!(
                !state
                    .read(cx)
                    .activity()
                    .read(cx)
                    .items()
                    .iter()
                    .any(|item| item.id == older::ROW)
            );
        });
    }

    #[gpui::test]
    fn r27_activity_keeps_the_last_removal_retry_result(cx: &mut TestAppContext) {
        assert_removal_retry_feedback(cx, false);
    }

    #[gpui::test]
    fn r43_activity_foreign_dismiss_cancel_restores_the_row_at_standard(cx: &mut TestAppContext) {
        r31_activity_foreign_dismiss(cx, ReadingSize::Standard, false);
    }

    #[gpui::test]
    fn r43_activity_foreign_dismiss_cancel_restores_the_row_at_largest(cx: &mut TestAppContext) {
        r31_activity_foreign_dismiss(cx, ReadingSize::Largest, true);
    }

    fn r31_activity_foreign_dismiss(cx: &mut TestAppContext, size: ReadingSize, discard: bool) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state_with_fake_cli(cx, dir.path(), |_, _| {
            Ok(serde_json::json!({"state": "dismissed"}))
        });
        let id = broscribe_core::MeetingId::parse("m-000001").unwrap();
        state.update(cx, |state, cx| {
            let saved = save_reading_size(&state.paths().data_dir, size);
            state.set_config(saved, cx);
            let lib = state
                .library()
                .clone()
                .with_cleanup_profile(&dir.path().join("other-profile"));
            let entry = PendingEntry {
                target: if discard {
                    Target::Session("s-1234".into())
                } else {
                    Target::Meeting(id)
                },
                title: Some("Synthetic meeting".into()),
                items: vec![PendingItem {
                    path: lib.root().join("synthetic"),
                    reason: Doubt::Unreadable,
                }],
                advice: cleanup::ADVICE.into(),
                at: broscribe_core::schema::now(),
                profile: None,
                origin_profile: None,
                dismissed_at: None,
                identity: Default::default(),
                capture_files: None,
                delete_now: false,
                untouched: true,
                preview_only: false,
            };
            lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
            state.refresh_activity(cx);
        });
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(gpui::size(px(1440.), px(900.)));
        kit::use_text_size(visual, size);
        visual.run_until_parked();
        open_activity(visual);
        if !discard {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("nav-activity")).1,
                    "Activity, 1 needs you"
                );
            });
        }
        let kind = if discard {
            Target::Session("s-1234".into()).heading()
        } else {
            "Meeting deletion needs attention"
        };
        let expected =
            format!("Dismiss request from another profile for Synthetic meeting, {kind}");
        let button = job_button(visual, &expected).expect("named dismissal action");
        visual.simulate_click(button.center(), gpui::Modifiers::default());
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("cleanup-dismiss-title")).1,
                if discard {
                    "Dismiss the recording discard request for “Synthetic meeting”?"
                } else {
                    "Dismiss the meeting deletion request for “Synthetic meeting”?"
                }
            );
            assert_eq!(
                tree.read(tree.find("cleanup-dismiss-explanation")).1,
                "Nothing will be deleted."
            );
            assert!(tree.all("confirmation-irreversible").is_empty());
            if discard {
                assert!(
                    tree.read(tree.find("cleanup-dismiss-keeps"))
                        .1
                        .contains("kept so BroScribe can transcribe it and save it as a meeting")
                );
            }
        });
        assert!(
            visual.update(|window, cx| window.has_active_dialog(cx)),
            "{size:?}"
        );
        let viewport =
            visual.update(|window, _| Bounds::new(Default::default(), window.viewport_size()));
        for id in ["cleanup-dismiss-cancel", "cleanup-dismiss-confirm"] {
            let control = visual.debug_bounds(id).expect(id);
            assert_eq!(viewport.intersect(&control), control, "{size:?} {id}");
        }
        if discard {
            visual.simulate_keystrokes("escape");
            kit::dialog_gate::draw(visual);
        } else {
            kit::dialog_gate::click(visual, "cleanup-dismiss-cancel", Role::Button);
        }
        assert!(
            !visual.update(|window, cx| window.has_active_dialog(cx)),
            "{size:?}"
        );
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::Activity
        );
        assert!(job_button(visual, &expected).is_some());
        let enter = visual.update(|_, cx| {
            gpui::Keystroke::parse_with_os("enter", cx.platform_info().os).unwrap()
        });
        visual.simulate_event(gpui::KeyDownEvent {
            keystroke: enter.clone(),
            is_held: false,
            prefer_character_input: false,
        });
        visual.simulate_event(gpui::KeyUpEvent { keystroke: enter });
        kit::dialog_gate::draw(visual);
        assert!(visual.update(|window, cx| window.has_active_dialog(cx)));
        kit::dialog_gate::click(visual, "cleanup-dismiss-confirm", Role::Button);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-feedback")).1,
                "Removal request dismissed. Nothing was removed."
            );
        });
    }

    #[gpui::test]
    fn r27_activity_removal_retry_wait_has_no_clock(cx: &mut TestAppContext) {
        assert_removal_retry_feedback(cx, true);
    }

    fn assert_removal_retry_feedback(cx: &mut TestAppContext, waiting: bool) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};

        let dir = tempfile::tempdir().unwrap();
        let pending = dir.path().join("lib").join(cleanup::PENDING_FILE);
        let wait_message = "Waiting for the job to finish.";
        let reply = if waiting {
            serde_json::json!({"state": "in_use", "waiting": wait_message})
        } else {
            serde_json::json!({"state": "deleted"})
        };
        let state = shell_state_with_fake_cli(cx, dir.path(), {
            let pending = pending.clone();
            move |req, _| {
                if req.full_joined().contains("cleanup retry person:p-000001") {
                    if !waiting {
                        std::fs::remove_file(&pending)
                            .map_err(|e| crate::jobs::CliError::new("io", e.to_string()))?;
                    }
                    Ok(reply.clone())
                } else {
                    crate::test_support::cli_result_raw(0, b"")
                }
            }
        });
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let entry = PendingEntry {
            target: Target::Person(broscribe_core::PersonId::parse("p-000001").unwrap()),
            title: Some("Synthetic person".into()),
            items: vec![PendingItem {
                path: lib.root().join("synthetic"),
                reason: Doubt::InUse,
            }],
            advice: "Try again when it finishes.".into(),
            at: broscribe_core::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: true,
            preview_only: false,
        };
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        state.update(cx, |state, cx| state.refresh_activity(cx));
        let clock = cx.executor().clone();
        let (_, visual) = split_shell(&state, cx);
        open_activity(visual);
        kit::dialog_gate::click(visual, "job-try-again", Role::Button);
        assert_eq!(pending.is_file(), waiting);
        clock.advance_clock(std::time::Duration::from_secs(3));
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-feedback")),
                ("Status", if waiting { wait_message } else { "Deleted." })
            );
            assert!(tree.all("pending-elapsed").is_empty());
        });
        if !waiting {
            assert!(visual.debug_bounds("nav-activity-badge").is_none());
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("nav-activity")),
                    ("ListItem", "Activity")
                );
                assert!(tree.all("activity-jobs").is_empty());
            });
        }
        for locale in [Locale::PtBr, Locale::FrFr] {
            state.update(visual, |state, cx| {
                let mut config = state.config().clone();
                config.app.language = broscribe_core::config::AppLanguage::Fixed(locale);
                state.set_config(config, cx);
            });
            visual.run_until_parked();
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                let key = if waiting {
                    i18n::Key::CleanupWaitingJob
                } else {
                    i18n::Key::ActivityCleanupDeleted
                };
                assert_eq!(
                    tree.read(tree.find("activity-feedback")),
                    ("Status", i18n::t_in(locale, key))
                );
            });
        }
    }

    #[gpui::test]
    fn activity_is_hidden_when_idle_and_opens_every_job_from_the_toolbar(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = split_shell(&state, cx);
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("nav-activity-badge").is_none());
        assert!(visual.debug_bounds("main-status-bar").is_none());
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("nav-activity")),
                ("ListItem", "Activity")
            );
        });
        authorize_daemon_for_tests(&state, visual);
        for (idx, kind) in ["enrich", "refresh-vectors", "record-final"]
            .into_iter()
            .enumerate()
        {
            state.update(visual, |state, cx| {
                state.daemon_progress(
                    &broscribe_ipc::JobProgress {
                        job_id: format!("synthetic-{idx}"),
                        kind: kind.into(),
                        phase: "progress".into(),
                        meeting_id: None,
                        fraction: Some(0.42),
                        failure_attempt: None,
                        message: None,
                    },
                    cx,
                );
            });
        }
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        // D31: full sidebar hides the Activity badge when only running/queued work exists.
        assert!(visual.debug_bounds("nav-activity-badge").is_none());
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("activity-jobs").is_empty());
            assert_eq!(
                tree.read(tree.find("nav-activity")),
                ("ListItem", "Activity, 3 in progress")
            );
            main.read(cx).sidebar_rows[SidebarPlace::Activity as usize]
                .clone()
                .focus(window, cx);
        });
        super::transient_editors::check::press(visual, "enter");
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Activity);
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-jobs")),
                ("List", "Background jobs")
            );
            for (idx, label) in [
                (0, "Generating summary, In progress"),
                (1, "Refreshing search, In progress"),
                (2, "Transcribing a recording, In progress"),
            ] {
                let row = tree.find(&format!("activity-job-synthetic-{idx}"));
                assert_eq!(tree.read(row), ("ListItem", label));
                assert!(
                    tree.subtree(row)
                        .into_iter()
                        .any(|i| { tree.read(i) == ("Label", "In progress") }),
                    "an event's own percent is not shown"
                );
            }
            assert!(
                tree.nodes
                    .iter()
                    .any(|node| node.role == "Main" && node.name == "Activity")
            );
        });
    }

    #[gpui::test]
    fn activity_counts_use_neutral_warning_and_failure_colours(cx: &mut TestAppContext) {
        use broscribe_core::activity::{
            ActivityItem, ActivityKind, ActivityProgress, ActivityState,
        };
        use gpui::component::ActiveTheme as _;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_, visual) = split_shell(&state, cx);
        let activity = state.read_with(visual, |state, _| state.activity().clone());
        for (status, count, words, has_badge) in [
            (ActivityState::Running, 1, "1 in progress", false),
            (ActivityState::Queued, 1, "1 queued", false),
            (ActivityState::DoneWithProblems, 1, "1 needs you", true),
            (ActivityState::DoneWithProblems, 2, "2 need you", true),
            (ActivityState::Failed, 1, "1 needs you", true),
        ] {
            activity.update(visual, |feed, cx| {
                let rows = (0..count)
                    .map(|id| ActivityItem {
                        id: format!("synthetic-{id}"),
                        kind: ActivityKind::Other,
                        label: "Synthetic activity".into(),
                        meeting: None,
                        target: None,
                        state: status,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: String::new(),
                        },
                        started_at: broscribe_core::schema::now(),
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        actions: Vec::new(),
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: None,
                    })
                    .collect();
                feed.set_local_items("synthetic", rows, cx);
            });
            kit::dialog_gate::draw(visual);
            let indicator = visual.debug_bounds("nav-activity-badge");
            assert_eq!(indicator.is_some(), has_badge, "{status:?} badge presence");
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("nav-activity")).1,
                    format!("Activity, {words}")
                );
                let Some(indicator) = indicator else {
                    return;
                };
                let indicator = indicator.scale(window.scale_factor());
                let colours = brand::brand(cx);
                let (fill, border) = match status {
                    ActivityState::DoneWithProblems => (colours.badge, colours.badge),
                    ActivityState::Failed => (colours.danger_soft, colours.danger_border),
                    _ => (cx.theme().muted, cx.theme().muted),
                };
                let quads = window.painted_quads();
                let mut badge = quads.iter().filter(|quad| quad.bounds == indicator);
                assert!(
                    badge.clone().any(|quad| quad.background == fill.into()),
                    "{status:?} fill"
                );
                assert!(
                    badge.any(|quad| quad.border_color == border),
                    "{status:?} border"
                );
            });
        }
    }

    #[gpui::test]
    fn r14_activity_dismisses_one_partial_run_and_keeps_the_next(cx: &mut TestAppContext) {
        use broscribe_core::activity::{
            ActivityItem, ActivityKind, ActivityProgress, ActivityState,
        };

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let saved = save_reading_size(&data_dir, ReadingSize::Largest);
        state.update(cx, |state, cx| state.set_config(saved, cx));
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        kit::use_text_size(visual, ReadingSize::Largest);
        let activity = state.read_with(visual, |state, _| state.activity().clone());
        let set_run = |visual: &mut gpui::VisualTestContext, attempt: &str| {
            activity.update(visual, |feed, cx| {
                feed.set_local_items(
                    "synthetic-index-rebuild",
                    vec![ActivityItem {
                        id: "synthetic-index-rebuild".into(),
                        kind: ActivityKind::SearchRefresh,
                        label: "Index rebuilt · some updates skipped".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::DoneWithProblems,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "Permission denied.".into(),
                        },
                        started_at: broscribe_core::schema::now(),
                        failure_attempt: Some(attempt.into()),
                        needs_model: false,
                        holds_only_copy: false,
                        actions: Vec::new(),
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: None,
                    }],
                    cx,
                );
            });
        };
        set_run(visual, "1");
        open_activity(visual);
        let dismiss = job_button(visual, "Dismiss, Index rebuilt · some updates skipped").unwrap();
        let row = visual
            .debug_bounds("activity-row-synthetic-index-rebuild")
            .unwrap();
        assert!(
            row.contains(&dismiss.origin)
                && dismiss.right() <= row.right()
                && dismiss.bottom() <= row.bottom(),
            "Dismiss {dismiss:?} must fit in the Activity row {row:?}"
        );
        kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("nav-activity-badge").is_none());
        set_run(visual, "2");
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("job-progress-words")).1,
                "Permission denied."
            );
            assert_eq!(tree.read(tree.find("job-dismiss")).0, "Button");
        });
    }

    #[gpui::test]
    fn r14_activity_double_click_waits_for_durable_retry_and_cancel_refresh(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::queue::{ENRICH_KIND, JobState, Queue};

        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let lib = Library::open(dir.path().join("lib")).unwrap();
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    config,
                    lib.clone(),
                    {
                        let calls = calls.clone();
                        move |req, _| {
                            crate::test_support::append_log_line(&calls, &req.full_joined());
                            Ok(serde_json::json!({}))
                        }
                    },
                ),
                cx,
            )
        });
        state.update(cx, |state, cx| state.set_local_jobs_allowed(false, cx));
        crate::test_support::open_meetings(&state, cx);
        let meeting = split_meeting(&state, "Synthetic telescope review", cx);
        let queue = Queue::open(lib.root()).unwrap();
        let id = lib
            .write(|tx| {
                let job = queue.enqueue(
                    tx,
                    ENRICH_KIND,
                    meeting.as_str(),
                    serde_json::json!({"meeting_id": meeting, "interactive": true}),
                )?;
                queue.set_state(tx, &job, JobState::Failed, Some("synthetic failure".into()))?;
                Ok(job)
            })
            .unwrap();
        let (_, visual) = split_shell(&state, cx);
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        let refresh = |visual: &mut gpui::VisualTestContext| {
            feed.update(visual, |feed, cx| feed.refresh(&lib, cx));
            visual.run_until_parked();
        };
        refresh(visual);
        open_activity(visual);
        let count = |command: &str| {
            std::fs::read_to_string(&calls)
                .unwrap()
                .lines()
                .filter(|line| line.contains(command))
                .count()
        };
        let click = |visual: &mut gpui::VisualTestContext, label: &str| {
            let button = job_button(visual, label).unwrap_or_else(|| panic!("missing {label}"));
            visual.simulate_click(button.center(), gpui::Modifiers::default());
            visual.run_until_parked();
        };
        let click_twice = |visual: &mut gpui::VisualTestContext, label: &str| {
            click(visual, label);
            // The fake CLI answered, but the queue still reports the old run.
            click(visual, label);
        };
        click_twice(
            visual,
            "Try again, Summary failed · Synthetic telescope review",
        );
        assert_eq!(count("enrich"), 1);

        // A new queue run enables its own cancellation. Its successful answer
        // is guarded too while the durable row continues to offer Cancel.
        lib.write(|tx| {
            queue.restart_finished(
                tx,
                ENRICH_KIND,
                meeting.as_str(),
                serde_json::json!({"meeting_id": meeting}),
            )
        })
        .unwrap();
        refresh(visual);
        click_twice(
            visual,
            "Cancel, Generating summary · Synthetic telescope review",
        );
        assert_eq!(count("queue cancel"), 1);
        visual
            .executor()
            .advance_clock(std::time::Duration::from_secs(5));
        visual.run_until_parked();
        click(
            visual,
            "Cancel, Generating summary · Synthetic telescope review",
        );
        assert_eq!(count("queue cancel"), 2, "the receipt times out");
        assert_eq!(queue.get(&id).unwrap().state, JobState::Queued);
    }

    #[gpui::test]
    fn activity_double_click_retries_a_partial_import_once_and_keeps_open(cx: &mut TestAppContext) {
        use crate::views::import_sheet::{ImportRequest, ImportRuns};

        let dir = tempfile::tempdir().unwrap();
        let meeting = broscribe_core::MeetingId::random();
        let report = serde_json::json!({
            "imported": [{"meeting_id": meeting, "title": "Synthetic meeting"}],
            "failed": [{"code": "decode", "message": "Synthetic unreadable audio"}]
        });
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    config,
                    Library::open(dir.path().join("lib")).unwrap(),
                    move |_, _| Ok(report.clone()),
                ),
                cx,
            )
        });
        crate::test_support::open_meetings(&state, cx);
        let runs = cx.update(ImportRuns::global);
        let (_, visual) = split_shell(&state, cx);
        let folder = dir.path().join("synthetic-folder");
        state.update(visual, |state, cx| {
            state.start_imports(
                vec![ImportRequest {
                    kind: broscribe_core::schema::ImportKind::Meeting,
                    path: folder,
                    handling: broscribe_core::schema::Handling::Copy,
                    language: None,
                    title: None,
                    date: None,
                    participants: Vec::new(),
                    manifest: false,
                }],
                &runs,
                cx,
            );
        });
        visual.run_until_parked();
        let original = runs.read_with(visual, |runs, _| runs.runs()[0].id);
        open_activity(visual);
        let retry = job_button(
            visual,
            "Try again, Import finished · some recordings skipped · Synthetic meeting",
        )
        .unwrap();
        // Deliver both clicks before another frame. Both hit the original
        // button, even if a replacement would take its place on the next draw.
        visual.update(|window, cx| {
            let position = retry.center();
            for click_count in [1, 2] {
                window.dispatch_event(
                    gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                        position,
                        modifiers: Default::default(),
                        button: gpui::MouseButton::Left,
                        click_count,
                        first_mouse: false,
                    }),
                    cx,
                );
                window.dispatch_event(
                    gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                        position,
                        modifiers: Default::default(),
                        button: gpui::MouseButton::Left,
                        click_count,
                    }),
                    cx,
                );
            }
        });
        visual.run_until_parked();
        runs.read_with(visual, |runs, _| assert_eq!(runs.runs().len(), 2));
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::Activity
        );
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let row = tree.find(&format!("activity-job-import-sheet:{original}"));
            let names: Vec<_> = tree
                .subtree(row)
                .into_iter()
                .map(|id| tree.read(id).1)
                .collect();
            assert!(
                names.contains(&"Open meeting Synthetic meeting"),
                "{names:?}"
            );
            assert!(
                names.iter().all(|name| !name.starts_with("Try again")),
                "{names:?}"
            );
        });
    }

    #[gpui::test]
    fn dismissing_the_meetings_summary_keeps_the_unfinished_manifest_retry(
        cx: &mut TestAppContext,
    ) {
        unfinished_manifest_retry(
            cx,
            broscribe_pipeline::batch::BatchSummary {
                meetings: 1,
                busy: 1,
                ..Default::default()
            },
        );
    }

    #[gpui::test]
    fn a_manifest_whose_hints_changed_is_unfinished_and_can_be_retried(cx: &mut TestAppContext) {
        unfinished_manifest_retry(cx, broscribe_pipeline::batch::BatchSummary {
            meetings: 1,
            rerun_requested: true,
            notes: vec!["job synthetic: hints changed in another manifest; rerun this manifest to regenerate its checkpoint".into()],
            ..Default::default()
        });
    }

    fn unfinished_manifest_retry(
        cx: &mut TestAppContext,
        report: broscribe_pipeline::batch::BatchSummary,
    ) {
        use crate::views::import_sheet::{ImportRequest, ImportRuns};

        let dir = tempfile::tempdir().unwrap();
        let report = serde_json::to_value(&report).unwrap();
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init_fake(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    config,
                    Library::open(dir.path().join("lib")).unwrap(),
                    move |_, _| Ok(report.clone()),
                ),
                cx,
            )
        });
        crate::test_support::open_meetings(&state, cx);
        let runs = cx.update(ImportRuns::global);
        let (_, visual) = split_shell(&state, cx);
        let path = dir.path().join("synthetic.json");
        state.update(visual, |state, cx| {
            state.start_imports(
                vec![ImportRequest {
                    kind: broscribe_core::schema::ImportKind::Meeting,
                    path: path.clone(),
                    handling: broscribe_core::schema::Handling::Copy,
                    language: None,
                    title: None,
                    date: None,
                    participants: Vec::new(),
                    manifest: true,
                }],
                &runs,
                cx,
            );
        });
        visual.run_until_parked();
        let original = runs.read_with(visual, |runs, _| runs.runs()[0].id);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("library-import-summary")),
                ("Status", "Import unfinished")
            );
        });
        kit::dialog_gate::click(visual, "library-import-dismiss", Role::Button);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("library-import-summary").is_empty());
        });

        open_activity(visual);
        assert!(job_button(visual, "Show import synthetic.json").is_none());
        let retry = job_button(visual, "Try again synthetic.json").unwrap();
        visual.simulate_click(retry.center(), Default::default());
        visual.run_until_parked();
        runs.read_with(visual, |runs, _| {
            assert_eq!(runs.runs().len(), 2);
            assert_eq!(runs.runs()[0].id, original);
            assert!(!runs.runs()[0].can_retry());
            let visible = runs.summary_runs().collect::<Vec<_>>();
            assert_eq!(visible.len(), 1);
            assert_ne!(visible[0].id, original);
            assert_eq!(visible[0].path, path);
        });
    }

    #[gpui::test]
    fn activity_generation_rows_keep_the_transcript_recovery_from_queue_and_events(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::publication::TRANSCRIPT_CHANGED;
        use broscribe_core::queue::{ENRICH_KIND, JobState, Queue, TEMPLATE_KIND};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let queue = Queue::open(lib.root()).unwrap();
        let (_, visual) = split_shell(&state, cx);
        for (kind, title, heading, expected) in [
            (
                ENRICH_KIND,
                "Summary failed",
                "Summary failed.",
                crate::i18n::t_in(
                    crate::i18n::Locale::EnUs,
                    crate::i18n::Key::FeedbackCauseTranscriptChanged,
                ),
            ),
            (
                TEMPLATE_KIND,
                "Template failed",
                "Template failed.",
                "The transcript changed. Run the template again.",
            ),
        ] {
            let job = lib
                .write(|tx| {
                    let id =
                        queue.enqueue(tx, kind, kind, serde_json::json!({"interactive": true}))?;
                    queue.set_state(tx, &id, JobState::Failed, Some(TRANSCRIPT_CHANGED.into()))?;
                    Ok(id)
                })
                .unwrap();
            let row_id = format!("activity-job-{job}");
            let assert_recovery = |visual: &mut gpui::VisualTestContext, prefix: &str| {
                let tree = visual.update(a11y_tree::draw_and_read);
                let row = tree.find(&row_id);
                let expected_row = format!("{title}, Failed");
                assert_eq!(tree.read(row), ("ListItem", expected_row.as_str()));
                let progress = tree
                    .subtree(row)
                    .into_iter()
                    .find_map(|ix| {
                        let node = &tree.nodes[ix];
                        (node.element_id.as_deref() == Some("job-failure")).then_some(&node.name)
                    })
                    .expect("Activity row has failure text");
                assert!(
                    progress.starts_with(prefix) && progress.ends_with(expected),
                    "{progress}"
                );
            };
            {
                let feed = state.read_with(visual, |state, _| state.activity().clone());
                feed.update(visual, |feed, cx| feed.refresh(&lib, cx));
            }
            visual.run_until_parked();
            if kind == ENRICH_KIND {
                open_activity(visual);
            }
            assert_recovery(visual, heading);

            authorize_daemon_for_tests(&state, visual);
            state.update(visual, |state, cx| {
                state.daemon_progress(
                    &broscribe_ipc::JobProgress {
                        job_id: job.to_string(),
                        kind: kind.into(),
                        phase: "failed".into(),
                        meeting_id: None,
                        fraction: None,
                        failure_attempt: queue.get(&job).unwrap().failure_attempt(),
                        message: Some(TRANSCRIPT_CHANGED.into()),
                    },
                    cx,
                );
            });
            visual.run_until_parked();
            assert_recovery(visual, "Couldn't finish");
        }

        // An event can reach Activity before the corresponding queue snapshot.
        state.update(visual, |state, cx| {
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: "synthetic-search".into(),
                    kind: broscribe_core::queue::VECTORS_KIND.into(),
                    phase: "failed".into(),
                    meeting_id: None,
                    fraction: None,
                    failure_attempt: Some("synthetic-transient-attempt".into()),
                    message: None,
                },
                cx,
            );
        });
        visual.run_until_parked();
        let tree = visual.update(a11y_tree::draw_and_read);
        assert_eq!(
            tree.read(tree.find("activity-job-synthetic-search")),
            ("ListItem", "Search refresh failed, Failed")
        );
    }

    #[gpui::test]
    fn activity_recheck_row_uses_the_same_result_as_review(cx: &mut TestAppContext) {
        use broscribe_core::learning::{self, AffectedMeeting};
        use broscribe_core::queue::{PLAYBACK_KIND, Queue};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let queue = Queue::open(lib.root()).unwrap();
        // A recently finished row is visible while other work keeps Activity open.
        lib.write(|tx| queue.enqueue(tx, PLAYBACK_KIND, "synthetic", serde_json::json!({})))
            .unwrap();
        let (_, visual) = split_shell(&state, cx);
        authorize_daemon_for_tests(&state, visual);
        for (model, changed) in [("synthetic-no-changes", false), ("synthetic-changes", true)] {
            let request = lib.write(|tx| learning::request(tx, model, None)).unwrap();
            let row_id = format!("activity-job-{}", request.job_id);
            let assert_progress = |visual: &mut gpui::VisualTestContext, expected: &str| {
                let tree = visual.update(a11y_tree::draw_and_read);
                let row = tree.find(&row_id);
                let progress = tree
                    .subtree(row)
                    .into_iter()
                    .find_map(|ix| {
                        let node = &tree.nodes[ix];
                        (node.element_id.as_deref() == Some("job-progress-words"))
                            .then_some(&node.name)
                    })
                    .expect("Activity row has progress text");
                assert!(progress.ends_with(expected), "{progress}");
            };
            if !changed {
                state.update(visual, |state, cx| {
                    state.daemon_progress(
                        &broscribe_ipc::JobProgress {
                            job_id: request.job_id.to_string(),
                            kind: learning::REIDENTIFY_KIND.into(),
                            phase: "progress".into(),
                            meeting_id: None,
                            fraction: None,
                            failure_attempt: None,
                            message: Some(
                                broscribe_core::learning::LearningReport::default().summary(),
                            ),
                        },
                        cx,
                    );
                });
                visual.run_until_parked();
                open_activity(visual);
                assert_progress(visual, "In progress");
            }
            let meetings = if changed {
                vec![AffectedMeeting {
                    meeting_id: broscribe_core::MeetingId::parse("m-012abc").unwrap(),
                    source: false,
                    newly_named: 1,
                    replaced: 0,
                    demoted: 0,
                    suggested: 0,
                    cleared: 0,
                    changes: Vec::new(),
                }]
            } else {
                Vec::new()
            };
            finish_recheck(&lib, &request.job_id, meetings);
            let feed = state.read_with(visual, |state, _| state.activity().clone());
            feed.update(visual, |feed, cx| feed.refresh(&lib, cx));
            visual.run_until_parked();
            let expected = if changed {
                "Other meetings: 1 named automatically."
            } else {
                "Other meetings: nothing changed."
            };
            assert_progress(visual, expected);
        }
    }

    /// The launch windows scroll as a whole. In a small window at Largest,
    /// Tab and Shift+Tab reveal every action of the startup problem, the
    /// maintenance notice and the second-launch notice.
    #[gpui::test]
    fn r13_launch_windows_tab_reveal_their_actions(cx: &mut TestAppContext) {
        use crate::launch::StartupStage;

        let dir = tempfile::tempdir().unwrap();
        let failure = StartupFailure::new(
            StartupStage::Config,
            Some(PathBuf::from("/synthetic/config.toml")),
        );
        let (_, visual) = crate::ui::kit::root_window(cx, 480., 360., |_, cx| {
            cx.new(|cx| StartupErrorView::new(failure, Rc::new(|_: &mut App| {}), cx))
        });
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Startup problem",
            "startup-error",
            &["Copy details", "Quit BroScribe", "Try again"],
        );
        let data_dir = dir.path().join("data");
        let (_, visual) = crate::ui::kit::root_window(cx, 480., 360., |_, cx| {
            cx.new(|_| MaintenanceView {
                data_dir,
                copied: false,
            })
        });
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Maintenance",
            "maintenance",
            &["Copy command", "Quit BroScribe"],
        );
        let (_, visual) = crate::ui::kit::root_window(cx, 480., 260., |_, cx| {
            cx.new(|_| AlreadyRunningView {
                place: StatusIconPlace::MenuBar,
                on_close: Rc::new(|_: &mut App| {}),
            })
        });
        crate::ui::kit::assert_tab_region_at_both_sizes(
            visual,
            "Already running",
            "already-running",
            &["Close"],
        );
    }

    /// The import dialog's body scrolls around the import form, which
    /// scrolls its own fields: Tab reveals controls through both, in the
    /// shell at Largest in a short window.
    #[gpui::test]
    fn r13_import_dialog_tab_reveals_the_form_through_both_scroll_areas(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let path = dir.path().join("synthetic.wav");
        std::fs::write(&path, []).unwrap();
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(900.), px(560.)));
        visual.update(|_, cx| ImportRuns::request_dialog(vec![path], cx));
        visual.run_until_parked();
        for reading in [ReadingSize::Standard, ReadingSize::Largest] {
            let saved = save_reading_size(&data, reading);
            state.update(visual, |state, cx| state.set_config(saved, cx));
            crate::ui::kit::use_text_size(visual, reading);
            for scope in ["import-dialog-body", "import-sheet-body"] {
                crate::ui::kit::assert_tab_region(
                    visual,
                    &format!("Import dialog at {reading:?}"),
                    scope,
                    &["Add files…", "Title", "Cancel import", "Start import"],
                );
            }
        }
    }

    /// Search results are a virtual list. With many results at both sizes,
    /// Tab reveals the list's controls; the moments move with the arrows.
    #[gpui::test]
    fn r13_search_results_keep_tab_focus_visible(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        for number in 0..24 {
            split_meeting(&state, &format!("Synthetic telescope plan {number}"), cx);
        }
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1024.), px(560.)));
        state.update(visual, |state, cx| {
            state.navigate(
                Route::Search {
                    query: "telescope".into(),
                },
                cx,
            );
        });
        visual.run_until_parked();
        for reading in [ReadingSize::Standard, ReadingSize::Largest] {
            let saved = save_reading_size(&data, reading);
            state.update(visual, |state, cx| state.set_config(saved, cx));
            crate::ui::kit::use_text_size(visual, reading);
            // The results move with the arrow keys from the page.
            crate::ui::kit::assert_owned_region(
                visual,
                &format!("Search results at {reading:?}"),
                "search-rows",
                "Search results",
                &["end"],
                &["home"],
            );
            crate::ui::kit::assert_tab_region(
                visual,
                &format!("Search page at {reading:?}"),
                "search-view",
                &[],
            );
        }
    }

    /// Round 13: the banner stack has its own scroll area. With
    /// several banners at Largest in a short window, Tab and Shift+Tab reveal
    /// every banner action; the sidebar does the same for its sections.
    #[gpui::test]
    fn r13_banner_stack_and_sidebar_tab_reveal_their_controls(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeStatusIconPlace;

        let _place = FakeStatusIconPlace::new(StatusIconPlace::NoTrayHost);
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (config, ()) = Config::update(&data, |config| {
            config.setup.defer_assistant = true;
            Ok(())
        })
        .unwrap();
        state.update(cx, |state, cx| state.set_config(config, cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(900.), px(560.)));
        for reading in [ReadingSize::Standard, ReadingSize::Largest] {
            // The shell follows the saved reading size.
            let saved = save_reading_size(&data, reading);
            state.update(visual, |state, cx| state.set_config(saved, cx));
            crate::ui::kit::use_text_size(visual, reading);
            let context = format!("Banner stack at {reading:?}");
            crate::ui::kit::assert_tab_region(
                visual,
                &context,
                "app-banners",
                &["Finish setup", "Dismiss"],
            );
            // The sidebar shows beside the content in a wide window; at
            // Largest it opens over the content.
            visual.simulate_resize(size(px(1440.), px(560.)));
            visual.update(|window, cx| {
                main.update(cx, |main, cx| {
                    main.sidebar_open_narrow = reading == ReadingSize::Largest;
                    if main.sidebar_open_narrow {
                        main.sidebar_rows[main.sidebar_cursor].focus(window, cx);
                    }
                    main.sync_sidebar_targets(cx);
                    cx.notify();
                });
            });
            let context = format!("Sidebar at {reading:?}");
            // One section is the Tab stop; arrow keys move between sections.
            crate::ui::kit::assert_tab_region(
                visual,
                &context,
                "sidebar",
                &["Meetings", "Settings"],
            );
            visual.simulate_resize(size(px(900.), px(560.)));
        }
    }

    #[gpui::test]
    fn r101_low_disk_banner_scrolls_by_keyboard_at_largest(cx: &mut TestAppContext) {
        use crate::daemon::{DaemonClient, EventStream, Transport};
        use broscribe_ipc::{Call, DiskHealth, DiskLevel, IpcError, RecordingState};
        use broscribe_platform::fakes::FakeStatusIconPlace;
        use serde_json::{Value, json};

        struct DetachedAgent;
        impl Transport for DetachedAgent {
            fn subscribe(&self) -> Result<Box<dyn EventStream>, IpcError> {
                unreachable!("detached test agent")
            }

            fn call(&self, _: Call) -> Result<Value, IpcError> {
                Ok(json!({}))
            }
        }

        let _place = FakeStatusIconPlace::new(StatusIconPlace::MenuBar);
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        split_meeting(&state, "Synthetic planning", cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let daemon = cx.update(|cx| DaemonClient::detached(Arc::new(DetachedAgent), cx));
        daemon.update(cx, |daemon, cx| {
            let mut recording = serde_json::from_value::<RecordingState>(json!({
                "session_id": "synthetic-disk",
                "status": "recording",
                "elapsed_s": 63.,
                "started_at": "2026-11-23T00:00:00Z",
                "health": broscribe_ipc::CaptureHealth::starting(),
            }))
            .unwrap();
            recording.health.disk = Some(DiskHealth {
                free_bytes: 1000,
                headroom_s: 5.,
                level: DiskLevel::Warning,
            });
            daemon.connected = true;
            daemon.panel.recording = Some(recording);
            cx.notify();
        });
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));

        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(600.), px(560.)));
        let saved = save_reading_size(&data, ReadingSize::Largest);
        state.update(visual, |state, cx| state.set_config(saved, cx));
        kit::use_text_size(visual, ReadingSize::Largest);

        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let (role, label) = tree.read(tree.find("main-disk-warning"));
            assert_eq!(role, "Alert");
            assert!(
                label.ends_with("free some space to keep going."),
                "unexpected warning text: {label:?}"
            );
            assert!(tree.all("setup-banner").is_empty());
            assert!(tree.all("no-tray").is_empty());
        });

        // At 600 × 560 and Largest the compact banner cap clips the third line,
        // so the text-only banner stack becomes a named keyboard scroll target.
        assert!(
            kit::assert_text_region(
                visual,
                "Low-disk banner at 600 × 560 Largest",
                "app-banners",
                "Notices",
            ),
            "expected the low-disk alert to overflow at 600 × 560 Largest"
        );

        // Keyboard scrolling reveals the clipped end of the warning, then Tab
        // leaves Notices and continues into the page.
        assert!(kit::tab_to(visual, "Notices"));
        visual.simulate_keystrokes("home");
        kit::dialog_gate::draw(visual);
        let viewport = visual.debug_bounds("app-banners").unwrap();
        let before = visual.debug_bounds("main-disk-warning").unwrap();
        assert!(
            before.bottom() > viewport.bottom(),
            "last line should start clipped below {viewport:?}, got {before:?}"
        );
        visual.simulate_keystrokes("end");
        kit::dialog_gate::draw(visual);
        let after = visual.debug_bounds("main-disk-warning").unwrap();
        assert!(
            after.bottom() <= viewport.bottom() + px(0.5),
            "End must reveal the last line inside {viewport:?}, got {after:?}"
        );
        visual.simulate_keystrokes("tab");
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| {
            assert!(
                main.read(cx).content_focus.contains_focused(window, cx),
                "Tab after Notices should continue into the page"
            );
        });

        // At Standard text size the alert fits, so the stack adds no Tab stop.
        let saved = save_reading_size(&data, ReadingSize::Standard);
        state.update(visual, |state, cx| state.set_config(saved, cx));
        kit::use_text_size(visual, ReadingSize::Standard);
        assert!(
            !kit::assert_text_region(
                visual,
                "Low-disk banner at 600 × 560 Standard",
                "app-banners",
                "Notices",
            ),
            "fitting alert should not add a Tab stop at Standard"
        );
    }

    #[gpui::test]
    fn activity_keeps_progress_and_keyboard_scrolling_at_200_percent(cx: &mut TestAppContext) {
        use broscribe_core::activity::{
            ActivityAction, ActivityItem, ActivityKind, ActivityProgress, ActivityState,
            ActivityVerb,
        };

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let saved = save_reading_size(&data_dir, ReadingSize::Largest);
        state.update(cx, |state, cx| state.set_config(saved, cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        feed.update(visual, |feed, cx| {
            let start = broscribe_core::schema::now();
            let mut items: Vec<_> = (0..12)
                .map(|i| ActivityItem {
                    id: format!("fixture-{i}"),
                    kind: ActivityKind::Import,
                    label: format!("Importing the synthetic telescope recording {i}"),
                    meeting: None,
                    target: None,
                    state: ActivityState::Queued,
                    confirmation: None,
                    progress: ActivityProgress {
                        fraction: None,
                        words: "Queued · 2 jobs ahead".into(),
                    },
                    failure_attempt: None,
                    needs_model: false,
                    holds_only_copy: false,
                    started_at: start,
                    actions: vec![ActivityAction::app(ActivityVerb::Cancel)],
                    expires_at: None,
                    related_meetings: Vec::new(),
                    import_path: None,
                    session_id: None,
                    missing_model_id: None,
                    copy_meta: None,
                })
                .collect();
            items.push(ActivityItem {
                id: "manifest-import-busy".into(),
                kind: ActivityKind::Import,
                label: "Import unfinished".into(),
                meeting: None,
                target: None,
                state: ActivityState::DoneWithProblems,
                confirmation: None,
                progress: ActivityProgress {
                    fraction: None,
                    words: "0 imported · 1 still being processed · Run it again later.".into(),
                },
                failure_attempt: None,
                needs_model: false,
                holds_only_copy: false,
                started_at: start,
                actions: vec![ActivityAction::app(ActivityVerb::Retry)],
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: Some("synthetic-busy.json".into()),
                session_id: None,
                missing_model_id: None,
                copy_meta: None,
            });
            feed.set_local_items("activity-layout-fixture", items, cx);
        });
        visual.run_until_parked();
        open_activity(visual);
        for (width, height) in [(1440., 900.), (880., 720.), (760., 640.)] {
            visual.simulate_resize(size(px(width), px(height)));
            kit::dialog_gate::draw(visual);
            let toolbar = visual.debug_bounds("main-toolbar").unwrap();
            let panel = visual.debug_bounds("activity-page").unwrap();
            assert!(
                panel.top() >= toolbar.bottom(),
                "{panel:?} overlaps {toolbar:?}"
            );
            assert!(
                panel.left() >= px(0.) && panel.right() <= px(width),
                "{panel:?}"
            );
            assert!(panel.bottom() <= px(height), "{panel:?}");
            let busy_title = visual
                .debug_bounds("activity-title-manifest-import-busy")
                .unwrap();
            let busy_time = visual
                .debug_bounds("activity-time-manifest-import-busy")
                .unwrap();
            assert!(
                busy_title.right() <= busy_time.left(),
                "needs-you title enters the time column"
            );
            // With virtualization, fixture-0 starts below the fold at smaller
            // heights at 200% zoom; page down to verify its long title still
            // stays clear of the time column, then return to the top.
            let scrolled_for_fixture = visual.debug_bounds("activity-title-fixture-0").is_none();
            if scrolled_for_fixture {
                visual.update(|window, cx| {
                    main.read(cx).activity.page_focus(cx).focus(window, cx);
                });
                visual.simulate_keystrokes("pagedown");
                kit::dialog_gate::draw(visual);
            }
            let title = visual.debug_bounds("activity-title-fixture-0").unwrap();
            let time = visual.debug_bounds("activity-time-fixture-0").unwrap();
            assert!(
                title.right() <= time.left(),
                "job title enters the time column"
            );
            if scrolled_for_fixture {
                visual.simulate_keystrokes("pageup");
                kit::dialog_gate::draw(visual);
            }
        }
        visual.update(|window, cx| {
            main.read(cx).activity.page_focus(cx).focus(window, cx);
        });
        let first = visual
            .debug_bounds("activity-row-manifest-import-busy")
            .unwrap();
        visual.simulate_keystrokes("pagedown");
        kit::dialog_gate::draw(visual);
        let scrolled = visual.debug_bounds("activity-row-manifest-import-busy");
        assert!(
            scrolled.is_none_or(|b| b.top() < first.top()),
            "{first:?} -> {scrolled:?}"
        );
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.nodes.iter().any(|node| {
                node.role == "Button"
                    && node.name == "Cancel, Importing the synthetic telescope recording 0"
            }));
        });
        visual.simulate_keystrokes("pageup");
        kit::dialog_gate::draw(visual);
        assert_eq!(
            visual
                .debug_bounds("activity-row-manifest-import-busy")
                .unwrap(),
            first
        );
        visual.update(|window, cx| {
            assert_eq!(window.rem_size(), px(32.));
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-counts")),
                ("Label", "1 needs you · 12 queued")
            );
            assert!(tree.nodes.iter().any(|node| {
                node.role == "Button" && node.name == "Try again synthetic-busy.json"
            }));
            assert_eq!(state.read(cx).route(), &Route::Activity);
        });
        let labels = (0..12)
            .map(|i| format!("Cancel, Importing the synthetic telescope recording {i}"))
            .collect::<Vec<_>>();
        let mut required = labels.iter().map(String::as_str).collect::<Vec<_>>();
        required.push("Try again synthetic-busy.json");
        kit::assert_tab_region(visual, "Activity", "activity-page", &required);
    }

    #[gpui::test]
    fn activity_page_scrolls_confirms_preserves_feedback_and_fences_late_focus(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::activity::{
            ActivityAction, ActivityItem, ActivityKind, ActivityProgress, ActivityState,
            ActivityVerb,
        };
        use broscribe_core::queue::{Queue, RECORD_FINAL_KIND};
        use broscribe_ipc::{DaemonState, Event, StoppedRecording, StoppedRecordingState};
        use broscribe_platform::fakes::FakeProcessProbe;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let saved = save_reading_size(&data_dir, ReadingSize::Largest);
        state.update(cx, |state, cx| state.set_config(saved, cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(900.), px(560.)));
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        feed.update(visual, |feed, cx| {
            let start = broscribe_core::schema::now();
            let mut items: Vec<_> = (0..12)
                .map(|i| ActivityItem {
                    id: format!("page-fixture-{i}"),
                    kind: ActivityKind::Import,
                    label: format!("Importing synthetic sample {i}"),
                    meeting: None,
                    target: None,
                    state: ActivityState::Queued,
                    confirmation: None,
                    progress: ActivityProgress {
                        fraction: None,
                        words: "Queued · 2 jobs ahead".into(),
                    },
                    failure_attempt: None,
                    needs_model: false,
                    holds_only_copy: false,
                    started_at: start,
                    actions: vec![ActivityAction::app(ActivityVerb::Cancel)],
                    expires_at: None,
                    related_meetings: Vec::new(),
                    import_path: None,
                    session_id: None,
                    missing_model_id: None,
                    copy_meta: None,
                })
                .collect();
            items.push(ActivityItem {
                id: "page-manifest-busy".into(),
                kind: ActivityKind::Import,
                label: "Import unfinished".into(),
                meeting: None,
                target: None,
                state: ActivityState::DoneWithProblems,
                confirmation: None,
                progress: ActivityProgress {
                    fraction: None,
                    words: "0 imported · 1 still being processed · Run it again later.".into(),
                },
                failure_attempt: None,
                needs_model: false,
                holds_only_copy: false,
                started_at: start,
                actions: vec![ActivityAction::app(ActivityVerb::Retry)],
                expires_at: None,
                related_meetings: Vec::new(),
                import_path: Some("synthetic-page-busy.json".into()),
                session_id: None,
                missing_model_id: None,
                copy_meta: None,
            });
            feed.set_local_items("activity-page-fixture", items, cx);
        });
        state.update(visual, |state, cx| state.navigate(Route::Activity, cx));
        visual.run_until_parked();
        let labels = (0..12)
            .map(|i| format!("Cancel, Importing synthetic sample {i}"))
            .collect::<Vec<_>>();
        let mut required = labels.iter().map(String::as_str).collect::<Vec<_>>();
        required.push("Try again synthetic-page-busy.json");
        kit::assert_tab_region(visual, "Activity", "activity-page", &required);

        // Switch to Standard size and test confirmation, last-row feedback, and late focus fence.
        let std_cfg = save_reading_size(&data_dir, ReadingSize::Standard);
        state.update(visual, |state, cx| state.set_config(std_cfg, cx));
        kit::use_text_size(visual, ReadingSize::Standard);
        visual.simulate_resize(size(px(1200.), px(800.)));
        feed.update(visual, |feed, cx| {
            feed.set_local_items("activity-page-fixture", Vec::new(), cx);
        });

        let lib = state.read_with(visual, |state, _| state.library().clone());
        let queue = Queue::open(lib.root()).unwrap();
        let probe = FakeProcessProbe::new(1);
        let session = "s-20260104-141500-page";
        let journal_dir = broscribe_core::lifecycle::journal_root(&data_dir).join(session);
        let job = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({
                        "session_id": session,
                        "journal_dir": journal_dir,
                    }),
                )
            })
            .unwrap();
        let lease = queue.claim(&lib, &job, &probe).unwrap().unwrap();
        lease
            .fail_terminal(&lib, "model missing: /synthetic/private/parakeet-tdt")
            .unwrap();
        lease.release(&lib).unwrap();

        let daemon = visual.update(|_, cx| {
            crate::daemon::DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(data_dir.clone())),
                cx,
            )
        });
        state.update(visual, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let mut daemon_state: DaemonState = serde_json::from_value(serde_json::json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": lib.root().canonicalize().unwrap(),
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        daemon_state.stopped.push(StoppedRecording {
            session_id: session.into(),
            title: Some("Synthetic page review".into()),
            tags: Vec::new(),
            stopped_at: chrono::Utc::now(),
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Failed {
                error: Some("model missing: /synthetic/private/parakeet-tdt".into()),
            },
        });
        daemon.update(visual, |daemon, cx| {
            daemon.received(Event::State(Box::new(daemon_state)), cx);
        });
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();

        // Opening Discard confirmation from Route::Activity and canceling restores
        // focus to the page row button.
        kit::dialog_gate::click(visual, "job-discard-recording", Role::Button);
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "activity-discard-cancel", Role::Button);
        visual.run_until_parked();
        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::Activity
        );
        assert!(
            super::transient_editors::check::focused_element(visual)
                .as_deref()
                .is_some_and(|id| id.contains("job-discard-recording"))
        );

        // Dismissing the last row on Route::Activity preserves feedback on empty page.
        kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        visual.run_until_parked();
        assert!(queue.get(&job).unwrap().failure_dismissed());
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("activity-empty").len(), 1);
            assert_eq!(
                tree.read(tree.find("activity-feedback")),
                (
                    "Status",
                    "Dismissed from Activity. The recording is still kept."
                )
            );
        });

        // Re-fail job, start Dismiss, navigate away BEFORE completion, and prove
        // late completion never steals focus from Today.
        lib.write(|tx| {
            queue.restart_finished(
                tx,
                RECORD_FINAL_KIND,
                session,
                serde_json::json!({
                    "session_id": session,
                    "journal_dir": journal_dir,
                }),
            )
        })
        .unwrap();
        let lease2 = queue.claim(&lib, &job, &probe).unwrap().unwrap();
        lease2.fail_terminal(&lib, "worker crashed").unwrap();
        lease2.release(&lib).unwrap();
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();

        kit::dialog_gate::draw(visual);
        let center = visual.update(|window, _| {
            gpui::base::test_support::snapshots(window)
                .into_iter()
                .find(|node| {
                    node.role() == Some(Role::Button)
                        && node
                            .path()
                            .last()
                            .is_some_and(|part| part.to_string() == "job-dismiss")
                })
                .expect("missing Button job-dismiss")
                .bounds()
                .center()
        });
        visual.update(|window, cx| {
            use gpui::InputEvent as _;
            window.dispatch_event(
                gpui::MouseDownEvent {
                    position: center,
                    modifiers: gpui::Modifiers::none(),
                    button: gpui::MouseButton::Left,
                    click_count: 1,
                    first_mouse: false,
                }
                .to_platform_input(),
                cx,
            );
            window.dispatch_event(
                gpui::MouseUpEvent {
                    position: center,
                    modifiers: gpui::Modifiers::none(),
                    button: gpui::MouseButton::Left,
                    click_count: 1,
                }
                .to_platform_input(),
                cx,
            );
        });
        state.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.update(|window, cx| {
            let today_focus = main.read(cx).content_focus.clone();
            today_focus.focus(window, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Today);
            assert!(main.read(cx).content_focus.is_focused(window));
            assert!(!main.read(cx).activity.page_focus(cx).is_focused(window));
        });
        assert!(queue.get(&job).unwrap().failure_dismissed());

        // Returning to Activity after the off-route dismissal shows neither stale
        // feedback nor stolen focus.
        state.update(visual, |state, cx| state.navigate(Route::Activity, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Activity);
            assert!(!main.read(cx).activity.page_focus(cx).is_focused(window));
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("activity-feedback").is_empty());
        });
    }

    #[gpui::test]
    fn cleanup_retry_confirmation_is_fenced_after_leaving_activity(cx: &mut TestAppContext) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};
        use gpui::component::WindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state_with_fake_cli(cx, dir.path(), |req, _| {
            let args = req.full_joined();
            if args.contains("cleanup retry ")
                && let Some(target) = args
                    .split_whitespace()
                    .find(|part| part.starts_with("meeting:"))
            {
                return Ok(serde_json::json!({
                    "target": target,
                    "state": "confirm_meeting",
                }));
            }
            crate::test_support::cli_result_raw(0, b"")
        });
        let meeting = split_meeting(&state, "Synthetic delayed confirm", cx);
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let entry = PendingEntry {
            target: Target::Meeting(meeting.clone()),
            title: Some("Synthetic delayed confirm".into()),
            items: vec![PendingItem {
                path: lib.root().join("synthetic-pending"),
                reason: Doubt::RestoreProfile,
            }],
            advice: cleanup::ADVICE.into(),
            at: broscribe_core::schema::now(),
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: true,
            preview_only: false,
        };
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        state.update(cx, |state, cx| state.refresh_activity(cx));

        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(800.)));
        state.update(visual, |state, cx| state.navigate(Route::Activity, cx));
        visual.run_until_parked();

        let retry_center = |visual: &mut gpui::VisualTestContext| {
            kit::dialog_gate::draw(visual);
            visual.update(|window, _| {
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .find(|node| {
                        node.role() == Some(Role::Button)
                            && node
                                .path()
                                .last()
                                .is_some_and(|part| part.to_string() == "job-try-again")
                    })
                    .expect("missing job-try-again button")
                    .bounds()
                    .center()
            })
        };
        let dispatch_retry = |visual: &mut gpui::VisualTestContext| {
            let center = retry_center(visual);
            visual.update(|window, cx| {
                use gpui::InputEvent as _;
                window.dispatch_event(
                    gpui::MouseDownEvent {
                        position: center,
                        modifiers: gpui::Modifiers::none(),
                        button: gpui::MouseButton::Left,
                        click_count: 1,
                        first_mouse: false,
                    }
                    .to_platform_input(),
                    cx,
                );
                window.dispatch_event(
                    gpui::MouseUpEvent {
                        position: center,
                        modifiers: gpui::Modifiers::none(),
                        button: gpui::MouseButton::Left,
                        click_count: 1,
                    }
                    .to_platform_input(),
                    cx,
                );
            });
        };
        dispatch_retry(visual);
        // Navigate away synchronously before the async CLI confirmation resolves.
        state.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Today);
            assert!(!window.has_active_dialog(cx));
            let feed = state.read(cx).activity().read(cx);
            let row = feed
                .items()
                .iter()
                .find(|item| item.id == format!("cleanup-meeting:{meeting}"))
                .unwrap();
            assert!(feed.command_status(row).is_none());
        });

        // Also guard navigating away and back (new route visit) before completion.
        state.update(visual, |state, cx| state.navigate(Route::Activity, cx));
        visual.run_until_parked();
        dispatch_retry(visual);
        state.update(visual, |state, cx| {
            state.navigate(Route::Today, cx);
            state.navigate(Route::Activity, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Activity);
            assert!(!window.has_active_dialog(cx));
            let feed = state.read(cx).activity().read(cx);
            let row = feed
                .items()
                .iter()
                .find(|item| item.id == format!("cleanup-meeting:{meeting}"))
                .unwrap();
            assert!(feed.command_status(row).is_none());
        });
    }

    #[gpui::test]
    fn activity_page_recording_retry_confirmation_opens_after_meeting_loads(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::cleanup::{self, Doubt, PendingEntry, PendingItem, Target};
        use gpui::component::WindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let started_at = broscribe_core::schema::now();
        let started_at_for_cli = started_at;
        let state = shell_state_with_fake_cli(cx, dir.path(), move |req, _| {
            let args = req.full_joined();
            if args.contains("cleanup retry ")
                && let Some(target) = args
                    .split_whitespace()
                    .find(|part| part.starts_with("recording:"))
            {
                return Ok(serde_json::json!({
                    "target": target,
                    "state": "confirm_recording",
                    "recording_preview": {
                        "verdict": "delete",
                        "reason": "override",
                        "recording_fence": "synthetic",
                        "meeting_title": "Synthetic recording confirm",
                        "meeting_started_at": started_at_for_cli,
                    },
                }));
            }
            crate::test_support::cli_result_raw(0, b"")
        });
        let meeting = split_meeting(&state, "Synthetic recording confirm", cx);
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let entry = PendingEntry {
            target: Target::Recording(meeting.clone()),
            title: Some("Synthetic recording confirm".into()),
            items: vec![PendingItem {
                path: lib.root().join("synthetic-pending-recording"),
                reason: Doubt::Unreadable,
            }],
            advice: cleanup::ADVICE.into(),
            at: started_at,
            profile: None,
            origin_profile: None,
            dismissed_at: None,
            identity: Default::default(),
            capture_files: None,
            delete_now: false,
            untouched: true,
            preview_only: false,
        };
        lib.write(|tx| cleanup::put_pending(tx, &entry)).unwrap();
        state.update(cx, |state, cx| state.refresh_activity(cx));

        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(800.)));
        state.update(visual, |state, cx| state.navigate(Route::Activity, cx));
        visual.run_until_parked();

        kit::dialog_gate::click(visual, "job-try-again", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route().selected_meeting(), Some(&meeting));
            assert!(window.has_active_dialog(cx));
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("delete-recording-title")).1,
                "Delete the recording of \u{201c}Synthetic recording confirm\u{201d}?"
            );
        });
    }

    #[gpui::test]
    fn activity_page_queued_confirmations_survive_queue_navigation_in_order(
        cx: &mut TestAppContext,
    ) {
        use gpui::component::WindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let first = split_meeting(&state, "Synthetic first queued", cx);
        let middle = split_meeting(&state, "Synthetic middle unscoped", cx);
        let second = split_meeting(&state, "Synthetic second queued", cx);
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(800.)));
        state.update(visual, |state, cx| state.navigate(Route::Activity, cx));
        visual.run_until_parked();

        visual.update(|window, cx| {
            let visit = state.read(cx).route_visit();
            window.open_alert_dialog(cx, |dialog, _, _| {
                dialog.title(crate::ui::heading(
                    "queued-blocking-dialog",
                    "Existing dialog",
                ))
            });
            state.update(cx, |state, cx| {
                for (id, entry_visit) in [
                    (&first, Some(visit)),
                    (&middle, None),
                    (&second, Some(visit)),
                ] {
                    let meeting = state.library().load_meeting(id).unwrap();
                    assert!(state.open_cleanup_retry_confirmation_for_visit(
                        &serde_json::json!({
                            "target": format!("recording:{id}"),
                            "state": "confirm_recording",
                            "recording_preview": {
                                "verdict": "delete",
                                "reason": "override",
                                "recording_fence": format!("synthetic-{id}"),
                                "meeting_title": meeting.title,
                                "meeting_started_at": meeting.started_at,
                            },
                        }),
                        entry_visit,
                        cx,
                    ));
                }
            });
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            a11y_tree::draw_and_read(window, cx).find("queued-blocking-dialog");
            window.close_dialog(cx);
        });
        visual.run_until_parked();

        for (id, title) in [
            (first, "Synthetic first queued"),
            (middle, "Synthetic middle unscoped"),
            (second, "Synthetic second queued"),
        ] {
            visual.update(|window, cx| {
                assert_eq!(state.read(cx).route().selected_meeting(), Some(&id));
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("delete-recording-title")).1,
                    format!("Delete the recording of \u{201c}{title}\u{201d}?")
                );
            });
            kit::dialog_gate::click(visual, "delete-recording-cancel", Role::Button);
            visual.run_until_parked();
        }
        visual.update(|window, cx| assert!(!window.has_active_dialog(cx)));
    }

    #[gpui::test]
    fn show_action_items_bubbles_to_app_handler_and_focuses_content(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        let root_handle =
            visual.update(|window, _| window.window_handle().downcast::<Root>().unwrap());
        visual.update(|window, cx| {
            cx.on_action(move |_: &crate::menu::ShowActionItems, cx| {
                main_window_command(root_handle, crate::menu::AppCommand::ActionItems, cx);
            });
            let toolbar_focus = main.read(cx).toolbar_focus.clone();
            toolbar_focus.focus(window, cx);
            assert!(!main.read(cx).content_focus.is_focused(window));
        });
        visual.dispatch_action(crate::menu::ShowActionItems);
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Actions);
            assert!(main.read(cx).content_focus.is_focused(window));
        });

        // Pressing Cmd+4 while focus is in toolbar_search moves focus to Actions content.
        state.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let search_focus = main.read(cx).toolbar_search.read(cx).focus_handle(cx);
            search_focus.focus(window, cx);
            assert!(search_focus.is_focused(window));
        });
        visual.dispatch_action(crate::menu::ShowActionItems);
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Actions);
            assert!(main.read(cx).content_focus.is_focused(window));
        });

        // A Search command issued right after ActionItems retains focus in toolbar_search.
        state.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        visual.update(|_, cx| {
            main_window_command(root_handle, crate::menu::AppCommand::ActionItems, cx);
            main_window_command(root_handle, crate::menu::AppCommand::Search, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Actions);
            let search_focus = main.read(cx).toolbar_search.read(cx).focus_handle(cx);
            assert!(search_focus.is_focused(window));
            assert!(!main.read(cx).content_focus.is_focused(window));
        });
    }

    #[gpui::test]
    fn show_action_items_does_not_interrupt_open_delete_dialog(cx: &mut TestAppContext) {
        use gpui::component::WindowExt as _;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let meeting = split_meeting(&state, "Synthetic protected delete", cx);
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        let root_handle =
            visual.update(|window, _| window.window_handle().downcast::<Root>().unwrap());
        state.update(visual, |state, cx| state.open_meeting(meeting.clone(), cx));
        visual.run_until_parked();

        visual.update(|window, cx| {
            cx.on_action(move |_: &crate::menu::ShowActionItems, cx| {
                main_window_command(root_handle, crate::menu::AppCommand::ActionItems, cx);
            });
            let meeting_view = main.read(cx).meeting.as_ref().unwrap().1.clone();
            meeting_view.update(cx, |view, cx| view.present_delete(window, cx));
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(window.has_active_dialog(cx));
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.find("delete-meeting-cancel");
        });
        assert!(
            super::transient_editors::check::focused_element(visual)
                .as_deref()
                .is_some_and(|id| id.contains("delete-meeting-cancel"))
        );

        visual.dispatch_action(crate::menu::ShowActionItems);
        visual.run_until_parked();
        visual.update(|window, cx| {
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::meeting(meeting.clone()));
            assert_eq!(
                main.read(cx).meeting.as_ref().map(|(id, _)| id),
                Some(&meeting)
            );
            assert!(window.has_active_dialog(cx));
            let tree = a11y_tree::draw_and_read(window, cx);
            tree.find("delete-meeting-cancel");
        });
        assert!(
            super::transient_editors::check::focused_element(visual)
                .as_deref()
                .is_some_and(|id| id.contains("delete-meeting-cancel"))
        );
    }

    /// Settings over Live stops its clock and calendar; leaving Settings
    /// resumes them. Closing the window asks first about a typed Live
    /// title, never about the calendar's.
    #[gpui::test]
    fn live_view_rests_under_settings_and_guards_its_drafts_on_close(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let daemon = cx.update(|cx| {
            crate::daemon::DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(data_dir.clone())),
                cx,
            )
        });
        daemon.update(cx, |daemon, cx| daemon.lost(None, cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        let notifications = visual.update(|_, cx| {
            crate::notify::NotificationHost::attach(
                daemon.clone(),
                Box::new(broscribe_platform::fakes::FakeNotifier::default()),
                data_dir.clone(),
                cx,
            )
        });
        let agent = visual.update(|_, cx| {
            cx.new(|cx| crate::launch::AgentStarter::new(state.clone(), daemon.clone(), cx))
        });
        state.update(visual, |state, _| {
            state.attach_notifications(&notifications);
            state.attach_agent_starter(&agent);
        });
        daemon.update(visual, |daemon, cx| {
            daemon.connected = true;
            cx.notify();
        });
        state.update(visual, |state, cx| state.navigate(Route::Live, cx));
        visual.run_until_parked();
        let panel = main.read_with(visual, |main, cx| {
            main.live_page
                .read(cx)
                .panel()
                .cloned()
                .expect("the Live view")
        });
        let open_settings = |visual: &mut gpui::VisualTestContext| {
            main.update_in(visual, |main, window, cx| {
                main.open_settings_with_follow_up(
                    None,
                    false,
                    crate::views::settings::SettingsPageFollowUp::None,
                    window,
                    cx,
                )
            });
            visual.run_until_parked();
        };
        let leave_settings = |visual: &mut gpui::VisualTestContext| {
            main.update_in(visual, |main, window, cx| {
                assert!(main.leave_settings(window, cx));
            });
            visual.run_until_parked();
        };

        // Idle: the calendar is followed only while Live is what is shown.
        assert!(panel.read_with(visual, |panel, _| panel.live_calendar_polling()));
        open_settings(visual);
        assert!(!panel.read_with(visual, |panel, _| panel.live_calendar_polling()));
        leave_settings(visual);
        assert!(panel.read_with(visual, |panel, _| panel.live_calendar_polling()));

        // Capturing: the clock ticks, and Settings stops it.
        let active: broscribe_ipc::RecordingState = serde_json::from_value(serde_json::json!({
            "session_id": "synthetic-live",
            "status": "recording",
            "elapsed_s": 4,
            "started_at": "2026-11-23T00:00:00Z",
            "health": broscribe_ipc::CaptureHealth::starting(),
        }))
        .unwrap();
        daemon.update(visual, |daemon, cx| {
            daemon.panel.recording = Some(active);
            cx.notify();
        });
        visual.run_until_parked();
        assert!(panel.read_with(visual, |panel, _| panel.ticking()));
        assert!(!panel.read_with(visual, |panel, _| panel.live_calendar_polling()));
        open_settings(visual);
        assert!(!panel.read_with(visual, |panel, _| panel.ticking()));
        leave_settings(visual);
        assert!(panel.read_with(visual, |panel, _| panel.ticking()));
        daemon.update(visual, |daemon, cx| {
            daemon.panel.recording = None;
            cx.notify();
        });
        visual.run_until_parked();
        // Back to idle, the calendar is read again at once.
        assert!(panel.read_with(visual, |panel, _| panel.live_calendar_polling()));

        // While Live is shown, the Start shortcut starts from Live.
        assert!(!panel.read_with(visual, |panel, _| panel.start_requested()));
        visual.update(|window, cx| {
            let focus = main.read(cx).content_focus.clone();
            focus.focus(window, cx);
        });
        visual.dispatch_action(crate::menu::BeginRecording);
        visual.run_until_parked();
        assert!(panel.read_with(visual, |panel, _| panel.start_requested()));

        // An untouched title lets the window close; a typed one asks.
        assert!(main.update_in(visual, |main, window, cx| {
            main.should_close_live(window, cx)
        }));
        visual.update(|window, cx| {
            let input = panel.read(cx).live_title_input().unwrap();
            input.update(cx, |input, cx| {
                input.set_value("Synthetic title", window, cx)
            });
        });
        assert!(!main.update_in(visual, |main, window, cx| {
            main.should_close_live(window, cx)
        }));
        visual.run_until_parked();
        assert!(visual.update(|window, cx| window.has_active_dialog(cx)));
        visual.update(|window, cx| window.close_dialog(cx));
        visual.run_until_parked();
    }

    #[gpui::test]
    fn interim_pages_tab_reveal_controls_and_scroll_safely(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let saved = save_reading_size(&data_dir, ReadingSize::Largest);
        state.update(cx, |state, cx| state.set_config(saved, cx));
        let daemon = cx.update(|cx| {
            crate::daemon::DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(data_dir.clone())),
                cx,
            )
        });
        daemon.update(cx, |daemon, cx| daemon.lost(None, cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(760.), px(560.)));

        // Without the agent's starter and notifications the Live view says
        // it can't record, and makes no recording panel.
        state.update(visual, |state, cx| state.navigate(Route::Live, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("live-unavailable")),
                ("Status", "Can’t reach BroScribe Agent")
            );
            assert!(main.read(cx).live_page.read(cx).panel().is_none());
        });
        let notifications = visual.update(|_, cx| {
            crate::notify::NotificationHost::attach(
                daemon.clone(),
                Box::new(broscribe_platform::fakes::FakeNotifier::default()),
                data_dir.clone(),
                cx,
            )
        });
        let agent = visual.update(|_, cx| {
            cx.new(|cx| crate::launch::AgentStarter::new(state.clone(), daemon.clone(), cx))
        });
        state.update(visual, |state, _| {
            state.attach_notifications(&notifications);
            state.attach_agent_starter(&agent);
        });
        // The agent attaching while the page is shown makes the Live view.
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
        kit::assert_tab_region(visual, "Live recording", "live-page", &["Start recording"]);

        // An active recording shows the floating and compact actions; a lost
        // agent says so in the visor.
        let active: broscribe_ipc::RecordingState = serde_json::from_value(serde_json::json!({
            "session_id": "synthetic-live",
            "status": "recording",
            "elapsed_s": 4,
            "started_at": "2026-11-23T00:00:00Z",
            "health": broscribe_ipc::CaptureHealth::starting(),
        }))
        .unwrap();
        daemon.update(visual, |daemon, cx| {
            daemon.connected = true;
            daemon.panel.recording = Some(active);
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("visor-state")).1, "Recording");
            tree.find("live-floating-controls");
            tree.find("live-compact");
            tree.find("panel-stop");
        });
        // A tray notice and the in-window menu both take space above Live.
        let (host, tray_notice) = main.read_with(visual, |main, _| (main.host, main.tray_notice));
        visual.simulate_resize(size(px(880.), px(720.)));
        for (platform, kind) in [
            (HostPlatform::Linux, TrayNoticeKind::NoTray),
            (HostPlatform::Windows, TrayNoticeKind::TrayTip),
        ] {
            main.update(visual, |main, cx| {
                main.tray_notice = Some(kind);
                main.set_host_for_test(platform, cx);
            });
            for locale in crate::i18n::Locale::ALL {
                visual.update(|_, cx| crate::i18n::apply_locale(locale, cx));
                visual.run_until_parked();
                let (stop, notice, dismiss) = visual.update(|window, cx| {
                    window.draw(cx).clear(cx);
                    let controls = gpui::base::test_support::snapshots(window);
                    let bounds = |id: &str| {
                        controls
                            .iter()
                            .find(|node| {
                                node.path()
                                    .last()
                                    .is_some_and(|part| part.to_string() == id)
                            })
                            .unwrap_or_else(|| panic!("missing {id}"))
                            .bounds()
                    };
                    (
                        bounds("panel-stop"),
                        bounds(kind.id()),
                        bounds("dismiss-tray-notice"),
                    )
                });
                let banners = visual.debug_bounds("app-banners").unwrap();
                assert!(
                    notice.bottom() <= banners.bottom()
                        && dismiss.bottom() + kit::RING_OUTSET <= banners.bottom(),
                    "Tray notice or dismiss action clipped ({platform:?}, {locale:?})"
                );
                let page = visual.debug_bounds("live-page").unwrap();
                assert!(
                    stop.top() >= page.top() && stop.right() <= page.right(),
                    "Stop and save clipped ({platform:?}, {locale:?})"
                );
            }
        }
        main.update(visual, |main, cx| {
            main.tray_notice = tray_notice;
            main.set_host_for_test(host, cx);
        });
        visual.update(|_, cx| crate::i18n::apply_locale(crate::i18n::Locale::EnUs, cx));
        visual.simulate_resize(size(px(760.), px(560.)));
        daemon.update(visual, |daemon, cx| {
            daemon.lost(None, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            // The cached recording stays shown as its last known state.
            assert_eq!(tree.read(tree.find("visor-state")).1, "Not connected");
        });

        state.update(visual, |state, cx| state.navigate(Route::Import, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            assert!(main.read(cx).import.is_none());
            assert!(!window.has_active_dialog(cx));
        });
        kit::assert_tab_region(
            visual,
            "Transcribe a file",
            "import-sheet-body",
            &["Choose files…", "Import folder…"],
        );
    }

    #[gpui::test]
    fn activity_rows_show_known_progress_steps_meetings_and_worker_startup(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let id = split_meeting(&state, "Synthetic orbit check", cx);
        let (_, visual) = split_shell(&state, cx);
        authorize_daemon_for_tests(&state, visual);
        let publish =
            |visual: &mut gpui::VisualTestContext, meeting_id, message: Option<&str>, fraction| {
                state.update(visual, |state, cx| {
                    state.daemon_progress(
                        &broscribe_ipc::JobProgress {
                            job_id: "format-test".into(),
                            kind: "record-final".into(),
                            meeting_id,
                            phase: "started".into(),
                            fraction,
                            failure_attempt: None,
                            message: message.map(str::to_owned),
                        },
                        cx,
                    );
                });
                visual.run_until_parked();
            };
        let progress = |visual: &mut gpui::VisualTestContext, words: &str| {
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(tree.read(tree.find("job-progress-words")), ("Label", words));
            });
        };
        publish(visual, None, None, None);
        open_activity(visual);
        progress(visual, "In progress");
        publish(visual, None, Some("Chunk 3 of 9"), None);
        progress(visual, "Chunk 3 of 9");
        // The queue has no percent for it, and the event's own is not shown.
        publish(visual, Some(id), None, Some(0.42));
        progress(visual, "In progress");
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("job-meeting")),
                ("Label", "Synthetic orbit check")
            );
        });
        state.update(visual, |state, cx| {
            state.set_worker_state(WorkerState::Running);
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: "format-test".into(),
                    kind: "record-final".into(),
                    meeting_id: None,
                    phase: "done".into(),
                    fraction: None,
                    failure_attempt: None,
                    message: None,
                },
                cx,
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("job-title")),
                ("Label", "Starting background jobs…")
            );
        });
    }

    #[gpui::test]
    fn job_failure_opens_its_meeting_and_stays_dismissed_across_windows(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let id = split_meeting(&state, "Synthetic telescope review", cx);
        let (main, visual) = split_shell(&state, cx);
        authorize_daemon_for_tests(&state, visual);
        let event = broscribe_ipc::JobProgress {
            job_id: "synthetic-failure".into(),
            kind: "enrich".into(),
            meeting_id: Some(id.clone()),
            phase: "failed".into(),
            fraction: None,
            failure_attempt: None,
            message: Some("inference error: /synthetic/private/response".into()),
        };
        state.update(visual, |state, cx| state.daemon_progress(&event, cx));
        visual.run_until_parked();
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let alert = tree.find("activity-announcement-synthetic-failure");
            let (role, text) = tree.read(alert);
            assert_eq!(role, "Alert");
            assert!(text.starts_with(
                "Couldn't finish generating the summary for “Synthetic telescope review”."
            ));
            assert!(!text.contains("/synthetic/private"));
            assert!(
                tree.subtree(tree.find("activity-jobs"))
                    .contains(&tree.find("job-failure"))
            );
        });
        kit::dialog_gate::click(visual, "job-open-meeting", Role::Button);
        assert_eq!(
            state.read_with(visual, |state, _| state.route().selected_meeting().cloned()),
            Some(id)
        );
        open_activity(visual);
        kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| window.simulate_next_frame(cx));
        visual.run_until_parked();
        // Linux waits for the accessibility tree to publish before restoring focus.
        visual
            .executor()
            .advance_clock(std::time::Duration::from_millis(1));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let main = main.read(cx);
            assert!(main.content_focus.contains_focused(window, cx));
            assert!(main.activity.page_focus(cx).is_focused(window));
        });
        assert!(state.read_with(visual, |state, _| state.shown_job_failure(true).is_none()));
        state.update(visual, |state, cx| state.daemon_progress(&event, cx));
        visual.run_until_parked();
        let assert_dismissed = |visual: &mut gpui::VisualTestContext| {
            assert!(visual.debug_bounds("nav-activity-badge").is_none());
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert_eq!(
                    tree.read(tree.find("nav-activity")),
                    ("ListItem", "Activity")
                );
                assert!(tree.all("activity-jobs").is_empty());
            });
        };
        assert_dismissed(visual);
        let (_, visual) = split_shell(&state, cx);
        assert_dismissed(visual);

        state.update(visual, |state, cx| {
            let started = broscribe_ipc::JobProgress {
                phase: "started".into(),
                message: None,
                ..event.clone()
            };
            state.daemon_progress(&started, cx);
            state.daemon_progress(&event, cx);
        });
        visual.run_until_parked();
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("job-dismiss")).0, "Button");
        });
    }

    #[gpui::test]
    fn dismissing_a_summary_failure_keeps_the_next_failure_visible(cx: &mut TestAppContext) {
        use broscribe_core::queue::{ENRICH_KIND, Queue};
        use broscribe_platform::fakes::FakeProcessProbe;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let meeting = split_meeting(&state, "Synthetic constellation notes", cx);
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let queue = Queue::open(lib.root()).unwrap();
        let (_, visual) = split_shell(&state, cx);
        let fail = || {
            let job = lib
                .write(|tx| {
                    queue.restart_finished(
                        tx,
                        ENRICH_KIND,
                        meeting.as_str(),
                        serde_json::json!({ "meeting_id": meeting, "interactive": true }),
                    )
                })
                .unwrap();
            let lease = queue
                .claim(&lib, &job, &FakeProcessProbe::new(100))
                .unwrap()
                .unwrap();
            lease.fail(&lib, "synthetic failure").unwrap();
            let failure_attempt = queue.get(&job).unwrap().failure_attempt();
            lease.release(&lib).unwrap();
            assert_eq!(queue.get(&job).unwrap().failure_attempt(), failure_attempt);
            broscribe_ipc::JobProgress {
                job_id: job.to_string(),
                kind: ENRICH_KIND.into(),
                meeting_id: Some(meeting.clone()),
                phase: "failed".into(),
                fraction: None,
                failure_attempt,
                message: Some("synthetic failure".into()),
            }
        };
        let publish = |visual: &mut gpui::VisualTestContext, event: &broscribe_ipc::JobProgress| {
            state.update(visual, |state, cx| state.daemon_progress(event, cx));
            visual.run_until_parked();
        };
        let first = fail();
        assert!(first.failure_attempt.is_some());
        publish(visual, &first);
        open_activity(visual);
        kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        publish(visual, &first);
        assert!(visual.debug_bounds("nav-activity-badge").is_none());
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("nav-activity")),
                ("ListItem", "Activity")
            );
            assert!(tree.all("activity-jobs").is_empty());
        });

        let second = fail();
        assert_eq!(first.job_id, second.job_id);
        assert_ne!(first.failure_attempt, second.failure_attempt);
        publish(visual, &second);
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("job-dismiss")).0, "Button");
        });
    }

    #[gpui::test]
    fn activity_failed_recording_shows_context_actions_and_persists_dismiss_across_relaunch(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::queue::{Queue, RECORD_FINAL_KIND};
        use broscribe_ipc::{DaemonState, Event, StoppedRecording, StoppedRecordingState};
        use broscribe_platform::fakes::FakeProcessProbe;

        let dir = tempfile::tempdir().unwrap();
        let discarded_commands = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let state = shell_state_with_fake_cli(cx, dir.path(), {
            let discarded_commands = discarded_commands.clone();
            move |req, _| {
                let joined = req.full_joined();
                if joined.contains("record discard") {
                    discarded_commands.lock().unwrap().push(joined.clone());
                }
                if joined.contains("record discard --session s-20260104-141500-cafe --yes") {
                    Ok(serde_json::json!({
                        "status": "discarded",
                        "session_id": "s-20260104-141500-cafe",
                        "cleanup": "pending"
                    }))
                } else {
                    crate::test_support::cli_result_raw(0, b"")
                }
            }
        });
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let queue = Queue::open(lib.root()).unwrap();
        let probe = FakeProcessProbe::new(1);
        let session = "s-20260104-141500-cafe";
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let journal_dir = broscribe_core::lifecycle::journal_root(&data_dir).join(session);
        let job = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({
                        "session_id": session,
                        "journal_dir": journal_dir,
                    }),
                )
            })
            .unwrap();
        let lease = queue.claim(&lib, &job, &probe).unwrap().unwrap();
        lease
            .fail_terminal(&lib, "model missing: /synthetic/private/parakeet-tdt")
            .unwrap();
        lease.release(&lib).unwrap();

        let daemon_state: DaemonState = serde_json::from_value(serde_json::json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": lib.root().canonicalize().unwrap(),
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        let mut reported = daemon_state.clone();
        reported.stopped.push(StoppedRecording {
            session_id: session.into(),
            title: Some("Synthetic quarterly review".into()),
            tags: Vec::new(),
            stopped_at: chrono::Utc::now(),
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Failed {
                error: Some("model missing: /synthetic/private/parakeet-tdt".into()),
            },
        });
        let daemon = cx.update(|cx| {
            crate::daemon::DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(data_dir.clone())),
                cx,
            )
        });
        daemon.update(cx, |daemon, cx| daemon.lost(None, cx));
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        daemon.update(cx, |daemon, cx| {
            daemon.received(Event::State(Box::new(reported.clone())), cx)
        });
        state.update(cx, |state, cx| state.refresh_activity(cx));
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.run_until_parked();

        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("job-target")).1,
                "Synthetic quarterly review"
            );
            assert_eq!(
                tree.read(tree.find("job-failure")).1,
                "A speech model it needs isn't installed."
            );
            assert_eq!(tree.read(tree.find("job-try-again")).0, "Button");
            assert_eq!(tree.read(tree.find("job-discard-recording")).0, "Button");
            assert_eq!(tree.read(tree.find("job-models")).0, "Button");
            assert_eq!(tree.read(tree.find("job-copy-details")).0, "Button");
            assert_eq!(tree.read(tree.find("job-dismiss")).0, "Button");
        });

        // Copy details puts path-free diagnostic info on the clipboard.
        kit::dialog_gate::click(visual, "job-copy-details", Role::Button);
        visual.run_until_parked();
        let copied = visual
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        assert!(copied.contains(job.as_str()), "{copied}");
        assert!(
            copied.contains("Cause: A speech model it needs isn't installed."),
            "{copied}"
        );
        assert!(
            !copied.contains("/synthetic/private"),
            "Copy details must never leak raw filesystem paths: {copied}"
        );

        // Discard recording opens a destructive confirmation dialog before running CLI.
        kit::dialog_gate::click(visual, "job-discard-recording", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-discard-title")).1,
                "Discard “Synthetic quarterly review”?"
            );
        });
        assert!(
            super::transient_editors::check::focused_element(visual)
                .as_deref()
                .is_some_and(|id| id.contains("activity-discard-cancel"))
        );
        assert!(discarded_commands.lock().unwrap().is_empty());
        // Escape closes the dialog without discarding and restores focus to Discard recording.
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(discarded_commands.lock().unwrap().is_empty());
        assert!(
            super::transient_editors::check::focused_element(visual)
                .as_deref()
                .is_some_and(|id| id.contains("job-discard-recording")),
            "expected focus back on job-discard-recording after Escape, got {:?}",
            super::transient_editors::check::focused_element(visual)
        );
        // Re-open and cancel via Cancel button; focus returns to Discard recording again.
        kit::dialog_gate::click(visual, "job-discard-recording", Role::Button);
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "activity-discard-cancel", Role::Button);
        visual.run_until_parked();
        assert!(discarded_commands.lock().unwrap().is_empty());
        assert!(
            super::transient_editors::check::focused_element(visual)
                .as_deref()
                .is_some_and(|id| id.contains("job-discard-recording")),
            "expected focus back on job-discard-recording after Cancel, got {:?}",
            super::transient_editors::check::focused_element(visual)
        );

        // Clicking Dismiss persists to job.json and keeps the popover open long
        // enough to show that the unsaved recording is still kept on disk.
        kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        visual.run_until_parked();
        assert!(queue.get(&job).unwrap().failure_dismissed());
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-feedback")),
                (
                    "Status",
                    "Dismissed from Activity. The recording is still kept."
                )
            );
        });
        assert!(visual.debug_bounds("nav-activity-badge").is_none());
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("nav-activity")),
                ("ListItem", "Activity")
            );
            assert!(tree.all("activity-jobs").is_empty());
        });

        // Restarting and failing the recording again surfaces it again. If the
        // session leaves the failed state while Discard confirmation is open,
        // confirming refuses to run `record discard`.
        lib.write(|tx| {
            queue.restart_finished(
                tx,
                RECORD_FINAL_KIND,
                session,
                serde_json::json!({
                    "session_id": session,
                    "journal_dir": journal_dir,
                }),
            )
        })
        .unwrap();
        let lease2 = queue.claim(&lib, &job, &probe).unwrap().unwrap();
        lease2.fail_terminal(&lib, "worker crashed").unwrap();
        lease2.release(&lib).unwrap();
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        open_activity(visual);
        kit::dialog_gate::click(visual, "job-discard-recording", Role::Button);
        visual.run_until_parked();
        // Daemon transitions the stopped recording to Processing (e.g. retried elsewhere).
        let mut retrying = daemon_state;
        retrying.stopped.push(StoppedRecording {
            session_id: session.into(),
            title: Some("Synthetic quarterly review".into()),
            tags: Vec::new(),
            stopped_at: chrono::Utc::now(),
            stop_reason: None,
            frozen_journal_folder: None,
            state: StoppedRecordingState::Running { fraction: None },
        });
        daemon.update(visual, |daemon, cx| {
            daemon.received(Event::State(Box::new(retrying)), cx)
        });
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "activity-discard-confirm", Role::Button);
        visual.run_until_parked();
        assert!(
            discarded_commands.lock().unwrap().is_empty(),
            "stale discard confirmation must not discard a retried recording"
        );
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-feedback")),
                (
                    "Alert",
                    "This recording changed while the confirmation was open."
                )
            );
        });

        // Restore failed state and confirm Discard cleanly: appends --yes only after confirmation.
        daemon.update(visual, |daemon, cx| {
            daemon.received(Event::State(Box::new(reported)), cx)
        });
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "job-discard-recording", Role::Button);
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "activity-discard-confirm", Role::Button);
        visual.run_until_parked();
        assert!(
            discarded_commands
                .lock()
                .unwrap()
                .iter()
                .any(|cmd| cmd.contains("record discard --session s-20260104-141500-cafe --yes")),
            "{:?}",
            discarded_commands.lock().unwrap()
        );
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-feedback")),
                (
                    "Status",
                    "Recording discarded. Its files are being removed in the background."
                )
            );
        });

        // Dismiss this second failure and verify a fresh AppState (relaunch) stays empty.
        let attempt2 = queue.get(&job).unwrap().failure_attempt().unwrap();
        lib.write(|tx| queue.dismiss_failed(tx, &job, Some(&attempt2), &probe))
            .unwrap();
        let relaunched = shell_state(cx, dir.path());
        relaunched.update(cx, |state, cx| state.refresh_activity(cx));
        let (_, relaunched_visual) = split_shell(&relaunched, cx);
        relaunched_visual.run_until_parked();
        assert!(
            relaunched_visual
                .debug_bounds("nav-activity-badge")
                .is_none()
        );
        relaunched_visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("nav-activity")),
                ("ListItem", "Activity")
            );
        });
    }

    #[gpui::test]
    fn activity_suppresses_live_events_for_superseded_drafts_and_cli_dismissals_and_keeps_fallback_dismiss(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::queue::{
            IMPORT_KIND, JobState, Queue, RECORD_FINAL_KIND, RECORD_PROVISIONAL_KIND,
        };
        use broscribe_platform::fakes::FakeProcessProbe;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let lib = state.read_with(cx, |state, _| state.library().clone());
        let data_dir = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let queue = Queue::open(lib.root()).unwrap();
        let probe = FakeProcessProbe::new(1);
        let (_, visual) = super::u56_tests::root_shell(&state, cx);

        // 1. Live record-provisional failure arrives while the app is open, then
        // record-final is enqueued (suppressing the draft in snapshot) and later
        // succeeds and deletes the draft folder (emitting JobDone). Neither stage
        // may resurrect a ghost row from recent_failures.
        let session = "s-20260106-100000-cafe";
        let journal_dir = broscribe_core::lifecycle::journal_root(&data_dir).join(session);
        let draft = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_PROVISIONAL_KIND,
                    &format!("{session}@mic10.system10"),
                    serde_json::json!({
                        "session_id": session,
                        "journal_dir": journal_dir,
                    }),
                )
            })
            .unwrap();
        let lease = queue.claim(&lib, &draft, &probe).unwrap().unwrap();
        lease
            .fail_terminal(&lib, "worker exited without completing the job")
            .unwrap();
        lease.release(&lib).unwrap();
        let draft_attempt = queue.get(&draft).unwrap().failure_attempt();

        state.update(visual, |state, cx| {
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: draft.to_string(),
                    kind: RECORD_PROVISIONAL_KIND.into(),
                    meeting_id: None,
                    phase: "gave_up".into(),
                    fraction: None,
                    failure_attempt: draft_attempt.clone(),
                    message: Some("worker exited without completing the job".into()),
                },
                cx,
            );
        });
        visual.run_until_parked();
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("job-dismiss")).0, "Button");
        });

        let final_job = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    session,
                    serde_json::json!({
                        "session_id": session,
                        "journal_dir": journal_dir,
                    }),
                )
            })
            .unwrap();
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("activity-failed-indicator").is_empty(),
                "superseded provisional failure must not resurrect from recent_failures"
            );
        });

        // Final job completes, removes the superseded draft folder, and emits JobDone.
        let final_lease = queue.claim(&lib, &final_job, &probe).unwrap().unwrap();
        final_lease
            .commit(&lib, JobState::Done, |_, _| Ok(()))
            .unwrap();
        final_lease.release(&lib).unwrap();
        lib.write(|tx| queue.remove_superseded_provisional(tx, session, &probe))
            .unwrap();
        state.update(visual, |state, cx| {
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: final_job.to_string(),
                    kind: RECORD_FINAL_KIND.into(),
                    meeting_id: None,
                    phase: "done".into(),
                    fraction: Some(1.0),
                    failure_attempt: None,
                    message: None,
                },
                cx,
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("activity-failed-indicator").is_empty(),
                "deleted superseded provisional failure must not resurrect after JobDone"
            );
        });

        // 2. A live failure dismissed externally (CLI/MCP) while the app is open
        // stays hidden on refresh rather than resurrecting from recent_failures.
        let import_job = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_KIND,
                    "cli-dismissed",
                    serde_json::json!({"path": "synthetic-cli.wav"}),
                )
            })
            .unwrap();
        let lease = queue.claim(&lib, &import_job, &probe).unwrap().unwrap();
        lease.fail_terminal(&lib, "worker crashed").unwrap();
        lease.release(&lib).unwrap();
        let import_attempt = queue.get(&import_job).unwrap().failure_attempt();
        state.update(visual, |state, cx| {
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: import_job.to_string(),
                    kind: IMPORT_KIND.into(),
                    meeting_id: None,
                    phase: "gave_up".into(),
                    fraction: None,
                    failure_attempt: import_attempt.clone(),
                    message: Some("worker crashed".into()),
                },
                cx,
            );
        });
        visual.run_until_parked();
        lib.write(|tx| queue.dismiss_failed(tx, &import_job, import_attempt.as_deref(), &probe))
            .unwrap();
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("activity-failed-indicator").is_empty(),
                "CLI/MCP-dismissed failure must not resurrect from recent_failures"
            );
        });
        // Even if the externally dismissed job is subsequently pruned from disk,
        // the cached failure event stays retired and must not resurrect it.
        lib.write(|tx| {
            queue.prune(
                tx,
                &probe,
                &broscribe_core::queue::PruneCriteria {
                    done: false,
                    failed: true,
                    quarantine_invalid: false,
                    min_age: std::time::Duration::ZERO,
                    kinds: vec![IMPORT_KIND.into()],
                    limit: usize::MAX,
                },
            )
        })
        .unwrap();
        assert!(!queue.job_dir(&import_job).exists());
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                tree.all("activity-failed-indicator").is_empty(),
                "pruning an externally dismissed failure must not resurrect it"
            );
        });

        // 3. A job holding the only copy of a moved file offers NO Dismiss button,
        // keeps its durable recovery instructions even when a live event matches,
        // and cannot be hidden by an early in-memory dismissal. A non-durable
        // snapshot failure (e.g. another profile's job) still offers in-session
        // Dismiss and clears when clicked.
        let kept_job = lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    IMPORT_KIND,
                    "only-copy-ui",
                    serde_json::json!({"path": "kept.wav"}),
                )
            })
            .unwrap();
        let kept = queue.job_dir(&kept_job).join("kept.wav");
        std::fs::write(&kept, b"audio").unwrap();
        let kept_lease = queue.claim(&lib, &kept_job, &probe).unwrap().unwrap();
        kept_lease
            .fail_keeping(&lib, "decode error: bad audio", kept)
            .unwrap();
        kept_lease.release(&lib).unwrap();
        let kept_attempt = queue.get(&kept_job).unwrap().failure_attempt().unwrap();
        state.update(visual, |state, cx| {
            // Simulate a live failure event + early transient in-memory dismiss
            // landing before the queue snapshot identifies holds_only_copy.
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: kept_job.to_string(),
                    kind: IMPORT_KIND.into(),
                    meeting_id: None,
                    phase: "gave_up".into(),
                    fraction: None,
                    failure_attempt: Some(kept_attempt.clone()),
                    message: Some("decode error: bad audio".into()),
                },
                cx,
            );
            state.dismiss_job_failure(kept_job.to_string(), kept_attempt.clone(), cx);
            state.refresh_activity(cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.all("activity-jobs").len(),
                1,
                "Activity popover should still be open"
            );
            assert!(
                tree.read(tree.find("job-failure"))
                    .1
                    .contains("BroScribe kept the moved file in the library folder"),
                "live failure event must not overwrite durable only-copy guidance: {}",
                tree.read(tree.find("job-failure")).1
            );
            assert!(
                tree.all("job-dismiss").is_empty(),
                "only-copy job must never offer Dismiss"
            );
            use crate::i18n::{self, Key, Locale};
            for locale in [Locale::PtBr, Locale::FrFr] {
                i18n::apply_locale(locale, cx);
                let tree = a11y_tree::draw_and_read(window, cx);
                let warning = tree.read(tree.find("job-failure")).1;
                assert!(
                    warning.contains(i18n::t_in(locale, Key::FeedbackImportKeptFile)),
                    "{warning}"
                );
                assert!(tree.all("job-dismiss").is_empty());
            }
            i18n::apply_locale(Locale::EnUs, cx);
        });

        // A foreign-profile job (no durable Dismiss) still keeps in-session Dismiss.
        let other_dir = dir.path().join("other-profile");
        std::fs::create_dir_all(&other_dir).unwrap();
        let other_session = "s-20260107-100000-face";
        let other_lib = broscribe_core::Library::open(lib.root())
            .unwrap()
            .with_cleanup_profile(&other_dir);
        let foreign_job = other_lib
            .write(|tx| {
                queue.enqueue(
                    tx,
                    RECORD_FINAL_KIND,
                    other_session,
                    serde_json::json!({
                        "session_id": other_session,
                        "journal_dir": broscribe_core::lifecycle::journal_root(&other_dir).join(other_session),
                    }),
                )
            })
            .unwrap();
        let foreign_lease = queue
            .claim(&other_lib, &foreign_job, &probe)
            .unwrap()
            .unwrap();
        foreign_lease
            .fail_terminal(&other_lib, "worker crashed")
            .unwrap();
        foreign_lease.release(&other_lib).unwrap();
        assert!(
            !lib.can_run_job(&queue.get(&foreign_job).unwrap()),
            "fixture must be treated as another profile's job"
        );
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("activity-jobs").len(), 1);
            assert_eq!(
                tree.all("job-dismiss").len(),
                1,
                "foreign-profile failure keeps in-session Dismiss while only-copy stays undismissable"
            );
        });
        kit::dialog_gate::click(visual, "job-dismiss", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("activity-jobs").len(), 1);
            assert!(
                tree.all("job-dismiss").is_empty(),
                "foreign-profile row clears via in-session Dismiss without error"
            );
            assert!(tree.all("activity-feedback").is_empty());
        });
    }

    #[gpui::test]
    fn worker_notices_use_top_banners_and_keep_raw_details_for_copy(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_, visual) = split_shell(&state, cx);
        let notice = |window: &mut Window, cx: &mut App| {
            let tree = a11y_tree::draw_and_read(window, cx);
            let notice = tree.find("jobs-worker");
            assert!(notice < tree.find("library"));
            assert!(tree.all("status-area").is_empty());
            let (role, text) = tree.read(notice);
            (role.to_owned(), text.to_owned())
        };

        // SHL-F85: Restarting is NOT rendered in the global shell banner on non-Activity routes.
        state.update(visual, |state, cx| {
            state.set_worker_state(WorkerState::Restarting { crashes: 1 });
            cx.notify();
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("jobs-worker").is_empty());
        });

        // On Route::Activity, Restarting renders above groups (static Attention, uncounted).
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("jobs-worker").len(), 1);
            assert_eq!(
                tree.read(tree.find("jobs-worker")),
                (
                    "Status",
                    "Background jobs stopped unexpectedly. Retrying · attempt 2"
                )
            );
            assert!(tree.all("activity-counts").is_empty());
            assert!(
                tree.all("activity-empty").is_empty(),
                "Restarting banner suppresses the calm empty state"
            );
        });
        assert!(job_button(visual, "Diagnostics").is_some());
        assert!(job_button(visual, "Copy details").is_some());

        // Return to Meetings: Unavailable renders in the global shell banner.
        state.update(visual, |state, cx| {
            state.navigate(Route::Meetings, cx);
        });
        visual.run_until_parked();
        for (worker, role, text, button) in [
            (
                WorkerState::Unavailable {
                    detail: "/synthetic/private".into(),
                    crashes: None,
                },
                "Alert",
                "Background jobs can't run. BroScribe's command-line tool couldn't start.",
                "Try again",
            ),
            (
                WorkerState::Unavailable {
                    detail: "/synthetic/private".into(),
                    crashes: Some(5),
                },
                "Alert",
                "Background jobs can't run. They stopped unexpectedly 5 times in a row.",
                "Try again",
            ),
        ] {
            state.update(visual, |state, cx| {
                state.set_worker_state(worker);
                cx.notify();
            });
            visual.run_until_parked();
            assert_eq!(visual.update(notice), (role.into(), text.into()));
            assert!(job_button(visual, button).is_some());
        }
        let copy = job_button(visual, "Copy details").unwrap();
        visual.simulate_click(copy.center(), gpui::Modifiers::default());
        assert_eq!(
            visual
                .read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("/synthetic/private")
        );

        // On Route::Activity, Unavailable renders ONCE inside Needs you (not duplicated in shell).
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("jobs-worker").len(), 1);
            let list = tree.find("activity-jobs");
            let worker_node = tree.find("jobs-worker");
            assert!(
                tree.subtree(list).contains(&worker_node),
                "Unavailable banner must render inside Activity's Needs you list"
            );
            assert_eq!(
                tree.read(tree.find("activity-counts")),
                ("Label", "1 needs you")
            );
            assert_eq!(
                tree.read(tree.find("nav-activity")),
                ("ListItem", "Activity, 1 needs you")
            );
        });
    }

    #[test]
    fn toolbar_chrome_uses_the_host_and_the_compositor() {
        assert_eq!(
            ToolbarChrome::for_window(HostPlatform::MacOs, false),
            ToolbarChrome::Unified
        );
        assert_eq!(
            ToolbarChrome::for_window(HostPlatform::Windows, false),
            ToolbarChrome::Native
        );
        assert_eq!(
            ToolbarChrome::for_window(HostPlatform::Linux, false),
            ToolbarChrome::Native
        );
        assert_eq!(
            ToolbarChrome::for_window(HostPlatform::Linux, true),
            ToolbarChrome::Client
        );
        assert!(crate::menu::has_global_menu_bar(HostPlatform::MacOs));
        assert!(!crate::menu::has_global_menu_bar(HostPlatform::Windows));
        assert!(!crate::menu::has_global_menu_bar(HostPlatform::Linux));
    }

    /// The main window, the startup error and the maintenance window, as a
    /// launch opens them (without gpui-component's `Root`, which adds no
    /// title bar).
    fn launch_windows(
        cx: &mut TestAppContext,
        dir: &std::path::Path,
    ) -> (
        gpui::WindowHandle<MainWindow>,
        gpui::WindowHandle<StartupErrorView>,
        gpui::WindowHandle<MaintenanceView>,
    ) {
        use crate::launch::StartupStage;

        let state = shell_state(cx, dir);
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let main = cx.add_window(|window, cx| MainWindow::new(state, deps, window, cx));
        let failure = StartupFailure::new(
            StartupStage::Config,
            Some(PathBuf::from("/synthetic/config.toml")),
        );
        let error = cx
            .add_window(move |_, cx| StartupErrorView::new(failure, Rc::new(|_: &mut App| {}), cx));
        let data_dir = dir.join("data");
        let maintenance = cx.add_window(move |_, _| MaintenanceView {
            data_dir,
            copied: false,
        });
        (main, error, maintenance)
    }

    /// SHL-03: macOS, Windows and a server-decorated Linux window report
    /// server-side decorations, and no window gains anything.
    #[gpui::test]
    fn server_side_decorations_add_no_title_bar_to_any_launch_window(cx: &mut TestAppContext) {
        use chrome::testing::{chrome, title_heading};

        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui::init);
        let (main, error, maintenance) = launch_windows(cx, dir.path());
        for window in [main.into(), error.into(), maintenance.into()] {
            chrome(window, cx).assert_none();
        }
        assert_eq!(title_heading(main, cx), None);
        assert_eq!(title_heading(error, cx), None);
        assert_eq!(title_heading(maintenance, cx), None);
        for (window, title) in [
            (main.into(), "toolbar-title"),
            (error.into(), "startup-error-title"),
            (maintenance.into(), "maintenance-heading"),
        ] {
            cx.update_window(window, |_, window, cx| {
                a11y_tree::draw_and_read(window, cx).assert_title(title);
            })
            .unwrap();
        }
    }

    /// SHL-03: where the compositor leaves decorations to the app, each
    /// window's first row is BroScribe's title bar: the window's title as a
    /// heading and Minimize, Maximize and Close as named buttons. Opening
    /// the window focuses nothing in it, and Close closes the window.
    #[gpui::test]
    fn client_side_decorations_give_every_launch_window_a_title_bar(cx: &mut TestAppContext) {
        use chrome::testing::{chrome, report_client_decorations, title_heading};
        use chrome::{CLOSE_LABEL, MAXIMIZE_LABEL, MINIMIZE_LABEL};

        let dir = tempfile::tempdir().unwrap();
        cx.update(gpui::init);
        // What each window focuses on open without a bar.
        let (main, error, maintenance) = launch_windows(cx, &dir.path().join("server"));
        let focused_without = [main.into(), error.into(), maintenance.into()]
            .map(|window| chrome(window, cx).focused);

        report_client_decorations(cx);
        let (main, error, maintenance) = launch_windows(cx, &dir.path().join("client"));
        let windows = [main.into(), error.into(), maintenance.into()];
        assert_eq!(
            title_heading(main, cx),
            Some(windows::title_for(
                broscribe_platform_native::NativePlatform::host_platform(),
                "Meetings"
            ))
        );
        assert_eq!(
            title_heading(error, cx).as_deref(),
            Some("BroScribe can't start")
        );
        let host = broscribe_platform_native::NativePlatform::host_platform();
        assert_eq!(
            title_heading(maintenance, cx),
            Some(windows::title_for(host, windows::maintenance_title(host)))
        );
        // The main window follows the configured language on every state update.
        let state = main.read_with(cx, |main, _| main.state.clone()).unwrap();
        let set_language = |locale, cx: &mut TestAppContext| {
            state.update(cx, |state, cx| {
                let mut config = state.config().clone();
                config.app.language = broscribe_core::config::AppLanguage::Fixed(locale);
                state.set_config(config, cx);
            });
            cx.run_until_parked();
        };
        set_language(Locale::FrFr, cx);
        assert_eq!(
            title_heading(error, cx).as_deref(),
            Some("Impossible de démarrer BroScribe")
        );
        assert_eq!(
            chrome(error.into(), cx).control_labels(),
            ["Réduire", "Agrandir", "Fermer"]
        );
        set_language(Locale::EnUs, cx);
        for (window, focused_without) in windows.into_iter().zip(focused_without) {
            let shown = chrome(window, cx);
            shown.assert_first();
            // The recording controls' Close-only bar is theirs alone.
            assert_eq!(
                shown.control_labels(),
                [MINIMIZE_LABEL, MAXIMIZE_LABEL, CLOSE_LABEL]
            );
            assert_eq!(
                shown.focused, focused_without,
                "the title bar changed what the window focuses on open"
            );

            let close = shown.control(CLOSE_LABEL).bounds.center();
            gpui::VisualTestContext::from_window(window, cx)
                .simulate_click(close, gpui::Modifiers::default());
            cx.run_until_parked();
            assert!(
                window.update(cx, |_, _, _| ()).is_err(),
                "Close left the window open"
            );
        }
    }

    /// Saves `size` the way Settings and the View menu do (a new revision
    /// under the config lock) and returns the saved config.
    fn save_reading_size(data_dir: &std::path::Path, size: ReadingSize) -> Config {
        Config::update(data_dir, |config| {
            config.appearance.reading_size = size;
            Ok(())
        })
        .map(|(config, ())| config)
        .unwrap()
    }

    fn assert_first_frame_at_largest(
        cx: &mut TestAppContext,
        appearance: broscribe_core::config::ThemeChoice,
        previous_mode: gpui::component::ThemeMode,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        Config::update(&data, |config| {
            config.appearance.reading_size = ReadingSize::Largest;
            config.appearance.theme = appearance;
            config.setup.completed_steps.push(ASSISTANT_DONE.into());
            Ok(())
        })
        .unwrap();
        let saved = Config::load(&data).unwrap();
        state.update(cx, |state, cx| state.set_config(saved, cx));
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        cx.update(|cx| {
            theme::init(cx);
            Theme::change(previous_mode, None, cx);
            follow_reading_size(&state, cx);
            let handle = open_main_window(&state, &deps, cx).unwrap();
            // open_window has already painted synchronously. Inspect its
            // scale before the global theme observer can repair anything.
            handle
                .update(cx, |_, window, cx| {
                    assert_eq!(cx.theme().is_dark(), !previous_mode.is_dark());
                    assert_eq!(window.rem_size(), px(32.));
                })
                .unwrap();
        });
    }

    #[gpui::test]
    fn dark_launch_paints_at_saved_largest_before_theme_observers(cx: &mut TestAppContext) {
        assert_first_frame_at_largest(
            cx,
            broscribe_core::config::ThemeChoice::Dark,
            gpui::component::ThemeMode::Light,
        );
    }

    #[gpui::test]
    fn light_launch_paints_at_saved_largest_before_theme_observers(cx: &mut TestAppContext) {
        assert_first_frame_at_largest(
            cx,
            broscribe_core::config::ThemeChoice::Light,
            gpui::component::ThemeMode::Dark,
        );
    }

    #[gpui::test]
    fn the_saved_reading_size_scales_theme_text_and_keeps_the_theme(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        std::fs::create_dir_all(&data_dir).unwrap();
        cx.update(gpui::init);
        let theme = |cx: &mut TestAppContext| {
            cx.update(|cx| {
                let theme = cx.theme();
                (
                    theme.font_size,
                    theme.mono_font_size,
                    theme.background,
                    theme.mode,
                )
            })
        };
        let (base, mono, background, mode) = theme(cx);
        // Following twice (a reopened window) scales once.
        cx.update(|cx| {
            follow_reading_size(&state, cx);
            follow_reading_size(&state, cx);
        });
        let mut older = None;
        let steps = ReadingSize::ALL.into_iter().rev().chain(ReadingSize::ALL);
        for (i, size) in steps.enumerate() {
            let saved = save_reading_size(&data_dir, size);
            if i == 1 {
                // Larger, saved before the final Largest.
                older = Some(saved.clone());
            }
            state.update(cx, |s, cx| s.set_config(saved, cx));
            cx.run_until_parked();
            let (font, mono_font, bg, now_mode) = theme(cx);
            assert_eq!(font, base * size.scale(), "{size:?}");
            assert_eq!(mono_font, mono * size.scale(), "{size:?}");
            assert_eq!((bg, now_mode), (background, mode), "colours and mode stay");
        }
        // An older revision arriving late changes nothing.
        state.update(cx, |s, cx| s.set_config(older.unwrap(), cx));
        cx.run_until_parked();
        assert_eq!(theme(cx).0, base * ReadingSize::Largest.scale());

        // Another process saves a size: the next activation reads it back.
        save_reading_size(&data_dir, ReadingSize::Small);
        cx.update(|cx| reload_config(&state, cx));
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(s.config().appearance.reading_size, ReadingSize::Small)
        });
        assert_eq!(theme(cx).0, base * ReadingSize::Small.scale());
    }

    #[gpui::test]
    fn switching_appearance_keeps_the_reading_size(cx: &mut TestAppContext) {
        use gpui::component::ThemeMode;
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data_dir = state.read_with(cx, |s, _| s.paths().data_dir.clone());
        std::fs::create_dir_all(&data_dir).unwrap();
        cx.update(|cx| {
            theme::init(cx);
            Theme::change(ThemeMode::Light, None, cx);
        });
        let base = cx.update(|cx| cx.theme().font_size);
        let saved = save_reading_size(&data_dir, ReadingSize::Larger);
        state.update(cx, |s, cx| s.set_config(saved, cx));
        cx.update(|cx| follow_reading_size(&state, cx));
        cx.run_until_parked();
        for mode in [ThemeMode::Dark, ThemeMode::Light, ThemeMode::Dark] {
            cx.update(|cx| Theme::change(mode, None, cx));
            cx.run_until_parked();
            cx.update(|cx| {
                let name = if mode.is_dark() {
                    theme::DARK
                } else {
                    theme::LIGHT
                };
                assert_eq!(cx.theme().theme_name().as_ref(), name);
                assert_eq!(cx.theme().font_size, base * ReadingSize::Larger.scale());
            });
        }
    }

    /// The name and live-region rules: a `Label` is named by its value and
    /// carries no label; every other role is named by its label and carries no
    /// value, so no platform reads the text twice. `Status` is `Live::Polite`,
    /// `Alert` is `Live::Assertive`, and no other role (including `Label`,
    /// `Heading`, `Timer`, `Meter`) is live (ACC-01 / ACC-18).
    #[test]
    fn spoken_names_a_label_by_its_value_and_other_roles_by_their_label() {
        use gpui::accesskit::Live;

        const TEXT: &str = "Synthetic line";
        for (role, expected_live) in [
            (Role::Label, None),
            (Role::Heading, None),
            (Role::Status, Some(Live::Polite)),
            (Role::Alert, Some(Live::Assertive)),
            (Role::Note, None),
            (Role::Timer, None),
            (Role::Meter, None),
        ] {
            let line = text_line("synthetic-line", role, TEXT);
            let (_, node) = a11y_written(&line).expect("an identified node");
            if role == Role::Label {
                assert_eq!((node.value(), node.label()), (Some(TEXT), None));
            } else {
                assert_eq!((node.label(), node.value()), (Some(TEXT), None), "{role:?}");
            }
            assert_eq!(node.live(), expected_live, "{role:?}");
            assert_eq!(
                a11y_name(&line),
                Some(("synthetic-line".to_owned(), role, TEXT.to_owned()))
            );
        }
        let (_, node) = a11y_written(&heading("synthetic-heading", TEXT)).unwrap();
        assert_eq!((node.role(), node.label()), (Role::Heading, Some(TEXT)));
        assert_eq!(node.level(), Some(2));
        assert_eq!(node.live(), None);
        let (_, title_node) = a11y_written(&title("synthetic-title", TEXT)).unwrap();
        assert_eq!(title_node.level(), Some(1));
        let (_, subheading_node) = a11y_written(&subheading("synthetic-subheading", TEXT)).unwrap();
        assert_eq!(subheading_node.level(), Some(3));
        for (mut element, role) in [
            (title("title", TEXT), TextRole::Title),
            (heading("heading", TEXT), TextRole::Section),
            (subheading("subheading", TEXT), TextRole::Label),
        ] {
            assert_eq!(element.text_style(), div().text_role(role).text_style());
        }

        let mut timer = timer_line("synthetic-timer", "Saving in", "8 seconds", "Saving in 8 s");
        type_scale::tests::assert_tabular(&mut timer);
        let (timer_id, timer_node) = a11y_written(&timer).expect("timer node");
        assert_eq!(timer_id, "synthetic-timer");
        assert_eq!(timer_node.role(), Role::Timer);
        assert_eq!(timer_node.label(), Some("Saving in"));
        if broscribe_platform_native::NativePlatform::timer_value_uses_description() {
            assert_eq!(timer_node.description(), Some("8 seconds"));
            assert_eq!(timer_node.value(), None);
        } else {
            assert_eq!(timer_node.value(), Some("8 seconds"));
            assert_eq!(timer_node.description(), None);
        }
        assert_eq!(timer_node.live(), None);

        // Spoken words may differ from the visible child; the rule holds.
        let fact = div()
            .id("synthetic-fact")
            .spoken(Role::Label, "Field: value")
            .child("value");
        assert_eq!(
            a11y_name(&fact),
            Some((
                "synthetic-fact".to_owned(),
                Role::Label,
                "Field: value".to_owned()
            ))
        );
        let (_, fact_node) = a11y_written(&fact).unwrap();
        assert_eq!(fact_node.label(), None);
        assert_eq!(fact_node.live(), None);
    }

    #[test]
    fn clock_and_spoken_duration_helpers_format_cleanly() {
        assert_eq!(format_clock(0.0), "0:00");
        assert_eq!(format_clock(83.0), "1:23");
        assert_eq!(format_clock(427.0), "7:07");
        assert_eq!(format_clock(3725.0), "1:02:05");
        assert_eq!(format_clock(-3.0), "0:00");
        assert_eq!(format_clock(f64::NAN), "0:00");
        assert_eq!(format::spoken_seconds_in(Locale::EnUs, 1), "1 second");
        assert_eq!(format::spoken_seconds_in(Locale::EnUs, 8), "8 seconds");
        assert_eq!(
            format::spoken_duration_in(Locale::EnUs, 83),
            "1 minute 23 seconds"
        );
        assert_eq!(
            format::spoken_duration_in(Locale::EnUs, 3725),
            "1 hour 2 minutes 5 seconds"
        );
    }

    #[gpui::test]
    fn live_announcer_speaks_once_per_state_change_and_ignores_timer_ticks(
        cx: &mut TestAppContext,
    ) {
        use broscribe_platform::fakes::FakeAnnouncer;

        struct ProbeView {
            status: Option<String>,
            alert: Option<String>,
            countdown: u64,
            meter_dbfs: i32,
        }

        impl Render for ProbeView {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut Context<Self>,
            ) -> impl IntoElement {
                div()
                    .id("probe-root")
                    .children(
                        self.status
                            .clone()
                            .map(|s| text_line("probe-status", Role::Status, s)),
                    )
                    .children(
                        self.alert
                            .clone()
                            .map(|a| text_line("probe-alert", Role::Alert, a)),
                    )
                    .child(timer_line(
                        "probe-countdown",
                        "Saving in",
                        format::spoken_seconds_in(Locale::EnUs, self.countdown),
                        format!("Saving in {} s", self.countdown),
                    ))
                    .child(text_line(
                        "probe-meter",
                        Role::Label,
                        format!("Me: {} dBFS", self.meter_dbfs),
                    ))
            }
        }

        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| {
            gpui::init(cx);
            install_announcer(announcer.clone(), cx);
        });
        let window = cx.add_window(|_, _| ProbeView {
            status: Some("Idle".into()),
            alert: None,
            countdown: 10,
            meter_dbfs: -40,
        });
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
        };
        draw(cx);
        // Initial frame establishes baseline; nothing announced yet.
        assert!(announcer.take().is_empty());

        // Countdown and meter ticks redraw the window, but the live status
        // did not change so nothing is announced.
        for (countdown, dbfs) in [(9, -24), (8, -18), (7, -30)] {
            window
                .update(cx, |v, _, cx| {
                    v.countdown = countdown;
                    v.meter_dbfs = dbfs;
                    cx.notify();
                })
                .unwrap();
            draw(cx);
        }
        assert!(
            announcer.take().is_empty(),
            "timer and label ticks must not trigger announcements"
        );

        // Status changes once: announced at Medium priority.
        window
            .update(cx, |v, _, cx| {
                v.status = Some("Saving…".into());
                cx.notify();
            })
            .unwrap();
        draw(cx);
        assert_eq!(
            announcer.take(),
            vec![("Saving…".to_owned(), AnnouncementPriority::Medium)]
        );

        // Alert appears: announced at High priority, once.
        window
            .update(cx, |v, _, cx| {
                v.alert = Some("Disk space is low.".into());
                cx.notify();
            })
            .unwrap();
        draw(cx);
        assert_eq!(
            announcer.take(),
            vec![("Disk space is low.".to_owned(), AnnouncementPriority::High)]
        );

        // Another countdown tick with the same status and alert: silent.
        window
            .update(cx, |v, _, cx| {
                v.countdown = 6;
                cx.notify();
            })
            .unwrap();
        draw(cx);
        assert!(announcer.take().is_empty());
    }

    /// A window wrapped in `Root`, as every app window is, showing an
    /// optional alert and whatever pairs of `(parent id, live text)` it is
    /// given, each as a Status with the same local id.
    struct LiveWindow {
        alert: Option<&'static str>,
        statuses: Vec<(&'static str, &'static str)>,
        renders: usize,
    }

    impl Render for LiveWindow {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            div()
                .id("live-window")
                .child(text_line("live-window-label", Role::Label, "Not live"))
                .children(
                    self.alert
                        .map(|alert| text_line("live-window-alert", Role::Alert, alert)),
                )
                .children(self.statuses.iter().map(|(parent, text)| {
                    div()
                        .id(*parent)
                        .child(text_line("status", Role::Status, *text))
                }))
        }
    }

    fn live_window(
        cx: &mut TestAppContext,
        statuses: Vec<(&'static str, &'static str)>,
    ) -> (
        Arc<broscribe_platform::fakes::FakeAnnouncer>,
        gpui::AnyWindowHandle,
        Entity<LiveWindow>,
    ) {
        let announcer = Arc::new(broscribe_platform::fakes::FakeAnnouncer::new());
        cx.update(|cx| {
            gpui::init(cx);
            install_announcer(announcer.clone(), cx);
        });
        let view = Rc::new(std::cell::RefCell::new(None));
        let window = cx.add_window({
            let view = view.clone();
            move |window, cx| {
                let live = cx.new(|_| LiveWindow {
                    alert: None,
                    statuses,
                    renders: 0,
                });
                *view.borrow_mut() = Some(live.clone());
                Root::new(live, window, cx)
            }
        });
        cx.run_until_parked();
        let view = view.borrow().clone().expect("the window's view");
        (announcer, window.into(), view)
    }

    fn draw_live(window: gpui::AnyWindowHandle, cx: &mut TestAppContext) {
        cx.update_window(window, |_, window, cx| window.draw(cx).clear(cx))
            .unwrap();
        cx.run_until_parked();
    }

    /// Every draw of a `Root` window is compared, an empty one too: a first
    /// alert in a window that never had a live node is announced, and an
    /// alert that went away and comes back with the same words is announced
    /// again. Following draws never asks for one.
    #[gpui::test]
    fn every_draw_counts_so_a_returning_alert_speaks_again(cx: &mut TestAppContext) {
        const FAILURE: &str = "Couldn't save the title. Synthetic cause.";
        let (announcer, window, view) = live_window(cx, Vec::new());
        let set_alert = |alert: Option<&'static str>, cx: &mut TestAppContext| {
            view.update(cx, |v, cx| {
                v.alert = alert;
                cx.notify();
            });
        };

        // Baseline, then more draws with no live node at all.
        draw_live(window, cx);
        draw_live(window, cx);
        assert!(announcer.take().is_empty());

        // The window's first alert speaks, once.
        set_alert(Some(FAILURE), cx);
        draw_live(window, cx);
        draw_live(window, cx);
        // Gone: the empty draw forgets it.
        set_alert(None, cx);
        draw_live(window, cx);
        // Back with the same words: it speaks again.
        set_alert(Some(FAILURE), cx);
        draw_live(window, cx);
        assert_eq!(
            announcer.take(),
            vec![
                (FAILURE.to_owned(), AnnouncementPriority::High),
                (FAILURE.to_owned(), AnnouncementPriority::High),
            ]
        );

        // One render per draw: the announcer never notifies or asks for a
        // frame of its own. The test platform does not expose the window's
        // dirty flag, so check what would set it or deliver a frame: no
        // notification of the view, no next-frame callback queued.
        let notified = Rc::new(std::cell::Cell::new(0));
        let _watch = cx.update(|cx| {
            let notified = notified.clone();
            cx.observe(&view, move |_, _| notified.set(notified.get() + 1))
        });
        let renders = view.read_with(cx, |v, _| v.renders);
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |v, _| v.renders), renders);
        draw_live(window, cx);
        assert_eq!(view.read_with(cx, |v, _| v.renders), renders + 1);
        assert!(announcer.take().is_empty());
        let queued_frames = cx
            .update_window(window, |_, window, cx| window.simulate_next_frame(cx))
            .unwrap();
        assert_eq!(queued_frames, 0, "no frame requested after the flush");
        assert_eq!(notified.get(), 0, "the view was never notified");
    }

    /// Two live nodes with the same local id under different parents keep
    /// their own entries: redraws stay quiet, and a change speaks once.
    #[gpui::test]
    fn live_nodes_sharing_a_local_id_keep_their_own_entries(cx: &mut TestAppContext) {
        let (announcer, window, view) = live_window(
            cx,
            vec![("first", "Synthetic one"), ("second", "Synthetic two")],
        );
        for _ in 0..3 {
            view.update(cx, |_, cx| cx.notify());
            draw_live(window, cx);
        }
        assert!(announcer.take().is_empty(), "no fight between the two");

        view.update(cx, |v, cx| {
            v.statuses[1].1 = "Synthetic three";
            cx.notify();
        });
        draw_live(window, cx);
        draw_live(window, cx);
        assert_eq!(
            announcer.take(),
            vec![("Synthetic three".to_owned(), AnnouncementPriority::Medium)]
        );
    }

    /// Speaker rechecks while their meeting's Speakers tab is open: the
    /// Activity names the job live once; its counts there and every line of
    /// the tab's recheck box are non-live, so further count updates speak
    /// nothing on either surface. When the job succeeds the Activity drops
    /// its line without a word and the tab's one Status says the recheck
    /// finished, once on both surfaces together; redraws say nothing. For a
    /// later recheck, a failed read (the tab's Alert) and the job's failure
    /// (the Activity's Alert) each speak once.
    #[gpui::test]
    fn recheck_counts_stay_quiet_in_activity_and_the_speakers_tab(cx: &mut TestAppContext) {
        use broscribe_core::learning;

        let SpeakersTab {
            _dir,
            lib,
            s,
            model,
            state,
            announcer,
            window,
            shell,
            meeting,
        } = speakers_tab(cx);
        let request = lib
            .write(|tx| learning::request(tx, &model, Some(&s.meeting)))
            .unwrap();
        authorize_daemon_for_tests_app(&state, cx);
        state.update(cx, |st, cx| st.recheck_requested(request.clone(), cx));
        cx.run_until_parked();

        let progress = |phase: &str, message: Option<&str>, cx: &mut TestAppContext| {
            state.update(cx, |st, cx| {
                st.daemon_progress(
                    &broscribe_ipc::JobProgress {
                        job_id: request.job_id.to_string(),
                        kind: REIDENTIFY_KIND.into(),
                        meeting_id: None,
                        phase: phase.into(),
                        fraction: None,
                        failure_attempt: None,
                        message: message.map(Into::into),
                    },
                    cx,
                )
            });
            // The recheck's new status is read before the next draw.
            cx.run_until_parked();
        };
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
            announcer.take()
        };
        // The nodes each surface names, as (id, role, text).
        let named = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    let activity = shell.update(cx, |view, cx| {
                        spoken_log::while_building(|| {
                            view.activity.render_announcements_for_test(window, cx)
                        })
                        .1
                    });
                    let tab = meeting.update(cx, |view, cx| {
                        spoken_log::while_building(|| Render::render(view, window, cx)).1
                    });
                    let keep = |nodes: Vec<(String, Role, String)>, prefix: &str| {
                        nodes
                            .into_iter()
                            .filter(|(id, _, _)| id.starts_with(prefix))
                            .collect::<Vec<_>>()
                    };
                    (
                        keep(activity, "activity-announcement-"),
                        keep(tab, "speaker-recheck"),
                    )
                })
                .unwrap()
        };
        let node = |id: &str, role: Role, text: &str| (id.to_owned(), role, text.to_owned());
        let counts = |n: u32| {
            format!(
                "{n} meeting(s) updated: {n} named, 0 replaced, 0 demoted, 0 suggested, 0 \
                 cleared; 0 waiting"
            )
        };

        draw(cx);
        let (activity, tab) = named(cx);
        assert!(activity.is_empty(), "{activity:?}");
        assert_eq!(
            tab,
            [node(
                "speaker-recheck-line-0",
                Role::Label,
                "Checking other speakers, this meeting first…"
            )]
        );

        // The job starts and counts its first meeting: the Activity names it
        // once; the counts are labels on both surfaces.
        progress("started", None, cx);
        progress("progress", Some(&counts(1)), cx);
        assert_eq!(
            draw(cx),
            [(
                "Checking other speakers".to_owned(),
                AnnouncementPriority::Medium
            )]
        );
        // Two more count updates: nothing is spoken anywhere.
        for n in [2, 3] {
            progress("progress", Some(&counts(n)), cx);
            assert!(draw(cx).is_empty(), "counts {n} stay quiet");
            let (activity, tab) = named(cx);
            assert_eq!(
                activity,
                [node(
                    &format!("activity-announcement-{}", request.job_id),
                    Role::Status,
                    "Checking other speakers"
                )]
            );
            assert_eq!(
                tab,
                [node(
                    "speaker-recheck-line-0",
                    Role::Label,
                    &format!("Checking other speakers, this meeting first: {}", counts(n))
                )]
            );
        }

        // The job succeeds, as the queue worker would leave it: every
        // request processed, a report with nothing changed.
        let job_file = finish_recheck(&lib, &request.job_id, Vec::new());
        // The Activity's line goes without a word; the tab says the end once.
        progress("done", Some("synthetic summary"), cx);
        let finished = crate::i18n::t_in(
            crate::i18n::Locale::EnUs,
            crate::i18n::Key::PeopleRecheckFinished,
        );
        assert_eq!(
            draw(cx),
            [(finished.to_owned(), AnnouncementPriority::Medium)]
        );
        let (activity, tab) = named(cx);
        assert!(activity.is_empty(), "{activity:?}");
        assert_eq!(
            tab,
            [
                node("speaker-recheck-outcome", Role::Status, finished),
                node(
                    "speaker-recheck-line-0",
                    Role::Label,
                    "This meeting: no other speaker changed."
                ),
                node(
                    "speaker-recheck-line-1",
                    Role::Label,
                    "Other meetings: nothing changed."
                ),
            ]
        );
        // Redraws, with or without a notification, say nothing more.
        assert!(draw(cx).is_empty());
        state.update(cx, |_, cx| cx.notify());
        meeting.update(cx, |_, cx| cx.notify());
        assert!(draw(cx).is_empty());

        // A later naming asks again: the box goes back to checking without
        // a word, and the Activity names the job again once it starts.
        let again = lib
            .write(|tx| learning::request(tx, &model, Some(&s.meeting)))
            .unwrap();
        assert_eq!(again.job_id, request.job_id);
        state.update(cx, |st, cx| st.recheck_requested(again, cx));
        cx.run_until_parked();
        assert!(draw(cx).is_empty());
        let (_, tab) = named(cx);
        assert_eq!(
            tab,
            [node(
                "speaker-recheck-line-0",
                Role::Label,
                "Checking other speakers, this meeting first…"
            )]
        );
        progress("started", None, cx);
        assert_eq!(
            draw(cx),
            [(
                "Checking other speakers".to_owned(),
                AnnouncementPriority::Medium
            )]
        );

        // The recheck can no longer be read: the tab's alert speaks once,
        // and a later count update with the same failure says nothing.
        std::fs::write(&job_file, b"{ not json").unwrap();
        progress("progress", Some(&counts(4)), cx);
        let spoken = draw(cx);
        assert_eq!(spoken.len(), 1, "{spoken:?}");
        assert_eq!(spoken[0].1, AnnouncementPriority::High);
        assert!(
            spoken[0]
                .0
                .starts_with("Couldn't update the speaker recheck. "),
            "{spoken:?}"
        );
        let (_, tab) = named(cx);
        let live: Vec<_> = tab
            .iter()
            .filter(|(_, role, _)| *role != Role::Label)
            .collect();
        assert_eq!(
            live,
            [&(
                "speaker-recheck-error".to_owned(),
                Role::Alert,
                spoken[0].0.clone()
            )]
        );
        progress("progress", Some(&counts(5)), cx);
        assert!(draw(cx).is_empty());

        // Clear the corrupted job record so Activity can verify the queue
        // snapshot before projecting the daemon-sourced failure alert.
        std::fs::remove_file(&job_file).unwrap();

        // The job fails: the Activity's alert speaks once.
        progress("failed", Some("synthetic failure"), cx);
        assert_eq!(
            draw(cx),
            [(
                "Couldn't finish a background job. Something went wrong.".to_owned(),
                AnnouncementPriority::High
            )]
        );
        assert!(draw(cx).is_empty());
    }

    #[gpui::test]
    fn missing_recording_model_failure_points_to_settings(cx: &mut TestAppContext) {
        let fixture = speakers_tab(cx);
        let failed = FailedJob {
            job_id: "synthetic-job".into(),
            kind: Some(broscribe_core::queue::RECORD_FINAL_KIND.into()),
            meeting_id: None,
            failure_attempt: None,
            message: Some("model missing: synthetic-model is not installed".into()),
            source: crate::jobs::JobSource::LocalWorker,
            seq: 0,
            untokened: true,
        };
        fixture.state.read_with(cx, |state, _| {
            assert_eq!(
                failed_job_text(state, &failed),
                "Couldn't finish a background job. A model it needs isn't installed."
            );
            let stale_translation = FailedJob {
                job_id: "synthetic-translate-stale".into(),
                kind: Some(broscribe_core::queue::TRANSLATE_KIND.into()),
                meeting_id: Some(fixture.s.meeting.clone()),
                message: Some({
                    let error = broscribe_core::publication::stale_translation();
                    format!("{error} ({})", error.code())
                }),
                ..failed.clone()
            };
            let stale_text = failed_job_text(state, &stale_translation);
            assert!(
                stale_text.ends_with("The transcript changed. Translate again."),
                "{stale_text}"
            );
            let inference_translation = FailedJob {
                job_id: "synthetic-translate-inference".into(),
                kind: Some(broscribe_core::queue::TRANSLATE_KIND.into()),
                meeting_id: Some(fixture.s.meeting.clone()),
                message: Some("inference error: synthetic returned /private".into()),
                ..failed.clone()
            };
            let inference_text = failed_job_text(state, &inference_translation);
            assert!(
                inference_text.ends_with(crate::generation::AI_UNUSABLE),
                "{inference_text}"
            );
        });
    }

    /// The main window with a synthetic meeting's Speakers tab open, a
    /// fake announcer and no local worker: the speaker recheck tests' setup.
    struct SpeakersTab {
        _dir: tempfile::TempDir,
        lib: Library,
        s: crate::views::person_picker::fixtures::Synthetic,
        /// The active speaker-embedding model.
        model: String,
        state: Entity<AppState>,
        announcer: Arc<broscribe_platform::fakes::FakeAnnouncer>,
        window: gpui::WindowHandle<Root>,
        shell: Entity<MainWindow>,
        meeting: Entity<MeetingView>,
    }

    fn speakers_tab(cx: &mut TestAppContext) -> SpeakersTab {
        use broscribe_platform::fakes::FakeAnnouncer;

        use crate::views::meeting::MeetingTab;
        use crate::views::person_picker::fixtures;

        let dir = tempfile::tempdir().unwrap();
        let library = Library::open(dir.path().join("lib")).unwrap();
        let s = fixtures::seed(&library);
        let lib = library.clone();
        let mut config = Config::default();
        config.setup.completed_steps.push(ASSISTANT_DONE.into());
        let model = config.profile.speaker_embedding.clone();
        let state = cx.new(|cx| {
            AppState::new(
                crate::test_support::app_init(
                    resolve_paths(&FakePaths::new(dir.path())).unwrap(),
                    config,
                    library,
                    dir.path().join("no-such-cli"),
                ),
                cx,
            )
        });
        state.update(cx, |s, cx| s.set_local_jobs_allowed(false, cx));
        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| {
            gpui::init(cx);
            install_announcer(announcer.clone(), cx);
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let shell = Rc::new(std::cell::RefCell::new(None));
        let window = cx.add_window({
            let shell = shell.clone();
            let state = state.clone();
            move |window, cx| {
                let main = cx.new(|cx| MainWindow::new(state, deps, window, cx));
                *shell.borrow_mut() = Some(main.clone());
                Root::new(main, window, cx)
            }
        });
        let shell = shell.borrow().clone().expect("the main window's view");
        state.update(cx, |st, cx| {
            st.navigate(Route::meeting(s.meeting.clone()), cx)
        });
        cx.run_until_parked();
        let meeting = shell.read_with(cx, |this, _| this.meeting_view().unwrap().clone());
        meeting.update(cx, |view, cx| view.set_tab(MeetingTab::Speakers, cx));
        SpeakersTab {
            _dir: dir,
            lib,
            s,
            model,
            state,
            announcer,
            window,
            shell,
            meeting,
        }
    }

    /// Leaves the speaker recheck `job_id` as the queue worker leaves it
    /// after a complete pass: every request processed, no meeting left to
    /// check first, a report of `meetings` for the newest request, and the
    /// job done. Returns the job's file.
    fn finish_recheck(
        lib: &Library,
        job_id: &broscribe_core::queue::JobId,
        meetings: Vec<broscribe_core::learning::AffectedMeeting>,
    ) -> PathBuf {
        use broscribe_core::learning::{LearningReport, ReidentifyInput};
        use broscribe_core::queue::{JOB_JSON, Job, JobState};

        let job_file = lib
            .root()
            .join(broscribe_core::paths::QUEUE_DIR)
            .join(job_id.as_str())
            .join(JOB_JSON);
        let mut job: Job = serde_json::from_slice(&std::fs::read(&job_file).unwrap()).unwrap();
        let mut input = ReidentifyInput::of(&job).unwrap();
        input.processed = input.requested;
        input.source_meetings.clear();
        input.report = Some(LearningReport {
            generation: input.requested,
            newly_named: meetings.iter().map(|m| m.newly_named).sum(),
            meetings,
            ..LearningReport::default()
        });
        job.input = input.to_value().unwrap();
        job.state = JobState::Done;
        std::fs::write(&job_file, serde_json::to_vec(&job).unwrap()).unwrap();
        job_file
    }

    /// Every recheck of a model reuses one job; the generation tells them
    /// apart. This app's request (generation 1) finishes and its end is
    /// said once; then a request made elsewhere (the CLI, simulated by
    /// writing its request and its finished state directly) runs and
    /// finishes as generation 2. Neither the open Speakers tab nor the
    /// review queue opened afterwards shows a live end Status for it or
    /// says anything; both still show its counts as non-live labels.
    #[gpui::test]
    fn a_recheck_requested_elsewhere_is_never_announced_as_this_apps(cx: &mut TestAppContext) {
        use broscribe_core::learning::{self, AffectedMeeting};
        use broscribe_core::{MeetingId, queue::JobState};

        let SpeakersTab {
            _dir,
            lib,
            s,
            model,
            state,
            announcer,
            window,
            shell,
            meeting,
        } = speakers_tab(cx);
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
            announcer.take()
        };
        // The recheck nodes of the Speakers tab and, once opened, of the
        // review queue, as (id, role, text).
        let named = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    let keep = |nodes: Vec<(String, Role, String)>, prefix: &str| {
                        nodes
                            .into_iter()
                            .filter(|(id, _, _)| id.starts_with(prefix))
                            .collect::<Vec<_>>()
                    };
                    let tab = meeting.update(cx, |view, cx| {
                        spoken_log::while_building(|| Render::render(view, window, cx)).1
                    });
                    let review = shell.read(cx).review_view().cloned().map(|review| {
                        review.update(cx, |view, cx| {
                            spoken_log::while_building(|| Render::render(view, window, cx)).1
                        })
                    });
                    (
                        keep(tab, "speaker-recheck"),
                        review.map(|nodes| keep(nodes, "review-recheck")),
                    )
                })
                .unwrap()
        };
        let node = |id: &str, role: Role, text: &str| (id.to_owned(), role, text.to_owned());
        // The library watch saw the queue change.
        let queue_changed = |cx: &mut TestAppContext| {
            state.update(cx, |st, cx| {
                st.library_changed(
                    &crate::watch::Changes {
                        queue: true,
                        ..Default::default()
                    },
                    cx,
                )
            });
            cx.run_until_parked();
        };

        // This app asks (generation 1) and the recheck finishes: the tab
        // says so once.
        let request = lib
            .write(|tx| learning::request(tx, &model, Some(&s.meeting)))
            .unwrap();
        assert_eq!(request.generation, 1);
        state.update(cx, |st, cx| st.recheck_requested(request.clone(), cx));
        cx.run_until_parked();
        draw(cx);
        finish_recheck(&lib, &request.job_id, Vec::new());
        queue_changed(cx);
        assert_eq!(
            draw(cx),
            [(
                crate::i18n::t_in(
                    crate::i18n::Locale::EnUs,
                    crate::i18n::Key::PeopleRecheckFinished
                )
                .to_owned(),
                AnnouncementPriority::Medium
            )]
        );

        // The CLI asks again (generation 2, the same job) and that recheck
        // runs: the tab goes back to checking without a word.
        let elsewhere = lib.write(|tx| learning::request(tx, &model, None)).unwrap();
        assert_eq!(elsewhere.job_id, request.job_id);
        assert_eq!(elsewhere.generation, 2);
        queue_changed(cx);
        assert!(draw(cx).is_empty());

        // It finishes, having named a speaker in another meeting.
        let other = MeetingId::random();
        finish_recheck(
            &lib,
            &request.job_id,
            vec![AffectedMeeting {
                meeting_id: other,
                source: false,
                newly_named: 1,
                replaced: 0,
                demoted: 0,
                suggested: 0,
                cleared: 0,
                changes: Vec::new(),
            }],
        );
        queue_changed(cx);
        let status = state.read_with(cx, |st, _| st.recheck().status.clone().unwrap());
        assert_eq!((status.requested, status.processed), (2, 2));
        assert_eq!(status.state, JobState::Done);
        // Not this app's request: nothing is said, and the tab shows the
        // counts only, as labels.
        assert!(draw(cx).is_empty());
        let (tab, review) = named(cx);
        assert!(review.is_none(), "Review is not open yet");
        assert_eq!(
            tab,
            [
                node(
                    "speaker-recheck-line-0",
                    Role::Label,
                    "This meeting: no other speaker changed."
                ),
                node(
                    "speaker-recheck-line-1",
                    Role::Label,
                    "Other meetings: 1 named automatically."
                ),
            ]
        );

        // Opening Review: no end Status there either and nothing about the
        // recheck is said, only the queue's own loading and waiting-count
        // lines, as on any opening; the counts are shown.
        state.update(cx, |st, cx| st.navigate(Route::Review, cx));
        cx.run_until_parked();
        assert_eq!(
            draw(cx),
            [
                (
                    "Reading the review queue…".to_owned(),
                    AnnouncementPriority::Medium
                ),
                (
                    "3 speakers to review".to_owned(),
                    AnnouncementPriority::Medium
                ),
            ]
        );
        assert_eq!(
            named(cx).1.expect("Review is open"),
            [node(
                "review-recheck-line-0",
                Role::Label,
                "Other meetings: 1 named automatically."
            )]
        );
        assert!(draw(cx).is_empty());
    }

    /// Any other job's Activity announcement is its name and step, live, with its
    /// percentage in a non-live popover label: a moving percentage says
    /// nothing, and the line speaks again only when the step changes.
    #[gpui::test]
    fn a_job_speaks_again_for_a_new_step_not_for_its_percentage(cx: &mut TestAppContext) {
        use broscribe_platform::fakes::FakeAnnouncer;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        state.update(cx, |s, cx| s.set_local_jobs_allowed(false, cx));
        let announcer = Arc::new(FakeAnnouncer::new());
        cx.update(|cx| {
            gpui::init(cx);
            install_announcer(announcer.clone(), cx);
        });
        let deps = SetupDeps {
            mic: Arc::new(FakeMicCapture::new(16_000)),
            system: Arc::new(FakeSystemInfo::default()),
        };
        let shell = Rc::new(std::cell::RefCell::new(None));
        let window = cx.add_window({
            let shell = shell.clone();
            let state = state.clone();
            move |window, cx| {
                let main = cx.new(|cx| MainWindow::new(state, deps, window, cx));
                *shell.borrow_mut() = Some(main.clone());
                Root::new(main, window, cx)
            }
        });
        let shell = shell.borrow().clone().expect("the main window's view");
        authorize_daemon_for_tests_app(&state, cx);
        cx.run_until_parked();
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(window.into(), |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            cx.run_until_parked();
            announcer.take()
        };
        let step = |message: &str, fraction: f64, cx: &mut TestAppContext| {
            state.update(cx, |st, cx| {
                st.daemon_progress(
                    &broscribe_ipc::JobProgress {
                        job_id: "j-synthetic".into(),
                        kind: "enrich".into(),
                        meeting_id: None,
                        phase: "progress".into(),
                        fraction: Some(fraction),
                        failure_attempt: None,
                        message: Some(message.into()),
                    },
                    cx,
                )
            });
            cx.run_until_parked();
            draw(cx)
        };
        let spoken = |text: &str| vec![(text.to_owned(), AnnouncementPriority::Medium)];
        // The library's own status settles first.
        draw(cx);
        assert!(draw(cx).is_empty());

        assert_eq!(
            step("Reading the transcript", 0.1, cx),
            spoken("Generating summary · Reading the transcript")
        );
        for fraction in [0.4, 0.7] {
            assert!(
                step("Reading the transcript", fraction, cx).is_empty(),
                "{fraction} stays quiet"
            );
        }
        state.update(cx, |state, cx| state.navigate(Route::Activity, cx));
        cx.run_until_parked();
        let activity = window
            .update(cx, |_, window, cx| {
                shell.update(cx, |view, cx| {
                    spoken_log::while_building(|| {
                        view.activity.render_announcements_for_test(window, cx);
                        view.activity.render_page_for_test(window, cx);
                    })
                    .1
                })
            })
            .unwrap();
        let activity: Vec<_> = activity
            .into_iter()
            .filter(|(id, _, _)| {
                id == "activity-announcement-j-synthetic" || id == "job-progress-words"
            })
            .collect();
        assert_eq!(
            activity,
            [
                (
                    "activity-announcement-j-synthetic".to_owned(),
                    Role::Status,
                    "Generating summary · Reading the transcript".to_owned()
                ),
                (
                    "job-progress-words".to_owned(),
                    Role::Label,
                    "Reading the transcript".to_owned()
                ),
            ]
        );
        assert_eq!(
            step("Writing the summary", 0.8, cx),
            spoken("Generating summary · Writing the summary")
        );
        assert!(step("Writing the summary", 0.95, cx).is_empty());
        assert!(draw(cx).is_empty());
    }

    /// Every Rust source file that can contain shipping UI, with its path under `src`.
    fn interface_sources() -> &'static [(String, String)] {
        static SOURCES: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
        SOURCES.get_or_init(|| rust_sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src")))
    }

    fn rust_sources(src: &Path) -> Vec<(String, String)> {
        fn collect(dir: &Path, found: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(&path, found);
                } else if path.extension().is_some_and(|extension| extension == "rs") {
                    found.push(path);
                }
            }
        }
        let mut files = Vec::new();
        collect(src, &mut files);
        files.sort();
        files
            .into_iter()
            .filter_map(|path| {
                let name = path
                    .strip_prefix(src)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                if matches!(
                    name.as_str(),
                    "test_support.rs"
                        | "ui/tests/copy_gates.rs"
                        | "ui/transient_editors.rs"
                        | "ui/scroll_regions.rs"
                        | "ui/tab_stop_rules.rs"
                        | "ui/kit/focus_harness.rs"
                        | "ui/kit/focus_probe_tests.rs"
                        | "ui/u56_tests.rs"
                ) {
                    return None;
                }
                Some((name, std::fs::read_to_string(&path).unwrap()))
            })
            .collect()
    }

    #[test]
    fn app_window_removal_uses_the_checked_close_path() {
        let mut removed = 0;
        for (path, source) in interface_sources() {
            let source = strip_comments_and_strings(&shipping_text(source));
            let outside = if path == "ui/windows.rs" {
                let (before, helper) = source.split_once("fn close_window_checked(").unwrap();
                let (helper, after) = helper.split_once("\n}").unwrap();
                removed += helper.matches(".remove_window(").count();
                format!("{before}{after}")
            } else {
                source
            };
            let compact: String = outside.chars().filter(|ch| !ch.is_whitespace()).collect();
            assert!(
                !compact.contains(".remove_window(") && !compact.contains("::remove_window("),
                "{path} bypasses the checked window close path"
            );
        }
        assert_eq!(removed, 1, "the checked path owns window removal");
    }

    #[test]
    fn app_messages_use_the_kit_instead_of_platform_prompts() {
        for (path, source) in interface_sources() {
            let code: String = strip_comments_and_strings(source)
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            let count = code.matches(".prompt(").count() + code.matches("::prompt(").count();
            let interactive_choices = match path.as_str() {
                // Quit can stop the named recording, leave it running, or cancel.
                "ui/kit.rs" => 1,
                // Retranscribing can choose an installed model or cancel.
                "views/meeting/recording_actions.rs" => 1,
                _ => 0,
            };
            assert!(count <= interactive_choices, "use a kit notice in {path}");
        }
    }

    #[test]
    fn action_buttons_use_the_shared_component_and_only_links_use_a_hand_cursor() {
        for (name, source) in interface_sources() {
            let code = strip_comments_and_strings(source);
            for retired in [
                "control_chrome(",
                "action_button(",
                "fn action_button<",
                "generate::control",
            ] {
                assert!(!code.contains(retired), "{retired} in {name}");
            }
            if name != "ui/rich_text.rs" {
                assert!(!code.contains(".cursor_pointer("), "hand cursor in {name}");
            }
        }
    }

    #[test]
    fn choice_labels_do_not_draw_radio_or_checkbox_glyphs() {
        let forbidden = ['\u{2611}', '\u{2610}', '\u{25c9}', '\u{25cb}'];
        for (path, source) in interface_sources() {
            assert!(
                !source
                    .chars()
                    .any(|character| forbidden.contains(&character)),
                "{path}"
            );
        }
    }

    /// Round 14, council (R14C-1, Fable #6): thirteen lists passed 1-based
    /// positions to `aria_position_in_set`; AccessKit counts from 0 and its
    /// Linux and Windows adapters add 1, so the first row was read as "2"
    /// and the last as one past the end, and they read the set's size from
    /// the container, which had none. Every place goes through
    /// `kit::InSet::in_set` (from 0) and every size through the container's
    /// `kit::SetSize::set_size`; a toolkit radio or tab's `set_position`
    /// takes the index as it is.
    #[test]
    fn list_positions_count_from_zero_through_the_kit() {
        for (name, source) in interface_sources() {
            let code: String = strip_comments_and_strings(&shipping_text(source))
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            let raw = code.matches(".aria_position_in_set(").count()
                + code.matches(".aria_size_of_set(").count();
            // The two kit helpers themselves.
            let allowed = if name == "ui/kit.rs" { 3 } else { 0 };
            assert_eq!(
                raw, allowed,
                "{name}: set an item's place with kit::InSet::in_set (from 0) and its \
                 list's size with kit::SetSize::set_size"
            );
            for tail in code.split(".set_position(").skip(1) {
                let args = tail.split(')').next().unwrap_or_default();
                assert!(
                    !args.contains("+1"),
                    "{name}: set_position({args}): AccessKit counts places from 0"
                );
            }
        }
    }

    /// The text from `code`'s first `open` to the `close` that balances it.
    fn balanced(code: &str, open: char, close: char) -> &str {
        let start = code.find(open).expect("an opening delimiter");
        let mut depth = 0usize;
        for (ix, ch) in code[start..].char_indices() {
            if ch == open {
                depth += 1;
            } else if ch == close {
                depth -= 1;
                if depth == 0 {
                    return &code[start..=start + ix];
                }
            }
        }
        &code[start..]
    }

    /// Round 15 (K6): the toolkit's Dialog and AlertDialog take no
    /// accessible name, so a modal was read as "dialog" and nothing more
    /// (run options, the import sheet, the shortcuts). Every dialog the app
    /// opens names itself from its heading, `kit::dialog_heading` (or
    /// `kit::described_dialog_heading`), in the closure that builds it; a
    /// dialog built from content it shares with a popover names itself in
    /// that content, listed here with the function.
    #[test]
    fn every_toolkit_dialog_is_named_by_its_heading() {
        const NAMED_IN_CONTENT: &[(&str, &str)] = &[
            // The run options: a popover in a wide panel, a dialog in a
            // narrow one (r13_run_options_dialog_tab_reveals_every_option
            // walks the dialog, and the harness fails on an unnamed one).
            ("views/generate.rs", "options_content"),
        ];
        for (name, source) in interface_sources() {
            let code = strip_comments_and_strings(&shipping_text(source));
            for method in [".open_dialog(", ".open_alert_dialog("] {
                for (start, _) in code.match_indices(method) {
                    let call = balanced(&code[start + method.len() - 1..], '(', ')');
                    let named = call.contains("dialog_heading(")
                        || NAMED_IN_CONTENT
                            .iter()
                            .any(|(file, function)| *file == name && call.contains(function));
                    assert!(
                        named,
                        "{name}: {method}…) opens a dialog with no accessible name; title it \
                         with kit::dialog_heading"
                    );
                }
            }
        }
    }

    /// Round 15 (K6): the toolkit's dropdown rows had no names, counted
    /// from 1 and sat in an unnamed list with no size. Every dropdown list
    /// draws its rows through `ui::select::option_row`, which names the
    /// row, places it from 0 and names and sizes its list.
    #[test]
    fn every_dropdown_row_is_drawn_by_the_kit() {
        for (name, source) in interface_sources() {
            let code: String = strip_comments_and_strings(&shipping_text(source))
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            for (start, _) in code.match_indices("implSearchableListDelegatefor") {
                let body = balanced(&code[start..], '{', '}');
                assert!(
                    body.contains("fnrender_item(") && body.contains("option_row("),
                    "{name}: a dropdown list draws its rows through ui::select::option_row \
                     (named, placed from 0, in a named list of known size)"
                );
            }
        }
    }

    /// Round 16 (focus part 6): dialogs were 440 to 640 pixels wide (or the
    /// toolkit's 448) at every text size, so at Largest their text had half
    /// the room it has at Standard and wrapped a few words to a line. Every
    /// dialog takes its width in rems, as the design gives it (the toolkit
    /// keeps it inside the window).
    #[test]
    fn every_dialog_takes_its_width_in_rems() {
        for (name, source) in interface_sources() {
            let code: String = strip_comments_and_strings(&shipping_text(source))
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            for method in [".open_dialog(", ".open_alert_dialog("] {
                for (start, _) in code.match_indices(method) {
                    let call = balanced(&code[start + method.len() - 1..], '(', ')');
                    let sized = call.contains(".width(") || call.contains("dialog_width");
                    assert!(
                        sized,
                        "{name}: {method}…) keeps the toolkit's 448 px; give it the design's \
                         width in rems"
                    );
                    for fixed in [".width(px(", ".w(px("] {
                        assert!(
                            !call.contains(fixed),
                            "{name}: {method}…) has a width in pixels; give it in rems"
                        );
                    }
                }
            }
        }
    }

    /// Round 16 (focus part 6): the toolkit's menus were read as "menu"
    /// with no name, with each line between groups a command with no name
    /// and no command's place; the recording panel's More was a menu put
    /// together from buttons. Every menu is the kit's (`kit::OpensMenu`,
    /// `kit::OpensContextMenu`, `kit::RowPopup`), which names it, places
    /// its commands from 0 and makes its lines separators; only the kit
    /// draws a menu's roles. (The harness fails on an unnamed menu or
    /// command, a command with no place and a menu that is not the kit's.)
    #[test]
    fn every_menu_is_the_kits() {
        const TOOLKIT: &[&str] = &[
            "component::menu",
            "PopupMenu",
            "DropdownMenu",
            "ContextMenuExt",
            "DropdownButton",
            ".dropdown_menu(",
            ".dropdown_menu_with_anchor(",
            ".context_menu(",
        ];
        const ROLES: &[&str] = &[
            "Role::Menu)",
            "Role::MenuItem",
            "Role::MenuBar",
            "Role::MenuListPopup",
        ];
        for (name, source) in interface_sources() {
            let code: String = strip_comments_and_strings(&shipping_text(source))
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            for toolkit in TOOLKIT {
                assert!(
                    !code.contains(toolkit),
                    "{name}: {toolkit}: build menus with kit::MenuItems and open them with \
                     kit::OpensMenu, kit::OpensContextMenu or kit::RowPopup"
                );
            }
            if name == "ui/kit/menu.rs" {
                continue;
            }
            for role in ROLES {
                assert!(
                    !code.contains(role),
                    "{name}: {role}: only the kit's menu draws a menu or its commands"
                );
            }
        }
    }

    /// Round 15, council (Fable #1): Meetings revealed its selection on any
    /// focus, and a press on a row focuses the list first: the list jumped
    /// under the pointer and the click opened nothing. A list that shows
    /// its selection when it takes focus does so through
    /// `kit::on_keyboard_focus`, for focus that arrives by keyboard.
    #[test]
    fn selection_reveals_on_focus_wait_for_the_keyboard() {
        const REVEALS: &[&str] = &["scroll_to", "reveal", "show_selection", "show_list_item"];
        for (name, source) in interface_sources() {
            if name == "ui/kit.rs" {
                continue;
            }
            let code = strip_comments_and_strings(&shipping_text(source));
            for (start, _) in code.match_indices(".on_focus(") {
                let call = balanced(&code[start + ".on_focus".len()..], '(', ')');
                assert!(
                    !REVEALS.iter().any(|reveal| call.contains(reveal)),
                    "{name}: a list that shows its selection on focus does it through \
                     kit::on_keyboard_focus (a press focuses the list too)"
                );
            }
        }
    }

    /// Round 15, council (Fable #3): radios side by side stood as close to
    /// the previous option's label as to their own. A radio group laid out
    /// as a row takes `kit::choice_row`, whose gap between options is
    /// clearly wider than a radio's own.
    #[test]
    fn radio_rows_space_their_options_through_the_kit() {
        for (name, source) in interface_sources() {
            let code: String = strip_comments_and_strings(&shipping_text(source))
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            for (start, _) in code.match_indices("ChoiceGroup::new(") {
                let call = balanced(&code[start..], '(', ')');
                let after = &code[start + code[start..].find('(').unwrap_or(0) + call.len()..];
                // Segmented options are boxed side by side, a group apart.
                if after.starts_with(".segmented()") {
                    continue;
                }
                let layout = call.split(".gap(").next().unwrap_or_default();
                assert!(
                    !call.contains(".flex_wrap()") || call.contains("choice_row()"),
                    "{name}: {layout}…: a radio row takes kit::choice_row"
                );
            }
        }
    }

    /// The sidebar is a short list: AccessKit gets its sections' places
    /// from 0 and the list its size.
    #[gpui::test]
    fn sidebar_sections_count_from_zero(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        visual.run_until_parked();
        let tree = visual.update(a11y_tree::draw_and_read);
        let count = SidebarPlace::ALL.len() as u64;
        tree.assert_set("sidebar-sections", count, None);
    }

    #[test]
    fn custom_focus_styles_come_from_the_kit() {
        for (name, source) in interface_sources() {
            let code: String = strip_comments_and_strings(&shipping_text(source))
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            for method in [".focus(", ".focus_visible(", ".focus_within("] {
                for tail in code.split(method).skip(1) {
                    // FocusHandle::focus moves focus. Builder calls style it.
                    let moves_focus = !tail.starts_with('|')
                        && !tail.starts_with("move|")
                        && method == ".focus("
                        && !tail.starts_with("crate::ui::kit::");
                    assert!(
                        moves_focus
                            || tail.starts_with("crate::ui::kit::focus_halo(")
                            || (name == "ui/kit.rs"
                                && ["focus_halo(", "disabled_action_focus("]
                                    .iter()
                                    .any(|helper| tail.starts_with(helper))),
                        "{name}: {method}{}",
                        &tail[..tail.len().min(70)]
                    );
                }
            }
        }
    }

    #[test]
    fn only_region_actions_use_primary_and_destructive_openers_use_outline() {
        for (name, source) in interface_sources() {
            let production: String = strip_comments_and_strings(&shipping_text(source))
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            let expected = match name.as_str() {
                "ui.rs" | "views/settings/update.rs" => 2,
                "views/settings/integrations.rs" => 1,
                // Pause/Resume and Stop share the visor's inverse primary style.
                // Keep recording uses the standard primary in the expanded panel.
                "views/panel/view/render.rs" => 8,
                // One per state: submit, copy, confirm a save, or open a saved result.
                "views/import_sheet/render.rs" => 4,
                // Meeting shortcut help closes with one primary action.
                "menu.rs" => 1,
                // The run-options footer and own-voice chooser each confirm one action.
                // The summary split button and the submit action inside its options.
                "views/generate.rs" => 2,
                "views/people/own_voice.rs" => 1,
                // Setup's footer advance and safe discard action, and its contextual action builder.
                "views/setup/render/chrome.rs" => 2,
                "views/setup/render/mod.rs" => 1,
                // The Settings close guard has a Save action. Transcription
                // and Search have one primary action apiece.
                "views/settings/mod.rs" => 1,
                "views/settings/render.rs" => 2,
                "views/settings/providers.rs" | "views/settings/templates.rs" => 1,
                // A confirmation's affirmative action and an empty state's action.
                "ui/kit.rs" => 2,
                // Export confirms the modal.
                "views/export.rs" => 1,
                // Save in the title editor and Save in the date editor.
                "views/meeting/header.rs" => 2,
                // The selected speaker has one primary decision.
                "views/meeting/speakers.rs" => 1,
                // Start identifying, Accept, focused confirmation and batch Link
                // each lead their own state. Mounted Review tests check the fill.
                "views/review/render.rs"
                | "views/review/render/row.rs"
                | "views/review/focus/render.rs"
                | "views/review/identity/render.rs" => 1,
                // Save is the affirmative action of the due-date editor.
                "views/meeting/overview.rs" => 1,
                // Save in the inline text editor and Split line in the inline split editor.
                "views/meeting/saved_transcript.rs" => 2,
                // Save in the editor and Keep editing in its discard prompt.
                "views/people/editor.rs" => 2,
                // Needs-you recovery (Try again / Review discard) and Unavailable worker retry.
                "views/activity/render.rs" => 2,
                _ => 0,
            };
            // Primary actions go through `kit::primary`, which mutes a
            // disabled one and gives the rest the primary shadow; only that
            // helper calls the component's own `.primary()`.
            let raw = production.matches(".primary()").count();
            assert_eq!(
                raw,
                usize::from(name == "ui/kit.rs"),
                "{name}: raw .primary()"
            );
            let primaries = production.matches("kit::primary(").count()
                + production.matches("self::primary(").count()
                + if name.starts_with("views/review/")
                    || name.starts_with("views/setup/render/")
                    || name == "views/import_sheet/render.rs"
                {
                    production.matches("ActionVariant::Primary").count()
                } else if name == "views/panel/view/render.rs" {
                    production.matches("ActionVariant::VisorPrimary").count()
                        + production.matches("ActionVariant::Primary").count()
                } else {
                    0
                };
            assert_eq!(primaries, expected, "{name}");
            if name != "ui/kit.rs" && name != "views/settings/update.rs" {
                assert!(
                    production
                        .split(".danger()")
                        .skip(1)
                        .all(|tail| tail.starts_with(".outline()")),
                    "{name}"
                );
            }
        }
    }

    /// Blanks `slice` byte for byte (a space per byte, `\n` kept), so
    /// offsets and line numbers of the result match the original.
    fn push_blanked(out: &mut String, slice: &str) {
        for ch in slice.chars() {
            if ch == '\n' {
                out.push('\n');
            } else {
                out.extend(std::iter::repeat_n(' ', ch.len_utf8()));
            }
        }
    }

    fn is_ident_byte(b: u8) -> bool {
        b.is_ascii_alphanumeric() || b == b'_'
    }

    fn raw_string_prefix(bytes: &[u8], i: usize) -> Option<(usize, usize)> {
        if i > 0 && is_ident_byte(bytes[i - 1]) {
            return None;
        }
        let head = match bytes.get(i..) {
            Some([b'b', b'r', ..]) | Some([b'c', b'r', ..]) => 2,
            Some([b'r', ..]) => 1,
            _ => return None,
        };
        let hashes = bytes[i + head..].iter().take_while(|&&b| b == b'#').count();
        (bytes.get(i + head + hashes) == Some(&b'"')).then_some((head + hashes + 1, hashes))
    }

    fn string_prefix(bytes: &[u8], i: usize) -> Option<usize> {
        if bytes[i] == b'"' {
            return Some(1);
        }
        if (i == 0 || !is_ident_byte(bytes[i - 1]))
            && matches!(bytes.get(i..), Some([b'b' | b'c', b'"', ..]))
        {
            return Some(2);
        }
        None
    }

    fn char_literal_len(bytes: &[u8], i: usize) -> Option<usize> {
        let head = if bytes[i] == b'\'' {
            1
        } else if (i == 0 || !is_ident_byte(bytes[i - 1]))
            && matches!(bytes.get(i..), Some([b'b', b'\'', ..]))
        {
            2
        } else {
            return None;
        };
        let rest = &bytes[i + head..];
        if rest.first() == Some(&b'\\') {
            let mut j = 1;
            while j < rest.len() && rest[j] != b'\n' && j <= 16 {
                if rest[j] == b'\'' && !(j == 1) {
                    return Some(head + j + 1);
                }
                if j == 1 && rest[j] == b'\\' && rest.get(j + 1) == Some(&b'\'') {
                    return Some(head + 3);
                }
                j += 1;
            }
            return None;
        }
        let s = std::str::from_utf8(rest).ok()?;
        let ch = s.chars().next()?;
        if ch != '\'' && ch != '\n' && rest.get(ch.len_utf8()) == Some(&b'\'') {
            Some(head + ch.len_utf8() + 1)
        } else {
            None
        }
    }

    /// Replaces comments, strings and char literals with spaces while keeping
    /// every `\n` so line numbers match the original file.
    fn strip_comments_and_strings(source: &str) -> String {
        strip_source(source, false, |_| {})
    }

    /// Replaces comments with spaces; strings and char literals stay.
    fn strip_comments(source: &str) -> String {
        strip_source(source, true, |_| {})
    }

    fn strip_source(
        source: &str,
        keep_literals: bool,
        mut on_string: impl FnMut(std::ops::Range<usize>),
    ) -> String {
        let keep = |out: &mut String, slice: &str| {
            if keep_literals {
                out.push_str(slice);
            } else {
                push_blanked(out, slice);
            }
        };
        let bytes = source.as_bytes();
        let mut out = String::with_capacity(source.len());
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i..].starts_with(b"//") {
                let end = bytes[i..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(bytes.len(), |off| i + off);
                push_blanked(&mut out, &source[i..end]);
                i = end;
            } else if bytes[i..].starts_with(b"/*") {
                let start = i;
                let mut depth = 1usize;
                i += 2;
                while i < bytes.len() && depth > 0 {
                    if bytes[i..].starts_with(b"/*") {
                        depth += 1;
                        i += 2;
                    } else if bytes[i..].starts_with(b"*/") {
                        depth -= 1;
                        i += 2;
                    } else {
                        let ch = source[i..].chars().next().unwrap();
                        i += ch.len_utf8();
                    }
                }
                push_blanked(&mut out, &source[start..i]);
            } else if let Some((prefix, hashes)) = raw_string_prefix(bytes, i) {
                let start = i;
                i += prefix;
                while i < bytes.len() {
                    if bytes[i] == b'"'
                        && bytes.len() >= i + 1 + hashes
                        && bytes[i + 1..i + 1 + hashes].iter().all(|&b| b == b'#')
                    {
                        i += 1 + hashes;
                        break;
                    }
                    let ch = source[i..].chars().next().unwrap();
                    i += ch.len_utf8();
                }
                on_string(start + prefix..i - hashes - 1);
                keep(&mut out, &source[start..i]);
            } else if let Some(prefix) = string_prefix(bytes, i) {
                let start = i;
                i += prefix;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 1;
                        if i < bytes.len() {
                            let ch = source[i..].chars().next().unwrap();
                            i += ch.len_utf8();
                        }
                    } else if bytes[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        let ch = source[i..].chars().next().unwrap();
                        i += ch.len_utf8();
                    }
                }
                on_string(start + prefix..i - 1);
                keep(&mut out, &source[start..i]);
            } else if let Some(len) = char_literal_len(bytes, i) {
                keep(&mut out, &source[i..i + len]);
                i += len;
            } else {
                let ch = source[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        out
    }

    fn cfg_tokens(s: &str) -> Vec<String> {
        let mut tokens = Vec::new();
        let mut chars = s.chars().peekable();
        while let Some(&ch) = chars.peek() {
            if ch.is_ascii_whitespace() {
                chars.next();
            } else if ch.is_ascii_alphanumeric() || ch == '_' {
                let mut ident = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        ident.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(ident);
            } else {
                tokens.push(ch.to_string());
                chars.next();
            }
        }
        tokens
    }

    fn split_cfg_args(tokens: &[String]) -> Vec<&[String]> {
        let mut groups = Vec::new();
        let mut depth = 0usize;
        let mut start = 0usize;
        for (idx, tok) in tokens.iter().enumerate() {
            match tok.as_str() {
                "(" => depth += 1,
                ")" => depth = depth.saturating_sub(1),
                "," if depth == 0 => {
                    groups.push(&tokens[start..idx]);
                    start = idx + 1;
                }
                _ => {}
            }
        }
        if start < tokens.len() {
            groups.push(&tokens[start..]);
        }
        groups
    }

    fn is_cfg_test_predicate(tokens: &[String]) -> bool {
        if tokens == ["test"] {
            return true;
        }
        if tokens.len() >= 4
            && tokens[0] == "all"
            && tokens[1] == "("
            && tokens.last().map(String::as_str) == Some(")")
        {
            return split_cfg_args(&tokens[2..tokens.len() - 1])
                .into_iter()
                .any(is_cfg_test_predicate);
        }
        if tokens.len() >= 4
            && tokens[0] == "any"
            && tokens[1] == "("
            && tokens.last().map(String::as_str) == Some(")")
        {
            let args = split_cfg_args(&tokens[2..tokens.len() - 1]);
            return !args.is_empty() && args.into_iter().all(is_cfg_test_predicate);
        }
        false
    }

    fn is_cfg_test_attr(attr_inner: &str) -> bool {
        let tokens = cfg_tokens(attr_inner);
        tokens.len() >= 4
            && tokens[0] == "cfg"
            && tokens[1] == "("
            && tokens.last().map(String::as_str) == Some(")")
            && is_cfg_test_predicate(&tokens[2..tokens.len() - 1])
    }

    fn parse_outer_attr(bytes: &[u8], hash_pos: usize) -> Option<(usize, &str)> {
        let mut j = hash_pos + 1;
        while j < bytes.len() && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        if bytes.get(j) != Some(&b'[') {
            return None;
        }
        let open = j;
        let mut depth = 1usize;
        j += 1;
        while j < bytes.len() && depth > 0 {
            match bytes[j] {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        if depth != 0 {
            return None;
        }
        let inner = std::str::from_utf8(&bytes[open + 1..j - 1]).ok()?;
        Some((j, inner))
    }

    fn find_attributed_item_end(bytes: &[u8], mut j: usize) -> usize {
        loop {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if bytes.get(j) == Some(&b'#')
                && let Some((after, _)) = parse_outer_attr(bytes, j)
            {
                j = after;
                continue;
            }
            break;
        }
        let mut paren = 0usize;
        let mut bracket = 0usize;
        let mut brace = 0usize;
        // `Iterator<Item = T>` in a signature is not an initializer.
        let mut angle = 0usize;
        let mut saw_brace = false;
        let mut saw_top_eq = false;
        while j < bytes.len() {
            match bytes[j] {
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b'[' => bracket += 1,
                b']' => bracket = bracket.saturating_sub(1),
                b'<' => angle += 1,
                b'>' if j > 0 && bytes[j - 1] != b'-' => angle = angle.saturating_sub(1),
                b'=' if paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                    let prev = j.checked_sub(1).and_then(|k| bytes.get(k).copied());
                    let next = bytes.get(j + 1).copied();
                    if !matches!(prev, Some(b'=' | b'!' | b'<' | b'>'))
                        && !matches!(next, Some(b'=' | b'>'))
                    {
                        saw_top_eq = true;
                    }
                }
                b'{' if paren == 0 && bracket == 0 => {
                    brace += 1;
                    saw_brace = true;
                }
                // The enclosing block ends here, after a test-only field without a `;`.
                b'}' if paren == 0 && bracket == 0 && brace == 0 => return j,
                b'}' if paren == 0 && bracket == 0 => {
                    brace -= 1;
                    if brace == 0 && saw_brace && !saw_top_eq {
                        return j + 1;
                    }
                }
                b';' if paren == 0 && bracket == 0 && brace == 0 => {
                    return j + 1;
                }
                _ => {}
            }
            j += 1;
        }
        bytes.len()
    }

    mod motion_scan {
        use std::collections::HashMap;

        use proc_macro2::{Delimiter, Span, TokenStream, TokenTree};
        use syn::ext::IdentExt as _;
        use syn::parse::ParseStream;
        use syn::punctuated::Punctuated;
        use syn::visit::{self, Visit};
        use syn::visit_mut::{self, VisitMut};
        use syn::{
            Attribute, Block, Expr, FnArg, ForeignItem, GenericParam, Ident, ImplItem, Item, Lit,
            LitBool, Pat, Path, QSelf, Stmt, Token, TraitItem, Type, UseTree, parenthesized, token,
        };

        /// The motion in an app source that ships: animated loaders,
        /// animations, direct frame requests and reduced-motion bypasses, and,
        /// unless `theme` (the file is `ui/theme.rs`), GPUI or its motion set
        /// up outside `ui::theme::init`. Each finding is a line and the needle
        /// found there, once per line.
        ///
        /// The file is parsed with `syn`, and every node whose `#[cfg(…)]` can
        /// only hold when `test` is set is left out: items (a `mod tests`
        /// included, or the whole file under `#![cfg(test)]`), impl, trait and
        /// foreign items, struct and enum fields and variants, generic, fn and
        /// closure parameters, statements, match arms, struct-literal and pattern
        /// fields, arguments and array or tuple elements. A test-only expression
        /// anywhere else is emptied.
        ///
        /// What is left is read as a syntax tree (see `Finder`), never as
        /// spelled:
        /// - Every path (in an expression, call, type, pattern, struct literal,
        ///   bound, macro or attribute name) is read as its names joined by
        ///   `::`. Generic arguments are left out, and a qualified self stands
        ///   for the type it names (`<Spinner>::new` and `<Spinner as T>::new`
        ///   read `Spinner::new`).
        /// - A path whose first name the file imports is also read as the path
        ///   that name stands for, and after each glob the file imports
        ///   (`init` after `use gpui::*` reads `gpui::init`). Imports are
        ///   walked whole, grouped, nested, with `self` and renamed (`use
        ///   gpui::{App, init as start}`), and a type alias counts as one. Each
        ///   imported path is read too, on the line of its last name.
        /// - A method call is read by its name, turbofish left out, and a
        ///   needle that is one name (`Shimmer`, `set_reduce_motion`) by any
        ///   identifier that contains it.
        /// - Tokens `syn` keeps unparsed (macro bodies, attribute arguments) are
        ///   printed back on their source lines with every literal as `0`, and
        ///   the needles are matched on that text. A macro body that parses as
        ///   expressions or statements is also read as code.
        ///
        /// So comments, doc comments and strings never match, and a finding's
        /// line is the line it has in the file.
        ///
        /// Limits:
        /// - A `#[cfg(test)]` inside a macro body (`vec![…]`, `div! { … }`) is
        ///   not stripped, and what it gates is flagged: a false alarm at
        ///   worst, never production code skipped.
        /// - A cfg is test-only when it is false with `test` off whatever the
        ///   other options are (`test`, `all(test, …)`, `any(test, all(test,
        ///   …))`, `not(not(test))`, `any()`); anything less certain is scanned.
        ///   `cfg_attr` is not expanded.
        /// - A file whose `mod` declaration is test-only is still scanned unless
        ///   `interface_sources` leaves it out, as it does `test_support.rs`.
        /// - Names are followed by name, within the file and without scopes:
        ///   an import, alias or glob anywhere in it applies to every path in
        ///   it (a false alarm at worst). `Self`, an import or alias in another
        ///   file (`pub use … Spinner as Wait` there) and a name a macro
        ///   builds are not followed.
        ///
        /// Fails if the file doesn't parse.
        pub(super) fn motion(source: &str, theme: bool) -> syn::Result<Vec<(usize, &'static str)>> {
            let mut file = syn::parse_file(source)?;
            LeaveOutTestOnly.visit_file_mut(&mut file);
            let mut imports = Imports::default();
            imports.visit_file(&file);
            let imported = std::mem::take(&mut imports.paths);
            let mut finder = Finder {
                imports,
                needles: PATHS
                    .into_iter()
                    .chain(if theme { [].iter() } else { THEME_PATHS.iter() }.copied())
                    .collect(),
                found: Vec::new(),
            };
            for (names, line) in &imported {
                finder.path(names, *line);
            }
            finder.visit_file(&file);
            finder.found.sort_unstable();
            finder.found.dedup();
            Ok(finder.found)
        }

        /// Parses a cfg predicate (`test`, `unix`, `feature = "x"`, `true`,
        /// `false`, `all(…)`, `any(…)`, `not(…)`) and says what it is with
        /// `test` off: `Some(false)` when it is false whatever the other
        /// options are, `Some(true)` when it is true whatever they are, `None`
        /// when it depends on them. That is Kleene's three-valued logic, so a
        /// `Some` is never wrong.
        fn holds_without_test(input: ParseStream) -> syn::Result<Option<bool>> {
            if input.peek(LitBool) {
                return Ok(Some(input.parse::<LitBool>()?.value));
            }
            let name = input.call(Ident::parse_any)?;
            if input.peek(Token![=]) {
                input.parse::<Token![=]>()?;
                input.parse::<Lit>()?;
                return Ok(None);
            }
            if !input.peek(token::Paren) {
                return Ok((name == "test").then_some(false));
            }
            let args;
            parenthesized!(args in input);
            let values: Vec<Option<bool>> =
                Punctuated::<_, Token![,]>::parse_terminated_with(&args, holds_without_test)?
                    .into_iter()
                    .collect();
            let every = |value| values.iter().all(|&v| v == Some(value));
            Ok(if name == "all" {
                if values.contains(&Some(false)) {
                    Some(false)
                } else {
                    every(true).then_some(true)
                }
            } else if name == "any" {
                if values.contains(&Some(true)) {
                    Some(true)
                } else {
                    every(false).then_some(false)
                }
            } else if name == "not" && values.len() == 1 {
                values[0].map(|value| !value)
            } else {
                None
            })
        }

        /// Whether `attrs` hold a `#[cfg(…)]` (or `#![cfg(…)]`) that can only
        /// hold when `test` is set. A cfg that doesn't parse may ship.
        fn test_only(attrs: &[Attribute]) -> bool {
            attrs.iter().any(|attr| {
                attr.path().is_ident("cfg")
                    && attr.parse_args_with(holds_without_test).ok() == Some(Some(false))
            })
        }

        /// The attributes of whichever variant `$node` is; none for a
        /// variant `syn` keeps as raw tokens (`Verbatim`), which the
        /// exhaustive enums don't have.
        macro_rules! attrs_of {
            ($node:expr, $kind:ident: $($variant:ident)*) => {
                match $node {
                    $($kind::$variant(node) => &node.attrs[..],)*
                    #[allow(unreachable_patterns)]
                    _ => &[],
                }
            };
        }

        fn item_attrs(item: &Item) -> &[Attribute] {
            attrs_of!(item, Item: Const Enum ExternCrate Fn ForeignMod Impl Macro Mod Static
                Struct Trait TraitAlias Type Union Use)
        }

        fn expr_attrs(expr: &Expr) -> &[Attribute] {
            attrs_of!(expr, Expr: Array Assign Async Await Binary Block Break Call Cast Closure
                Const Continue Field ForLoop Group If Index Infer Let Lit Loop Macro Match
                MethodCall Paren Path Range RawAddr Reference Repeat Return Struct Try TryBlock
                Tuple Unary Unsafe While Yield)
        }

        fn pat_attrs(pat: &Pat) -> &[Attribute] {
            attrs_of!(pat, Pat: Const Ident Lit Macro Or Paren Path Range Reference Rest Slice
                Struct Tuple TupleStruct Type Wild)
        }

        /// Whether an expression is test-only. `syn` puts the attributes of
        /// an expression statement or list element on its leftmost operand
        /// (`#[cfg(test)] a + b` on `a`), so they are looked for down that
        /// side.
        fn test_only_expr(mut expr: &Expr) -> bool {
            loop {
                if test_only(expr_attrs(expr)) {
                    return true;
                }
                expr = match expr {
                    Expr::Assign(e) => &e.left,
                    Expr::Binary(e) => &e.left,
                    Expr::Cast(e) => &e.expr,
                    // `..` parses as a binary operator too: the attribute
                    // of `#[cfg(test)] a..b` sits on the start `a`, not on
                    // the range. (`syn` rejects one before a range with no
                    // start, `#[cfg(test)] ..b`.)
                    Expr::Range(syn::ExprRange {
                        start: Some(start), ..
                    }) => start,
                    _ => return false,
                };
            }
        }

        fn test_only_stmt(stmt: &Stmt) -> bool {
            match stmt {
                Stmt::Local(local) => test_only(&local.attrs),
                Stmt::Item(item) => test_only(item_attrs(item)),
                Stmt::Expr(expr, _) => test_only_expr(expr),
                Stmt::Macro(mac) => test_only(&mac.attrs),
            }
        }

        fn retain<T, P>(list: &mut Punctuated<T, P>, test_only: impl Fn(&T) -> bool) {
            *list = std::mem::take(list)
                .into_pairs()
                .filter(|pair| !test_only(pair.value()))
                .collect();
        }

        /// Removes each test-only node from the list that holds it, then
        /// visits what is left.
        struct LeaveOutTestOnly;

        impl VisitMut for LeaveOutTestOnly {
            fn visit_file_mut(&mut self, file: &mut syn::File) {
                if test_only(&file.attrs) {
                    file.items.clear();
                }
                file.items.retain(|item| !test_only(item_attrs(item)));
                visit_mut::visit_file_mut(self, file);
            }

            fn visit_item_mod_mut(&mut self, module: &mut syn::ItemMod) {
                if let Some((_, items)) = &mut module.content {
                    items.retain(|item| !test_only(item_attrs(item)));
                }
                visit_mut::visit_item_mod_mut(self, module);
            }

            fn visit_item_impl_mut(&mut self, block: &mut syn::ItemImpl) {
                block
                    .items
                    .retain(|item| !test_only(attrs_of!(item, ImplItem: Const Fn Type Macro)));
                visit_mut::visit_item_impl_mut(self, block);
            }

            fn visit_item_trait_mut(&mut self, block: &mut syn::ItemTrait) {
                block
                    .items
                    .retain(|item| !test_only(attrs_of!(item, TraitItem: Const Fn Type Macro)));
                visit_mut::visit_item_trait_mut(self, block);
            }

            fn visit_item_foreign_mod_mut(&mut self, block: &mut syn::ItemForeignMod) {
                block
                    .items
                    .retain(|item| !test_only(attrs_of!(item, ForeignItem: Fn Static Type Macro)));
                visit_mut::visit_item_foreign_mod_mut(self, block);
            }

            fn visit_block_mut(&mut self, block: &mut syn::Block) {
                block.stmts.retain(|stmt| !test_only_stmt(stmt));
                visit_mut::visit_block_mut(self, block);
            }

            fn visit_fields_named_mut(&mut self, fields: &mut syn::FieldsNamed) {
                retain(&mut fields.named, |field| test_only(&field.attrs));
                visit_mut::visit_fields_named_mut(self, fields);
            }

            fn visit_fields_unnamed_mut(&mut self, fields: &mut syn::FieldsUnnamed) {
                retain(&mut fields.unnamed, |field| test_only(&field.attrs));
                visit_mut::visit_fields_unnamed_mut(self, fields);
            }

            fn visit_item_enum_mut(&mut self, item: &mut syn::ItemEnum) {
                retain(&mut item.variants, |variant| test_only(&variant.attrs));
                visit_mut::visit_item_enum_mut(self, item);
            }

            fn visit_generics_mut(&mut self, generics: &mut syn::Generics) {
                retain(&mut generics.params, |param| {
                    test_only(attrs_of!(param, GenericParam: Type Lifetime Const))
                });
                visit_mut::visit_generics_mut(self, generics);
            }

            fn visit_bound_lifetimes_mut(&mut self, bound: &mut syn::BoundLifetimes) {
                retain(&mut bound.lifetimes, |param| {
                    test_only(attrs_of!(param, GenericParam: Type Lifetime Const))
                });
                visit_mut::visit_bound_lifetimes_mut(self, bound);
            }

            fn visit_signature_mut(&mut self, signature: &mut syn::Signature) {
                retain(&mut signature.inputs, |arg| {
                    test_only(attrs_of!(arg, FnArg: Receiver Typed))
                });
                if signature
                    .variadic
                    .as_ref()
                    .is_some_and(|variadic| test_only(&variadic.attrs))
                {
                    signature.variadic = None;
                }
                visit_mut::visit_signature_mut(self, signature);
            }

            fn visit_type_bare_fn_mut(&mut self, ty: &mut syn::TypeBareFn) {
                retain(&mut ty.inputs, |arg| test_only(&arg.attrs));
                if ty
                    .variadic
                    .as_ref()
                    .is_some_and(|variadic| test_only(&variadic.attrs))
                {
                    ty.variadic = None;
                }
                visit_mut::visit_type_bare_fn_mut(self, ty);
            }

            fn visit_expr_closure_mut(&mut self, closure: &mut syn::ExprClosure) {
                retain(&mut closure.inputs, |pat| test_only(pat_attrs(pat)));
                visit_mut::visit_expr_closure_mut(self, closure);
            }

            fn visit_expr_match_mut(&mut self, expr: &mut syn::ExprMatch) {
                expr.arms.retain(|arm| !test_only(&arm.attrs));
                visit_mut::visit_expr_match_mut(self, expr);
            }

            fn visit_expr_struct_mut(&mut self, expr: &mut syn::ExprStruct) {
                retain(&mut expr.fields, |field| test_only(&field.attrs));
                visit_mut::visit_expr_struct_mut(self, expr);
            }

            fn visit_expr_call_mut(&mut self, expr: &mut syn::ExprCall) {
                retain(&mut expr.args, test_only_expr);
                visit_mut::visit_expr_call_mut(self, expr);
            }

            fn visit_expr_method_call_mut(&mut self, expr: &mut syn::ExprMethodCall) {
                retain(&mut expr.args, test_only_expr);
                visit_mut::visit_expr_method_call_mut(self, expr);
            }

            fn visit_expr_array_mut(&mut self, expr: &mut syn::ExprArray) {
                retain(&mut expr.elems, test_only_expr);
                visit_mut::visit_expr_array_mut(self, expr);
            }

            fn visit_expr_tuple_mut(&mut self, expr: &mut syn::ExprTuple) {
                retain(&mut expr.elems, test_only_expr);
                visit_mut::visit_expr_tuple_mut(self, expr);
            }

            fn visit_expr_mut(&mut self, expr: &mut Expr) {
                if test_only(expr_attrs(expr)) {
                    *expr = Expr::Verbatim(TokenStream::new());
                } else {
                    visit_mut::visit_expr_mut(self, expr);
                }
            }

            fn visit_pat_struct_mut(&mut self, pat: &mut syn::PatStruct) {
                retain(&mut pat.fields, |field| test_only(&field.attrs));
                visit_mut::visit_pat_struct_mut(self, pat);
            }

            fn visit_pat_tuple_mut(&mut self, pat: &mut syn::PatTuple) {
                retain(&mut pat.elems, |pat| test_only(pat_attrs(pat)));
                visit_mut::visit_pat_tuple_mut(self, pat);
            }

            fn visit_pat_tuple_struct_mut(&mut self, pat: &mut syn::PatTupleStruct) {
                retain(&mut pat.elems, |pat| test_only(pat_attrs(pat)));
                visit_mut::visit_pat_tuple_struct_mut(self, pat);
            }

            fn visit_pat_slice_mut(&mut self, pat: &mut syn::PatSlice) {
                retain(&mut pat.elems, |pat| test_only(pat_attrs(pat)));
                visit_mut::visit_pat_slice_mut(self, pat);
            }
        }

        /// Loaders, animations and reduced-motion bypasses, matched as text
        /// in a path's names joined by `::`; a needle that is one name is
        /// also matched in every identifier.
        const PATHS: [&str; 5] = [
            "Spinner::new",
            "Skeleton::new",
            "Shimmer",
            "Animation::new",
            "ReducedMotion::Continue",
        ];

        /// GPUI and motion set up, allowed only in `ui/theme.rs`; matched as
        /// `PATHS` are.
        const THEME_PATHS: [&str; 3] = ["gpui::init", "gpui_kit::init", "set_reduce_motion"];

        /// Methods and functions that animate or request frames, called or
        /// named, whatever their arguments, with the needle reported.
        const CALLS: [(&str, &str); 4] = [
            ("with_animation", "with_animation("),
            ("with_animations", "with_animations("),
            ("with_spring", "with_spring("),
            ("request_animation_frame", "request_animation_frame("),
        ];

        /// The needles for `loading`, which shows a loader when it takes an
        /// argument and reads a state when it doesn't (`search.loading()`).
        const LOADING_METHOD: &str = ".loading(";
        const LOADING_FN: &str = "::loading(";

        /// The names of `path`, generic arguments left out. With a qualified
        /// self, the names of its type come first and the trait's are left
        /// out (`<Spinner as T>::new` is `Spinner`, `new`).
        fn path_names(qself: Option<&QSelf>, path: &Path) -> Vec<String> {
            let mut names = Vec::new();
            let mut skip = 0;
            if let Some(qself) = qself {
                let mut ty = &*qself.ty;
                while let Type::Paren(syn::TypeParen { elem, .. })
                | Type::Group(syn::TypeGroup { elem, .. }) = ty
                {
                    ty = elem;
                }
                if let Type::Path(ty) = ty {
                    names = path_names(ty.qself.as_ref(), &ty.path);
                }
                skip = qself.position;
            }
            names.extend(
                path.segments
                    .iter()
                    .skip(skip)
                    .map(|segment| segment.ident.to_string()),
            );
            names
        }

        /// The line of `path`'s last name.
        fn line_of(path: &Path) -> usize {
            path.segments
                .last()
                .map_or(0, |segment| segment.ident.span().start().line)
        }

        /// What the names a file imports stand for, wherever the `use` or
        /// type alias is in it.
        #[derive(Default)]
        struct Imports {
            /// Each name, with the paths (names joined by `::`) it stands for.
            names: HashMap<String, Vec<String>>,
            /// The path before each glob (`gpui` for `use gpui::*`).
            globs: Vec<String>,
            /// Each imported path, with the line of its last name.
            paths: Vec<(Vec<String>, usize)>,
        }

        impl Imports {
            fn add(&mut self, tree: &UseTree, prefix: &mut Vec<String>) {
                match tree {
                    UseTree::Path(tree) => {
                        prefix.push(tree.ident.to_string());
                        self.add(&tree.tree, prefix);
                        prefix.pop();
                    }
                    UseTree::Name(tree) => self.add_name(prefix, &tree.ident, &tree.ident),
                    UseTree::Rename(tree) => self.add_name(prefix, &tree.ident, &tree.rename),
                    UseTree::Glob(_) => self.globs.push(prefix.join("::")),
                    UseTree::Group(group) => {
                        for tree in &group.items {
                            self.add(tree, prefix);
                        }
                    }
                }
            }

            /// `item` imported from `prefix` as `name` (`self` is `prefix`
            /// itself, and `_` names nothing).
            fn add_name(&mut self, prefix: &[String], item: &Ident, name: &Ident) {
                let mut path = prefix.to_vec();
                if item != "self" {
                    path.push(item.to_string());
                }
                let name = if name == "self" {
                    prefix.last().cloned()
                } else {
                    Some(name.to_string())
                };
                if let Some(name) = name.filter(|name| name != "_") {
                    self.names.entry(name).or_default().push(path.join("::"));
                }
                self.paths.push((path, item.span().start().line));
            }

            /// The paths `names` may stand for: as written, through the
            /// import of its first name, and after each glob.
            fn resolve(&self, names: &[String]) -> Vec<String> {
                let path = names.join("::");
                let mut paths = Vec::new();
                if let Some((first, rest)) = names.split_first() {
                    for imported in self.names.get(first).into_iter().flatten() {
                        paths.push(if rest.is_empty() {
                            imported.clone()
                        } else {
                            format!("{imported}::{}", rest.join("::"))
                        });
                    }
                }
                paths.extend(self.globs.iter().map(|glob| format!("{glob}::{path}")));
                paths.push(path);
                paths
            }
        }

        impl<'ast> Visit<'ast> for Imports {
            fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
                self.add(&item.tree, &mut Vec::new());
            }

            fn visit_item_type(&mut self, item: &'ast syn::ItemType) {
                if let Type::Path(ty) = &*item.ty {
                    let path = path_names(ty.qself.as_ref(), &ty.path).join("::");
                    self.names
                        .entry(item.ident.to_string())
                        .or_default()
                        .push(path);
                }
                visit::visit_item_type(self, item);
            }
        }

        /// Finds the needles in what a file ships, on its syntax tree (see
        /// `motion`).
        struct Finder {
            imports: Imports,
            /// `PATHS`, and `THEME_PATHS` outside `ui/theme.rs`.
            needles: Vec<&'static str>,
            found: Vec<(usize, &'static str)>,
        }

        impl Finder {
            /// Matches a path, given as its names, on `line`.
            fn path(&mut self, names: &[String], line: usize) {
                let mut found = Vec::new();
                for path in self.imports.resolve(names) {
                    let needles = self.needles.iter().copied();
                    found.extend(needles.filter(|&needle| path.contains(needle)));
                    let last = path.rsplit("::").next();
                    found.extend(
                        CALLS
                            .into_iter()
                            .filter(|&(name, _)| Some(name) == last)
                            .map(|(_, needle)| needle),
                    );
                }
                self.found
                    .extend(found.into_iter().map(|needle| (line, needle)));
            }

            /// A path with a qualified self (`<Spinner>::new`), which is also
            /// read as written (`visit_path`).
            fn qualified_path(&mut self, qself: Option<&QSelf>, path: &Path) {
                if qself.is_some() {
                    self.path(&path_names(qself, path), line_of(path));
                }
            }

            /// Matches the needles as text on `tokens` printed back (see
            /// `print`), for what `syn` doesn't parse.
            fn text(&mut self, tokens: TokenStream) {
                let Some(first) = tokens.clone().into_iter().next() else {
                    return;
                };
                let first_line = first.span().start().line;
                let mut text = String::new();
                print(tokens, &mut text, &mut first_line.clone());
                let line = |at: usize| first_line + text[..at].matches('\n').count();
                let needles = self.needles.iter().copied();
                for needle in needles.chain(CALLS.map(|(_, needle)| needle)) {
                    for (at, _) in text.match_indices(needle) {
                        self.found.push((line(at), needle));
                    }
                }
                for needle in [LOADING_METHOD, LOADING_FN] {
                    for (at, _) in text.match_indices(needle) {
                        let reads_a_state = text[at + needle.len()..].trim_start().starts_with(')');
                        if !reads_a_state {
                            self.found.push((line(at), needle));
                        }
                    }
                }
            }
        }

        impl<'ast> Visit<'ast> for Finder {
            fn visit_path(&mut self, path: &'ast Path) {
                self.path(&path_names(None, path), line_of(path));
                visit::visit_path(self, path);
            }

            fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
                self.qualified_path(expr.qself.as_ref(), &expr.path);
                visit::visit_expr_path(self, expr);
            }

            fn visit_type_path(&mut self, ty: &'ast syn::TypePath) {
                self.qualified_path(ty.qself.as_ref(), &ty.path);
                visit::visit_type_path(self, ty);
            }

            fn visit_expr_struct(&mut self, expr: &'ast syn::ExprStruct) {
                self.qualified_path(expr.qself.as_ref(), &expr.path);
                visit::visit_expr_struct(self, expr);
            }

            fn visit_pat_struct(&mut self, pat: &'ast syn::PatStruct) {
                self.qualified_path(pat.qself.as_ref(), &pat.path);
                visit::visit_pat_struct(self, pat);
            }

            fn visit_pat_tuple_struct(&mut self, pat: &'ast syn::PatTupleStruct) {
                self.qualified_path(pat.qself.as_ref(), &pat.path);
                visit::visit_pat_tuple_struct(self, pat);
            }

            fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
                let line = call.method.span().start().line;
                for (name, needle) in CALLS {
                    if call.method == name {
                        self.found.push((line, needle));
                    }
                }
                if call.method == "loading" && !call.args.is_empty() {
                    self.found.push((line, LOADING_METHOD));
                }
                visit::visit_expr_method_call(self, call);
            }

            fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
                let mut callee = &*call.func;
                while let Expr::Paren(syn::ExprParen { expr, .. })
                | Expr::Group(syn::ExprGroup { expr, .. }) = callee
                {
                    callee = expr;
                }
                if let Expr::Path(callee) = callee
                    && !call.args.is_empty()
                    && self
                        .imports
                        .resolve(&path_names(callee.qself.as_ref(), &callee.path))
                        .iter()
                        .any(|path| path.ends_with("::loading"))
                {
                    self.found.push((line_of(&callee.path), LOADING_FN));
                }
                visit::visit_expr_call(self, call);
            }

            fn visit_ident(&mut self, ident: &'ast Ident) {
                let name = ident.to_string();
                let line = ident.span().start().line;
                for &needle in &self.needles {
                    if !needle.contains("::") && name.contains(needle) {
                        self.found.push((line, needle));
                    }
                }
            }

            fn visit_macro(&mut self, mac: &'ast syn::Macro) {
                // Its tokens are matched as text (`visit_token_stream`); a
                // body that parses is read as code too.
                if let Ok(exprs) =
                    mac.parse_body_with(Punctuated::<Expr, Token![,]>::parse_terminated)
                {
                    for expr in &exprs {
                        visit::visit_expr(self, expr);
                    }
                } else if let Ok(stmts) = mac.parse_body_with(Block::parse_within) {
                    for stmt in &stmts {
                        visit::visit_stmt(self, stmt);
                    }
                }
                visit::visit_macro(self, mac);
            }

            /// A macro body, attribute arguments, or syntax `syn` keeps as
            /// raw tokens (`Verbatim`).
            fn visit_token_stream(&mut self, tokens: &'ast TokenStream) {
                self.text(tokens.clone());
            }
        }

        /// Prints `tokens` into `out`, each on the line where it starts in
        /// the source (`line` is the line `out` ends on): words are kept
        /// apart by a space, everything else is glued (`Spinner::new(`), and
        /// a literal prints as `0`.
        fn print(tokens: TokenStream, out: &mut String, line: &mut usize) {
            for token in tokens {
                match token {
                    TokenTree::Group(group) => {
                        let (open, close) = match group.delimiter() {
                            Delimiter::Parenthesis => ("(", ")"),
                            Delimiter::Brace => ("{", "}"),
                            Delimiter::Bracket => ("[", "]"),
                            Delimiter::None => ("", ""),
                        };
                        print_at(out, line, group.span_open(), open);
                        print(group.stream(), out, line);
                        print_at(out, line, group.span_close(), close);
                    }
                    TokenTree::Ident(ident) => {
                        print_at(out, line, ident.span(), &ident.to_string())
                    }
                    TokenTree::Punct(punct) => {
                        print_at(
                            out,
                            line,
                            punct.span(),
                            punct.as_char().encode_utf8(&mut [0; 4]),
                        );
                    }
                    TokenTree::Literal(literal) => print_at(out, line, literal.span(), "0"),
                }
            }
        }

        fn print_at(out: &mut String, line: &mut usize, span: Span, text: &str) {
            // Tokens `syn` made up (no source line) stay on the current one.
            while *line < span.start().line {
                out.push('\n');
                *line += 1;
            }
            let word = |c: char| c.is_alphanumeric() || c == '_';
            if out.ends_with(word) && text.starts_with(word) {
                out.push(' ');
            }
            out.push_str(text);
        }
    }

    /// The motion in the source `name` (see `motion_scan::motion`); panics,
    /// naming `name`, if it doesn't parse.
    fn motion_in(name: &str, source: &str, theme: bool) -> Vec<(usize, &'static str)> {
        motion_scan::motion(source, theme).unwrap_or_else(|error| {
            let at = error.span().start();
            panic!("{name}:{}:{}: {error}", at.line, at.column + 1)
        })
    }

    /// The motion found in the fixture `file` once its test-only code is
    /// left out, as in `ui/theme.rs` if `allow_theme_init`.
    fn scan_as(file: &str, allow_theme_init: bool) -> Vec<(usize, &'static str)> {
        motion_in(file, file, allow_theme_init)
    }

    fn scan(file: &str) -> Vec<(usize, &'static str)> {
        scan_as(file, true)
    }

    /// `body` (statements or an expression) inside a function, each line
    /// where it would be alone.
    fn in_fn(body: &str) -> String {
        format!("fn fixture() {{ {body}\n}}")
    }

    /// Redraw budget (§4.2): a wait is a status line with words, never a
    /// loader or an animation, each of which requests frames for as long as
    /// it shows, and every entry point goes through `ui::theme::init`.
    #[test]
    fn no_view_shows_an_animated_loader_or_animates() {
        let sources = interface_sources();
        for scanned in [
            "ui.rs",
            "ui/kit.rs",
            "ui/theme.rs",
            "views/library/mod.rs",
            "daemon.rs",
            "main.rs",
        ] {
            assert!(
                sources.iter().any(|(name, _)| name == scanned),
                "{scanned} was not read"
            );
        }
        let found: Vec<String> = sources
            .iter()
            .flat_map(|(name, source)| {
                motion_in(name, source, name == "ui/theme.rs")
                    .into_iter()
                    .map(move |(line, what)| format!("{name}:{line} uses {what}"))
            })
            .collect();
        assert!(
            found.is_empty(),
            "show a wait as a status line with words and initialise GPUI via ui::theme::init:\n{}",
            found.join("\n")
        );
        // The scan sees what ships: read as any other file, ui/theme.rs
        // sets GPUI and its motion up.
        let (_, theme) = sources
            .iter()
            .find(|(name, _)| name == "ui/theme.rs")
            .unwrap();
        let found = motion_in("ui/theme.rs", theme, false);
        for needle in ["gpui::init", "set_reduce_motion"] {
            assert!(
                found.iter().any(|&(_, what)| what == needle),
                "{needle}: {found:?}"
            );
        }
    }

    /// Paths, method calls and imports are read on the syntax tree, however
    /// they are spelled: generic arguments and turbofish are left out, a
    /// qualified self stands for its type, and a name the file imports
    /// (grouped, glob, `self`, renamed, or a type alias) for its path.
    #[test]
    fn the_motion_scan_reads_paths_calls_and_imports_however_spelled() {
        for (code, what) in [
            ("<Spinner>::new()", "Spinner::new"),
            ("<Spinner as Wait>::new()", "Spinner::new"),
            ("Spinner::<u8>::new()", "Spinner::new"),
            ("<Skeleton<u8>>::new()", "Skeleton::new"),
            (
                "div().with_spring::<f32>(\"opacity\", spring, |this, _| this)",
                "with_spring(",
            ),
            (
                "div().with_animation::<Div>(\"a\", anim, |x, _| x)",
                "with_animation(",
            ),
            ("button.loading::<u8>(true)", ".loading("),
            ("<Progress>::loading(progress, true)", "::loading("),
            (
                "AnimationExt::with_animation(div(), \"a\", anim, |x, _| x)",
                "with_animation(",
            ),
            (
                "let start = Window::request_animation_frame;",
                "request_animation_frame(",
            ),
            ("let wait: <Shimmer as Text>::Out = make();", "Shimmer"),
            // A macro body that parses is read as code too.
            ("let items = vec![<Spinner>::new()];", "Spinner::new"),
        ] {
            assert_eq!(scan(&in_fn(code)), [(1, what)], "{code}");
        }
        // The accessor is spared whatever its turbofish.
        assert!(scan(&in_fn("let busy = search.loading::<u8>();")).is_empty());

        for (file, found) in [
            // The gpui::init that only ui/theme.rs may call, imported in a
            // group, a glob, renamed, or through `self`.
            (
                "use gpui::{App, init};\nfn start(cx: &mut App) {\n    init(cx);\n}\n",
                &[(1, "gpui::init"), (3, "gpui::init")][..],
            ),
            (
                "use gpui::*;\nfn start(cx: &mut App) {\n    init(cx);\n}\n",
                &[(3, "gpui::init")],
            ),
            (
                "use gpui::{App, init as setup};\nfn start(cx: &mut App) {\n    setup(cx);\n}\n",
                &[(1, "gpui::init"), (3, "gpui::init")],
            ),
            (
                "use gpui::{self as ui, App};\nfn start(cx: &mut App) {\n    cx.update(ui::init);\n}\n",
                &[(3, "gpui::init")],
            ),
            (
                "use gpui::base::{self, set_reduce_motion_preference as reduce};\nfn start(cx: &mut App) {\n    reduce(base::ReduceMotionPreference::Allow, cx);\n}\n",
                &[(1, "set_reduce_motion"), (3, "set_reduce_motion")],
            ),
        ] {
            assert_eq!(scan_as(file, false), found, "{file}");
            assert!(scan(file).is_empty(), "{file}");
        }

        for (file, found) in [
            // ReducedMotion::Continue, imported in a group with `self`, in
            // a nested glob, or renamed.
            (
                "use gpui::ReducedMotion::{self, Continue};\nfn view() -> Div {\n    div().reduced_motion(Continue)\n}\n",
                &[
                    (1, "ReducedMotion::Continue"),
                    (3, "ReducedMotion::Continue"),
                ][..],
            ),
            (
                "use gpui::{ReducedMotion::*, div};\nfn view() -> Div {\n    div().reduced_motion(Continue)\n}\n",
                &[(3, "ReducedMotion::Continue")],
            ),
            (
                "use gpui::ReducedMotion as Motion;\nfn view() -> Div {\n    div().reduced_motion(Motion::Continue)\n}\n",
                &[(3, "ReducedMotion::Continue")],
            ),
            // A loader under another name: a renamed import, a type alias.
            (
                "use gpui_component::spinner::Spinner as Wait;\nfn view() {\n    Wait::new();\n}\n",
                &[(3, "Spinner::new")],
            ),
            (
                "type Wait = gpui_component::Skeleton;\nfn view() {\n    let _ = <Wait>::new();\n}\n",
                &[(3, "Skeleton::new")],
            ),
        ] {
            assert_eq!(scan(file), found, "{file}");
        }
    }

    #[test]
    fn the_motion_scan_finds_each_loader_and_spares_the_loading_accessor() {
        for (code, what) in [
            ("Spinner::new().small()", "Spinner::new"),
            ("Skeleton::new().w_full()", "Skeleton::new"),
            ("ShimmerText::new(\"Loading\")", "Shimmer"),
            ("Button::new(\"save\").loading(true)", ".loading("),
            ("Progress::new(\"download\").loading(busy)", ".loading("),
            (
                "Progress::loading(Progress::new(\"job\"), true)",
                "::loading(",
            ),
            (
                "div().with_animation(\"pulse\", animation, |this, _| this)",
                "with_animation(",
            ),
            (
                "div().with_animations([anim], |this, _| this)",
                "with_animations(",
            ),
            (
                "div().with_spring(\"id\", spring, |this, _| this)",
                "with_spring(",
            ),
            ("Animation::new(Duration::from_secs(1))", "Animation::new"),
            (
                "window.request_animation_frame()",
                "request_animation_frame(",
            ),
            (
                "div().reduced_motion(ReducedMotion::Continue)",
                "ReducedMotion::Continue",
            ),
            // The tokens are matched, not their spacing.
            ("Spinner :: new()", "Spinner::new"),
            ("button . loading (true)", ".loading("),
        ] {
            assert_eq!(scan(&in_fn(code)), [(1, what)], "{code}");
        }
        for (code, what) in [
            ("gpui::init(cx);", "gpui::init"),
            ("cx.update(gpui::init);", "gpui::init"),
            (
                "set_reduce_motion_preference(Allow, cx);",
                "set_reduce_motion",
            ),
        ] {
            assert_eq!(scan_as(&in_fn(code), false), [(1, what)], "{code}");
            assert!(scan(&in_fn(code)).is_empty(), "{code}");
        }
        assert_eq!(scan_as("use gpui::init;\n", false), [(1, "gpui::init")]);
        // rustfmt may put the flag on its own line; the line is the call's.
        assert_eq!(
            scan(&in_fn(
                "Progress::new(\"download\")\n    .loading(\n        busy,\n    )"
            )),
            [(2, ".loading(")]
        );
        // The library reads its search's state through an accessor of the
        // same name.
        for code in [
            "summary(count, search.loading(), search.has_more())",
            "count == 0 && search.loading().is_none()",
            "let loading = search.loading(\n);",
        ] {
            assert!(scan(&in_fn(code)).is_empty(), "{code}");
        }
        // Comments, doc comments, string literals and #[cfg(test)] items are
        // skipped while preserving exact line numbers and scanning
        // #[cfg(not(test))].
        let source = "\
fn wait() {}\n\
fn done() {} // Never Shimmer here\n\
const LABEL: &str = \"Never Spinner::new or Shimmer here\";\n\
#[cfg(test)]\n\
mod fixtures {\n\
    fn f() { Spinner::new(); }\n\
}\n\
#[cfg(all(test, unix))]\n\
fn helper() { Skeleton::new(); }\n\
#[cfg(not(test))]\n\
fn real_after_tests() {\n\
    ShimmerText::new();\n\
}\n\
#[cfg(test)]\n\
pub(crate) mod tests {\n\
    fn t() { with_animation(\"a\", anim, |x, _| x); }\n\
}\n\
/// Never Spinner::new here.\n\
/* Nor Skeleton::new() */\n\
fn documented() { let _ = r#\"Spinner::new()\"#; }\n";
        assert_eq!(scan(source), [(12, "Shimmer")]);
    }

    /// A `#[cfg(test)]` field, struct-literal field, argument, match arm or
    /// statement is left out on its own: the production code after it is
    /// still scanned.
    #[test]
    fn the_motion_scan_keeps_the_code_after_a_test_only_field() {
        // As `TranscriptView` in views/panel/view.rs: a test-only counter as
        // the last field, then the production constructor.
        let view = "\
pub(super) struct TranscriptView {\n\
    panel: WeakEntity<RecordingPanel>,\n\
    #[cfg(test)]\n\
    renders: usize,\n\
}\n\
\n\
impl TranscriptView {\n\
    fn new(panel: WeakEntity<RecordingPanel>) -> Self {\n\
        let _wait = Spinner::new();\n\
        Self {\n\
            panel,\n\
            #[cfg(test)]\n\
            renders: 0,\n\
        }\n\
    }\n\
}\n";
        assert_eq!(scan(view), [(9, "Spinner::new")]);

        for (file, found) in [
            // The last field, without a comma.
            (
                "struct View {\n#[cfg(test)]\nrenders: usize\n}\nfn wait() { Spinner::new(); }\n",
                (5, "Spinner::new"),
            ),
            // A test-only argument, then the body.
            (
                "fn f(#[cfg(test)] probe: u8) {\nSpinner::new();\n}\n",
                (2, "Spinner::new"),
            ),
            // A test-only block and binding, then the tail expression.
            (
                "fn render() {\n#[cfg(test)]\n{\nSpinner::new();\n}\n#[cfg(test)]\nlet _probe = Probe { s: Skeleton::new() };\ndiv().with_animation(\"a\", anim, |x, _| x)\n}\n",
                (8, "with_animation("),
            ),
            // A test-only fn returning `impl Iterator<Item = u8>`.
            (
                "#[cfg(test)]\nfn probe() -> impl Iterator<Item = u8> { Skeleton::new() }\nfn wait() { Spinner::new(); }\n",
                (3, "Spinner::new"),
            ),
            // A test-only generic parameter, nested generics included.
            (
                "fn view<#[cfg(test)] T>() { Spinner::new(); }",
                (1, "Spinner::new"),
            ),
            (
                "fn f<#[cfg(test)] const N: usize>() {\nSpinner::new();\n}\n",
                (2, "Spinner::new"),
            ),
            (
                "struct S<A, #[cfg(test)] B> {\nwait: [A; { Spinner::new(); 1 }],\n}\n",
                (2, "Spinner::new"),
            ),
            (
                "fn f<#[cfg(test)] T: Into<Vec<u8>>, U>() {\nSpinner::new();\n}\n",
                (2, "Spinner::new"),
            ),
            // An inline const block.
            (
                "fn view() { #[cfg(test)] const { () } Spinner::new(); }",
                (1, "Spinner::new"),
            ),
            // Arrows, comparisons and shifts in a test-only signature or
            // body.
            (
                "#[cfg(test)]\nfn probe<T: Into<u8>>(n: u8) -> bool { n >= 2 && n << 1 <= 4 && n >> 1 > 0 && { Skeleton::new(); true } }\nfn wait() { Spinner::new(); }\n",
                (3, "Spinner::new"),
            ),
            // A test-only field whose type has generics, with commas and
            // blocks in them, on one line or several.
            (
                "struct View {\n#[cfg(test)]\nprobe: Probe<u8, { Skeleton::new(); 1 }>,\nwait: [u8; { Spinner::new(); 1 }],\n}\n",
                (4, "Spinner::new"),
            ),
            (
                "struct View {\n#[cfg(test)]\nprobe: HashMap<\n    u8,\n    Probe<{ Skeleton::new(); 1 }>,\n>,\nwait: [u8; { Spinner::new(); 1 }],\n}\n",
                (7, "Spinner::new"),
            ),
        ] {
            assert_eq!(scan(file), [found], "{file}");
        }

        for (body, found) in [
            // A struct-literal field, then a production one.
            (
                "View {\n#[cfg(test)]\nrenders: 0,\nlabel: ShimmerText::new(),\n}\n",
                (4, "Shimmer"),
            ),
            // The literal's last field, then production code.
            (
                "let v = View { #[cfg(test)] renders: 0 };\nSkeleton::new();\n",
                (2, "Skeleton::new"),
            ),
            // A test-only match arm, then a production one.
            (
                "match kind {\n#[cfg(test)]\nKind::Probe => Skeleton::new(),\nKind::Wait => Spinner::new(),\n}\n",
                (4, "Spinner::new"),
            ),
            // A comparison in a test-only arm.
            (
                "match n {\n#[cfg(test)]\n0 => a < b,\n_ => Spinner::new(),\n}\n",
                (4, "Spinner::new"),
            ),
        ] {
            assert_eq!(scan(&in_fn(body)), [found], "{body}");
        }
    }

    /// Each kind of node a `#[cfg(test)]` can sit on is left out whole, and
    /// only that node: the test-only `Skeleton::new` is never found, the
    /// production `Spinner::new` after it always is.
    #[test]
    fn the_motion_scan_leaves_out_each_kind_of_test_only_node() {
        for (file, found) in [
            // A where clause on a test-only fn.
            (
                "#[cfg(test)]\nfn probe<T>(value: T) -> u8\nwhere\n    T: Into<u8>,\n{\n    Skeleton::new();\n    value.into()\n}\nfn wait() { Spinner::new(); }\n",
                (9, "Spinner::new"),
            ),
            // Impl and trait items.
            (
                "impl View {\n#[cfg(test)]\nfn probe() { Skeleton::new(); }\nfn wait() { Spinner::new(); }\n}\n",
                (4, "Spinner::new"),
            ),
            (
                "trait Wait {\n#[cfg(test)]\nconst PROBE: u8 = { Skeleton::new(); 1 };\nfn wait() { Spinner::new(); }\n}\n",
                (4, "Spinner::new"),
            ),
            // Enum variants and their fields, tuple fields.
            (
                "enum Kind {\n#[cfg(test)]\nProbe = { Skeleton::new(); 1 },\nWait = { Spinner::new(); 2 },\n}\n",
                (4, "Spinner::new"),
            ),
            (
                "enum Kind {\nWait {\n#[cfg(test)]\nprobe: [u8; { Skeleton::new(); 1 }],\nwait: [u8; { Spinner::new(); 1 }],\n},\n}\n",
                (5, "Spinner::new"),
            ),
            (
                "struct Row(\n#[cfg(test)] [u8; { Skeleton::new(); 1 }],\n[u8; { Spinner::new(); 1 }],\n);\n",
                (3, "Spinner::new"),
            ),
            // A generic parameter with a default, a fn parameter.
            (
                "struct S<\n#[cfg(test)] T = [u8; { Skeleton::new(); 1 }],\nU = [u8; { Spinner::new(); 1 }],\n>(U);\n",
                (3, "Spinner::new"),
            ),
            (
                "fn f(\n#[cfg(test)] probe: [u8; { Skeleton::new(); 1 }],\nwait: [u8; { Spinner::new(); 1 }],\n) {}\n",
                (3, "Spinner::new"),
            ),
            // A module that says it is test-only from inside.
            (
                "mod probe {\n#![cfg(test)]\nfn f() { Skeleton::new(); }\n}\nfn wait() { Spinner::new(); }\n",
                (5, "Spinner::new"),
            ),
        ] {
            assert_eq!(scan(file), [found], "{file}");
        }
        // A file that says it is test-only.
        assert!(scan("#![cfg(test)]\nfn f() { Skeleton::new(); }\n").is_empty());

        for (body, found) in [
            // A test-only closure parameter, whatever its type.
            (
                "let make = |#[cfg(test)] _test: bool| Spinner::new();",
                (1, "Spinner::new"),
            ),
            (
                "let make = |#[cfg(test)] _test: Option<u8>| Spinner::new();",
                (1, "Spinner::new"),
            ),
            (
                "let make = |#[cfg(test)] _probe, wait: u8| Spinner::new();",
                (1, "Spinner::new"),
            ),
            // A test-only match arm with a guard.
            (
                "match n {\n#[cfg(test)]\nx if x < LIMIT => Skeleton::new(),\n_ => Spinner::new(),\n}\n",
                (4, "Spinner::new"),
            ),
            // Statements: an expression whose attribute `syn` puts on its
            // left operand, a macro call, an item.
            (
                "#[cfg(test)]\nprobe = Skeleton::new() + 1;\nSpinner::new();\n",
                (3, "Spinner::new"),
            ),
            (
                "#[cfg(test)]\nprintln!(\"{:?}\", Skeleton::new());\nSpinner::new();\n",
                (3, "Spinner::new"),
            ),
            (
                "#[cfg(test)]\nfn probe() { Skeleton::new(); }\nSpinner::new();\n",
                (3, "Spinner::new"),
            ),
            // Arguments and array and tuple elements.
            (
                "call(\n#[cfg(test)] Skeleton::new(),\nSpinner::new(),\n);\n",
                (3, "Spinner::new"),
            ),
            (
                "view.call(#[cfg(test)] Skeleton::new(), Spinner::new());",
                (1, "Spinner::new"),
            ),
            (
                "let all = [#[cfg(test)] Skeleton::new(), Spinner::new()];",
                (1, "Spinner::new"),
            ),
            (
                "let pair = (#[cfg(test)] Skeleton::new(), Spinner::new());",
                (1, "Spinner::new"),
            ),
        ] {
            assert_eq!(scan(&in_fn(body)), [found], "{body}");
        }
    }

    /// A cfg is test-only when it can't hold with `test` off; anything else
    /// may ship and is scanned.
    #[test]
    fn the_motion_scan_leaves_out_only_cfgs_that_need_test() {
        for (predicate, test_only) in [
            ("test", true),
            ("all(test, unix)", true),
            ("all(unix, any(test, all(test, feature = \"probe\")))", true),
            ("not(not(test))", true),
            ("not(any(not(test), windows))", true),
            ("any()", true),
            ("false", true),
            ("not(test)", false),
            ("any(test, unix)", false),
            ("all(not(test), unix)", false),
            ("feature = \"test\"", false),
            ("all()", false),
            ("unix", false),
        ] {
            let file = format!("#[cfg({predicate})]\nfn f() {{ Spinner::new(); }}\n");
            let expected: &[_] = if test_only {
                &[]
            } else {
                &[(2, "Spinner::new")]
            };
            assert_eq!(scan(&file), expected, "{predicate}");
        }
        // `cfg_attr` is not expanded.
        assert_eq!(
            scan("#[cfg_attr(test, allow(dead_code))]\nfn f() { Spinner::new(); }\n"),
            [(2, "Spinner::new")]
        );
    }

    /// A macro body is a token stream `syn` doesn't parse: it is scanned
    /// whole, test-only attributes included (a false alarm at worst).
    #[test]
    fn the_motion_scan_reads_macro_bodies_whole() {
        for (body, found) in [
            ("let items = vec![Spinner::new()];", (1, "Spinner::new")),
            (
                "let items = vec![\n    label(),\n    Spinner::new(),\n];",
                (3, "Spinner::new"),
            ),
            ("div! { ShimmerText::new(\"Loading\") }", (1, "Shimmer")),
            // The documented limit: a test-only element is flagged.
            (
                "let items = vec![#[cfg(test)] Skeleton::new(), label()];",
                (1, "Skeleton::new"),
            ),
            // Shapes rustfmt leaves alone in a macro body: a comparison glued
            // to its operands before production code, however the field,
            // list or statement ends.
            (
                "fields!(\n#[cfg(test)] flag: a<b, widget: Spinner::new(),\n);\n",
                (2, "Spinner::new"),
            ),
            (
                "fields!(#[cfg(test)] flag: a<b, widget: Spinner::new())",
                (1, "Spinner::new"),
            ),
            (
                "fields! {\n#[cfg(test)] flag: a<b, widget: Spinner::new();\n}\n",
                (2, "Spinner::new"),
            ),
            (
                "fields![#[cfg(test)] flag: a<b, widget: Spinner::new(),]",
                (1, "Spinner::new"),
            ),
            (
                "fields!(#[cfg(test)] flag: a<b, widget: W { s: Spinner::new() })",
                (1, "Spinner::new"),
            ),
            (
                "m!(#[cfg(test)] if a<b { probe(); } Spinner::new();)",
                (1, "Spinner::new"),
            ),
            (
                "fields!(#[cfg(test)] flag: a<b, widget: Spinner::new() > c)",
                (1, "Spinner::new"),
            ),
        ] {
            assert_eq!(scan(&in_fn(body)), [found], "{body}");
        }
        // An item macro, and a test-only one left out whole.
        assert_eq!(
            scan("#[cfg(test)]\nprobes! { Skeleton::new() }\nwaits! { Spinner::new() }\n"),
            [(3, "Spinner::new")]
        );
    }

    /// Byte ranges of `source` taken by items gated under `#[cfg(test)]`
    /// (or `#[cfg(all(test, ...))]`).
    fn test_item_ranges(source: &str) -> Vec<std::ops::Range<usize>> {
        let clean = strip_comments_and_strings(source);
        let bytes = clean.as_bytes();
        let mut ranges = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'#'
                && let Some((after_attr, inner)) = parse_outer_attr(bytes, i)
                && is_cfg_test_attr(inner)
            {
                let end = find_attributed_item_end(bytes, after_attr);
                ranges.push(i..end);
                i = end;
                continue;
            }
            i += 1;
        }
        ranges
    }

    fn unnamed_text_children(source: &str, kit: bool) -> Vec<usize> {
        let text = shipping_text(source);
        let code = strip_comments_and_strings(&text);
        code.match_indices(".child")
            .filter_map(|(offset, prefix)| {
                let args = text[offset + prefix.len()..]
                    .trim_start()
                    .strip_prefix('(')?
                    .trim_start();
                let literal = if let Some(format_args) = args.strip_prefix("format!") {
                    format_args.trim_start().strip_prefix('(')?.trim_start()
                } else {
                    args
                }
                .strip_prefix('"')?;
                let starts_with_capital = literal.starts_with(char::is_uppercase);
                let mascot = kit && literal.starts_with("Bro_\"");
                (starts_with_capital && !mascot)
                    .then(|| text[..offset].bytes().filter(|&byte| byte == b'\n').count() + 1)
            })
            .collect()
    }

    #[test]
    fn visible_sentence_children_use_named_text_nodes() {
        let errors: Vec<_> = interface_sources()
            .iter()
            .filter(|(name, _)| {
                name == "ui.rs" || name == "ui/kit.rs" || name.starts_with("views/")
            })
            .flat_map(|(name, source)| {
                unnamed_text_children(source, name == "ui/kit.rs")
                    .into_iter()
                    .map(move |line| format!("{name}:{line}"))
            })
            .collect();
        assert!(errors.is_empty(), "use named text nodes at: {errors:?}");
    }

    #[test]
    fn the_named_text_check_reads_multiline_children_and_format_calls() {
        let source = r#"div().child("A label")
            .child(
                format!("From {}", supplier),
            )
            .child(" · ")
            .child("Bro_");"#;
        assert_eq!(unnamed_text_children(source, false), [1, 2, 6]);
        assert_eq!(unnamed_text_children(source, true), [1, 2]);
    }

    /// Byte ranges of `source` taken by `tracing::…!(…)` calls: the log may
    /// carry an error's code (WRT-04), visible text may not.
    fn log_call_ranges(source: &str) -> Vec<std::ops::Range<usize>> {
        let clean = strip_comments_and_strings(source);
        let bytes = clean.as_bytes();
        let mut ranges = Vec::new();
        for (at, _) in clean.match_indices("tracing::") {
            let Some(open) = bytes[at..].iter().position(|&b| b == b'(').map(|o| at + o) else {
                continue;
            };
            let mut depth = 0usize;
            let mut end = bytes.len();
            for (j, &b) in bytes.iter().enumerate().skip(open) {
                match b {
                    b'(' => depth += 1,
                    b')' => {
                        depth -= 1;
                        if depth == 0 {
                            end = j + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            ranges.push(at..end);
        }
        ranges
    }

    /// `source` as it ships, with its words: comments, `#[cfg(test)]` items
    /// and log calls blanked, string literals kept, offsets and lines as in
    /// the original.
    fn shipping_text(source: &str) -> String {
        let mut text = strip_comments(source);
        for range in test_item_ranges(source)
            .into_iter()
            .chain(log_call_ranges(source))
        {
            let mut blank = String::with_capacity(range.len());
            push_blanked(&mut blank, &text[range.clone()]);
            text.replace_range(range, &blank);
        }
        text
    }

    #[test]
    fn views_use_the_shared_type_scale() {
        let mut findings = Vec::new();
        for (path, source) in interface_sources() {
            if path == "ui/type_scale.rs" {
                continue;
            }
            let shipping = shipping_text(source);
            let mut code: String = shipping.chars().filter(|ch| !ch.is_whitespace()).collect();
            if path == "ui/kit.rs" {
                // The fixed-size mouth glyphs are part of the mascot artwork.
                code = code.replacen(".text_size(px(9.)).line_height(px(10.))", "", 2);
            }
            for method in [
                ".text_xs(",
                ".text_sm(",
                ".text_base(",
                ".text_lg(",
                ".text_xl(",
                ".text_2xl(",
                ".text_3xl(",
                ".text_4xl(",
                ".text_size(",
                ".line_height(px(",
            ] {
                if code.contains(method) {
                    findings.push(format!("{path}: {method}"));
                }
            }
        }
        assert!(
            findings.is_empty(),
            "Use a shared TextRole for visible text:\n{}",
            findings.join("\n")
        );
    }

    fn shipping_literals(source: &str) -> Vec<(usize, String)> {
        let shipping = shipping_text(source);
        let mut literals = Vec::new();
        // Preserve the original line number before normalising multiline copy.
        strip_source(&shipping, true, |range| {
            let line = shipping[..range.start]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            let words = shipping[range].replace("\\\n", " ");
            literals.push((line, words.split_whitespace().collect::<Vec<_>>().join(" ")));
        });
        literals
    }

    fn copy_sources() -> &'static [(String, String)] {
        static SOURCES: std::sync::OnceLock<Vec<(String, String)>> = std::sync::OnceLock::new();
        SOURCES.get_or_init(|| {
            let mut sources = interface_sources().to_vec();
            let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
            for entry in std::fs::read_dir(crates).unwrap() {
                let entry = entry.unwrap();
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == "broscribed" || name.starts_with("broscribe-platform-") {
                    sources.extend(
                        rust_sources(&entry.path().join("src"))
                            .into_iter()
                            .filter(|(path, _)| !path.ends_with("/tests.rs"))
                            .map(|(path, source)| (format!("{name}/{path}"), source)),
                    );
                }
            }
            sources
        })
    }

    type ShippingLiteralsEntry = (String, Vec<(usize, String)>);

    fn copy_shipping_literals() -> &'static [ShippingLiteralsEntry] {
        static LITERALS: std::sync::OnceLock<Vec<ShippingLiteralsEntry>> =
            std::sync::OnceLock::new();
        LITERALS.get_or_init(|| {
            copy_sources()
                .iter()
                .map(|(path, source)| (path.clone(), shipping_literals(source)))
                .collect()
        })
    }

    fn retired_words(words: &str) -> Option<&'static str> {
        let lower = words.to_ascii_lowercase();
        let bytes = lower.as_bytes();
        [
            "recording agent",
            "recording helper",
            "the helper",
            "the agent",
            "background recorder",
            "recording panel",
            "side panel",
            "untitled recording",
            "e-mail",
            "e-mails",
            "ai agents",
            "agent cli",
            "vendor",
            "saving: final transcript",
            "processing a recording",
            "provisional transcript",
            "preview transcript",
            "provisional result",
            "provisional results",
            "helper returned",
            "background processing",
            "voiceprint",
            "voiceprints",
            "enrollment",
            "enrolment",
            "embedding",
            "embeddings",
            "cluster",
            "clusters",
            "passage recording",
            "recognised automatically",
            "recognized automatically",
            "status icon",
            "add terms",
            "one term per line",
            "broscribe agent",
        ]
        .into_iter()
        .find(|phrase| {
            lower.match_indices(phrase).any(|(start, _)| {
                let end = start + phrase.len();
                (start == 0 || !is_ident_byte(bytes[start - 1]))
                    && bytes.get(end).is_none_or(|&b| !is_ident_byte(b))
                    && &words[start..end] != super::terms::AGENT_NAME
            })
        })
    }

    fn glossary_protocol_literal(path: &str, words: &str) -> bool {
        // Match the CLI's earlier terminology on input only. Display text
        // comes from the current glossary in the locale catalogues.
        if (path == "views/settings/providers.rs" && words == "vendor")
            || (path == "views/activity/model.rs"
                && matches!(
                    words,
                    "embedding the speaker's turns"
                        | "embedding the named transcript lines"
                        | "embedding split speakers"
                ))
            || (path == "views/activity/receipts.rs" && words == "Finished processing a recording.")
            || (path == "views/activity/cleanup.rs"
                && matches!(
                    words,
                    "needs readable voiceprints to plan a speaker recheck"
                        | "need readable voiceprints to plan a speaker recheck"
                ))
            || (path == "views/settings/uninstall.rs"
                && words
                    == "The helper folder {path} is missing. Applying this plan clears the obsolete reference.")
        {
            return true;
        }
        // Existing disk names, session purposes, setting IDs and CLI flags.
        (matches!(
            path,
            "views/settings/mod.rs"
                | "views/settings/render.rs"
                | "views/setup/mod.rs"
                | "views/people/mod.rs"
                | "broscribed/sample.rs"
        ) && matches!(
            words,
            "enrollment" | "--delete-enrollment" | "--keep-as-enrollment"
        )) || (matches!(path, "views/settings/mod.rs" | "views/settings/render.rs")
            && (words.starts_with("enrollment-") || words.starts_with("settings-enrollment-"))
            && words
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'-'))
    }

    #[test]
    fn copy_uses_glossary() {
        let findings: Vec<_> = copy_shipping_literals()
            .iter()
            .flat_map(|(path, literals)| {
                literals.iter().filter_map(move |(line, words)| {
                    if glossary_protocol_literal(path, words) {
                        return None;
                    }
                    retired_words(words).map(|retired| format!("{path}:{line}: {retired}: {words}"))
                })
            })
            .collect();
        assert!(
            findings.is_empty(),
            "Use the words in docs/design.md §4.4:\n{}",
            findings.join("\n")
        );
    }

    #[test]
    fn glossary_reads_literals_and_spares_identifiers_tests_and_tracing() {
        let source = r#"
            let recording_panel = r"An old Recording panel";
            tracing::warn!("the agent");
            #[cfg(test)] mod tests { const LABEL: &str = "AI agents"; }
            let current = "BroScribe Agent";
            let code = "recording_panel";
            let email = "email";
            let wrong_case = "BroScribe agent";
        "#;
        let findings: Vec<_> = shipping_literals(source)
            .into_iter()
            .filter_map(|(line, words)| retired_words(&words).map(|word| (line, word)))
            .collect();
        assert_eq!(findings, [(2, "recording panel"), (8, "broscribe agent")]);
    }

    #[test]
    fn visible_units_use_the_shared_formatters() {
        let mut findings = Vec::new();
        for (path, literals) in copy_shipping_literals() {
            if path == "ui/format.rs" {
                continue;
            }
            for (line, words) in literals {
                if words.contains("}%")
                    || words.contains("} %")
                    || words.contains("(s)")
                    || words.contains(" MiB")
                    || words.contains(" GiB")
                    || words.contains("%H:%M")
                        && !matches!(
                            path.as_str(),
                            "views/import_sheet.rs" | "broscribe-platform-macos/decoder.rs"
                        )
                {
                    findings.push(format!("{path}:{line}: {words}"));
                }
            }
        }
        assert!(
            findings.is_empty(),
            "Use ui::format for visible units:\n{}",
            findings.join("\n")
        );
    }

    #[test]
    fn no_debug_format_in_views() {
        let mut findings = Vec::new();
        for (path, source) in interface_sources() {
            for (line, words) in shipping_literals(source) {
                // These are element IDs. Their names are stable for snapshots.
                if matches!(
                    (path.as_str(), words.as_str()),
                    ("ui.rs", "a live {role:?} node needs a non-empty element id")
                        | ("views/import_sheet/render.rs", "import-error-{field:?}")
                        | ("views/panel/view/render.rs", "status-{:?}-{}-{}")
                ) {
                    continue;
                }
                let debug = words
                    .split('{')
                    .skip(1)
                    .filter_map(|field| field.split_once('}'))
                    .any(|(field, _)| {
                        field
                            .split_once(':')
                            .is_some_and(|(_, spec)| spec.ends_with('?'))
                    });
                let internal = [
                    "{generation}",
                    "{selection_generation}",
                    "{account_id}",
                    "{tenant_id}",
                    "{object_id}",
                    "{route_id}",
                ]
                .into_iter()
                .any(|field| words.contains(field) && words.contains(' '));
                if debug || internal {
                    findings.push(format!("{path}:{line}: {words}"));
                }
            }
        }
        assert!(
            findings.is_empty(),
            "Give visible states and identifiers plain names:\n{}",
            findings.join("\n")
        );
    }

    #[test]
    fn agent_bundle_declares_the_os_facing_name() {
        let script = include_str!("../../../scripts/bundle-macos.sh");
        let helper = script
            .split_once("<string>org.broscribe.Agent</string>")
            .expect("macOS agent bundle metadata")
            .1;
        let plist = helper.split_once("</plist>").unwrap().0;
        assert!(plist.contains("<key>CFBundleDisplayName</key><string>BroScribe Agent</string>"));
    }

    #[test]
    fn reading_captions_and_tabular_figures_are_wired_into_their_views() {
        let compact = |source: &str| {
            shipping_text(source)
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect::<String>()
        };
        // These are the production element builders, including the inline role
        // on table cells and the tabular wrappers around changing positions.
        for (source, patterns) in [
            (
                include_str!("views/meeting/overview.rs"),
                &[
                    ".text_role(TextRole::Reading).child(text)",
                    ".id((\"action-text\",ix)).spoken(Role::Label,spoken).text_role(TextRole::Reading)",
                    ".link().small().map(tabular)",
                ][..],
            ),
            (
                include_str!("views/generate.rs"),
                &[
                    ".id(\"enrichment-credit\").aria_label(spoken).role(Role::Label).text_role(TextRole::Caption)",
                ][..],
            ),
            (
                include_str!("views/meeting/saved_transcript.rs"),
                &[
                    "tabular(div()).id((\"line-time\",ix)).font_family(mono).text_role(TextRole::Mono)",
                    ".text_role(TextRole::Reading).when(current_hit||library_match.is_some()",
                ][..],
            ),
            (
                include_str!("views/setup/render/voice.rs"),
                &[
                    "kit::inset_box(\"passage\",cx).role(Role::Article).aria_label(aria).max_w(gpui::rems(36.)).text_role(TextRole::Reading)",
                ][..],
            ),
            (
                include_str!("views/meeting/templates.rs"),
                &[
                    ".id((rcx.id(\"p\"),j)).spoken(Role::Label,text.spoken_in(i18n::locale(cx))).text_role(TextRole::Reading)",
                ][..],
            ),
            (
                include_str!("views/panel/view/render.rs"),
                &[
                    ".py(SPACE_1).text_role(TextRole::Reading)",
                    ".font_family(cx.theme().mono_font_family.clone()).text_role(TextRole::Mono)",
                    "text_line(\"visor-context\",Role::Label,context).text_role(TextRole::Caption)",
                    "timer_line(\"visor-elapsed\",i18n::t_in(locale,Key::FeedbackGenerationElapsed),crate::ui::format::spoken_position_in(locale,elapsed)",
                ][..],
            ),
            (
                include_str!("views/library/render.rs"),
                &[".text_role(TextRole::Caption)", "tabular(div())"][..],
            ),
            (
                include_str!("views/people/sections.rs"),
                &["kit::meeting_row_content("][..],
            ),
            (
                include_str!("views/people/render.rs"),
                &[".text_role(TextRole::Caption)"][..],
            ),
            (
                include_str!("views/settings/mod.rs"),
                &["text_line(id,Role::Label,text).text_role(TextRole::Caption)"][..],
            ),
            (
                include_str!("ui/kit.rs"),
                &[
                    ".text_role(TextRole::Caption).text_color(words)",
                    "ifmono{TextRole::Mono}else{TextRole::Body}",
                ][..],
            ),
            (
                include_str!("views/activity/render.rs"),
                &[
                    ".text_role(TextRole::Caption)",
                    "tabular(text_line(\"job-progress-words\"",
                ][..],
            ),
        ] {
            let code = compact(source);
            for pattern in patterns {
                assert!(
                    code.contains(pattern),
                    "typography wiring missing: {pattern}"
                );
            }
        }
    }

    #[test]
    fn text_containers_follow_rem_height_and_use_bundled_inter_weights() {
        let mut findings = Vec::new();
        for (path, source) in interface_sources() {
            let shipping = strip_comments_and_strings(&shipping_text(source));
            let mut code: String = shipping.chars().filter(|ch| !ch.is_whitespace()).collect();
            if path == "ui/kit.rs" {
                // The decorative visor face and meter segments pack art, not text.
                code = code
                    .replacen(".h(px(10.))", "", 2)
                    .replacen(".h(px(13.))", "", 1)
                    .replacen(".h(px(3.))", "", 1)
                    .replacen(".h(px(8.))", "", 1)
                    .replacen(".h(px(6.))", "", 1)
                    .replacen(".h(px(36.))", "", 1);
            }
            for pattern in [
                ".h(px(",
                ".min_h(px(",
                ".max_h(px(",
                "FontWeight::BOLD",
                "FontWeight::EXTRA_BOLD",
                "FontWeight::BLACK",
            ] {
                if code.contains(pattern) {
                    findings.push(format!("{path}: {pattern}"));
                }
            }
        }
        assert!(
            findings.is_empty(),
            "Scale text containers in rems and use bundled weights:\n{}",
            findings.join("\n")
        );
    }

    /// The names an error goes by in the views.
    const ERROR_NAMES: [&str; 6] = ["e", "err", "error", "why", "reason", "cause"];

    /// An error turned into text whole: `<name>.to_string()`, in a format
    /// string or passed to a helper (`failure_text(…, &e.to_string(), …)`).
    const ERROR_TO_STRING: [&str; 6] = [
        "e.to_string()",
        "err.to_string()",
        "error.to_string()",
        "why.to_string()",
        "reason.to_string()",
        "cause.to_string()",
    ];

    /// The format macros whose arguments the scan reads.
    const FORMAT_MACROS: [&str; 4] = ["format!(", "format_args!(", "write!(", "writeln!("];

    /// A line ending in this comment (or the line after one holding only
    /// it) is a reviewed use that is not a raw error: an element id, or
    /// Debug text another unit words ([SYS-63](U20)).
    const RAW_TEXT_ALLOWED: &str = "raw-text-allowed:";

    /// Raw errors put into text:
    /// - an error interpolated whole (`{e}`, `{error}`, `{e:?}` …) or its
    ///   message read directly (`e.message`);
    /// - an error turned into a string (`e.to_string()`), wherever it goes;
    /// - an error as the argument of a format macro (`format!(\"{}\", e)`);
    /// - Debug text of anything (`{:?}`, `{:#?}`, `{x:?}`), an error's named
    ///   capture included (`{cause:?}`, `{why:#?}`, `{error:?}`).
    fn raw_errors_in(text: &str) -> Vec<(usize, &'static str)> {
        let bytes = text.as_bytes();
        let line = |at: usize| text[..at].matches('\n').count() + 1;
        let whole = |at: usize, len: usize| {
            (at == 0 || !is_ident_byte(bytes[at - 1]))
                && bytes.get(at + len).is_none_or(|&b| !is_ident_byte(b))
        };
        let mut found = Vec::new();
        let interpolations = ["{e}", "{e:", "{err}", "{err:", "{error}", "{error:"];
        for needle in interpolations {
            for (at, _) in text.match_indices(needle) {
                found.push((line(at), needle));
            }
        }
        for needle in ["e.message", "err.message", "error.message"] {
            for (at, _) in text.match_indices(needle) {
                if whole(at, needle.len()) {
                    found.push((line(at), needle));
                }
            }
        }
        for needle in ERROR_TO_STRING {
            for (at, _) in text.match_indices(needle) {
                if at == 0 || !is_ident_byte(bytes[at - 1]) {
                    found.push((line(at), needle));
                }
            }
        }
        for (at, _) in text.match_indices("?}") {
            if let Some(open) = text[..at].rfind('{') {
                let spec = &text[open + 1..at];
                let (name, format) = spec.split_once(':').unwrap_or((spec, ""));
                let debug = matches!(format, "" | "#")
                    && spec.contains(':')
                    && name.bytes().all(is_ident_byte);
                // `{e:?}`, `{err:?}` and `{error:?}` are found above already;
                // any other named capture (`{cause:?}`, `{why:?}`) here.
                let found_above = interpolations.contains(&format!("{{{name}:").as_str());
                if debug && !found_above {
                    found.push((line(open), "{:?}"));
                }
            }
        }
        for macro_name in FORMAT_MACROS {
            for (at, _) in text.match_indices(macro_name) {
                if at > 0 && is_ident_byte(bytes[at - 1]) {
                    continue;
                }
                let open = at + macro_name.len() - 1;
                for argument in macro_arguments(text, open).into_iter().skip(1) {
                    let argument = argument
                        .rsplit_once('=')
                        .map_or(argument, |(_, value)| value);
                    let argument = argument.trim().trim_start_matches(['&', '*']).trim();
                    if ERROR_NAMES.contains(&argument) {
                        found.push((line(at), "an error as a format argument"));
                    }
                }
            }
        }
        found.sort_unstable();
        found.dedup();
        found
    }

    /// The top-level arguments of the macro call whose `(` is at `open`:
    /// commas inside brackets and string literals don't split.
    fn macro_arguments(text: &str, open: usize) -> Vec<&str> {
        let bytes = text.as_bytes();
        let mut arguments = Vec::new();
        let (mut depth, mut start, mut i) = (0usize, open + 1, open);
        let mut in_string = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_string {
                match b {
                    b'\\' => i += 1,
                    b'"' => in_string = false,
                    _ => {}
                }
            } else {
                match b {
                    b'"' => in_string = true,
                    b'(' | b'[' | b'{' => depth += 1,
                    b')' | b']' | b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            arguments.push(&text[start..i]);
                            return arguments;
                        }
                    }
                    b',' if depth == 1 => {
                        arguments.push(&text[start..i]);
                        start = i + 1;
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        arguments
    }

    /// [`raw_errors_in`] of `source` as it ships, but the lines marked
    /// [`RAW_TEXT_ALLOWED`] (on the line, or alone on the line above).
    fn raw_errors(source: &str) -> Vec<(usize, &'static str)> {
        let lines: Vec<&str> = source.lines().collect();
        let allowed = |line: usize| {
            let marked = |n: usize| {
                n >= 1
                    && lines
                        .get(n - 1)
                        .is_some_and(|text| text.contains(RAW_TEXT_ALLOWED))
            };
            marked(line) || (marked(line - 1) && lines[line - 2].trim_start().starts_with("//"))
        };
        raw_errors_in(&shipping_text(source))
            .into_iter()
            .filter(|&(line, _)| !allowed(line))
            .collect()
    }

    /// WRT-04, WRT-08: views put no raw error into visible text. A failure
    /// reads "Couldn't <do X>. <Cause>. <Next step>." with its cause from
    /// `CliError::user_text` (or `jobs::core_user_text`); the code stays in
    /// the log, Copy details and Diagnostics.
    #[test]
    fn views_show_no_raw_error_or_code() {
        let sources = interface_sources();
        let views: Vec<_> = sources
            .iter()
            .filter(|(name, _)| name.starts_with("views/") || name == "state.rs")
            .collect();
        for scanned in [
            "views/setup/mod.rs",
            "views/meeting/mod.rs",
            "views/panel/mod.rs",
            "state.rs",
        ] {
            assert!(
                views.iter().any(|(name, _)| name == scanned),
                "{scanned} was not read"
            );
        }
        let found: Vec<String> = views
            .iter()
            .flat_map(|(name, source)| {
                raw_errors(source)
                    .into_iter()
                    .map(move |(line, what)| format!("{name}:{line} shows {what}"))
            })
            .collect();
        assert!(
            found.is_empty(),
            "show failures as \"Couldn't <do X>. <Cause>. <Next step>.\" with the cause from \
             CliError::user_text (jobs::failure_text):\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn the_raw_error_scan_finds_interpolations_and_spares_logs_and_tests() {
        for (code, what) in [
            ("format!(\"Cannot read people: {e}\")", "{e}"),
            ("format!(\"Search failed: {error}\")", "{error}"),
            ("format!(\"x {e:?}\")", "{e:"),
            ("Some(e.message.clone())", "e.message"),
            ("Err(error) => Failed(error.message)", "error.message"),
            // Positional and named arguments.
            (
                "format!(\"Failed: {}\", e)",
                "an error as a format argument",
            ),
            ("format!(\"{}\", e)", "an error as a format argument"),
            (
                "row.child(format!(\"Couldn't {}: {}\", what, &why))",
                "an error as a format argument",
            ),
            (
                "format!(\"x {cause}\", cause = reason)",
                "an error as a format argument",
            ),
            ("write!(f, \"{}\", err)", "an error as a format argument"),
            // An error turned into a string, wherever it goes.
            ("tell(card, error.to_string(), true)", "error.to_string()"),
            (
                "failure_text(\"Couldn't save.\", &e.to_string(), \"\")",
                "e.to_string()",
            ),
            (".map_err(|e| e.to_string())", "e.to_string()"),
            ("sentence(&why.to_string())", "why.to_string()"),
            // Debug text of anything.
            ("format!(\"Status: {:?}\", status)", "{:?}"),
            ("format!(\"{:#?}\", value)", "{:?}"),
            ("format!(\"Stop reading {selected:?}\")", "{:?}"),
            // An error's named Debug capture, whatever its name.
            ("format!(\"Couldn't read it: {cause:?}\")", "{:?}"),
            ("format!(\"Couldn't read it: {why:#?}\")", "{:?}"),
            ("format!(\"Couldn't read it: {reason:?}\")", "{:?}"),
            ("format!(\"Couldn't read it: {error:?}\")", "{error:"),
            ("format!(\"Couldn't read it: {err:#?}\")", "{err:"),
        ] {
            assert_eq!(raw_errors_in(&shipping_text(code)), [(1, what)], "{code}");
        }
        // Debug of an error is found once, as before.
        assert_eq!(
            raw_errors_in(&shipping_text("format!(\"Group catalog: {:?}\", error)")),
            [(1, "an error as a format argument"), (1, "{:?}")]
        );
        // A reviewed use is marked on its line or alone on the line above.
        for code in [
            "SharedString::from(format!(\"x-{kind:?}\")) // raw-text-allowed: an element id",
            "// raw-text-allowed: SYS-63 (U20) words it.\nformat!(\"Google \u{b7} {:?}\", s)",
        ] {
            assert!(raw_errors(code).is_empty(), "{code}");
        }
        // A marker covers its own line and the next one only.
        assert_eq!(
            raw_errors("// raw-text-allowed: x\nfine()\nformat!(\"{:?}\", s)"),
            [(3, "{:?}")]
        );
        assert_eq!(
            raw_errors("let a = 1; // raw-text-allowed: x\nformat!(\"{:?}\", s)"),
            [(2, "{:?}")]
        );
        for code in [
            "failure_text(\"Couldn't load people.\", &e.user_text(), \"\")",
            "problem.message.clone()",
            "self.message = None",
            "notice.message",
            "e.messages()",
            "tracing::warn!(\"reading: {e}\")",
            "tracing::warn!(\n    error = %e,\n    \"reading {} ({})\",\n    a,\n    b\n)",
            "tracing::warn!(\"x {:?}\", error.to_string())",
            "// format!(\"{e}\")",
            "format!(\"{} of {}\", count, total)",
            "format!(\"{name} isn't {}\", reasons.len())",
            "code.to_string()",
            "self.error_text.to_string()",
            "format!(\"{{literal}}\")",
            "if let Some(x) = y.ok()? {}",
        ] {
            assert!(raw_errors_in(&shipping_text(code)).is_empty(), "{code}");
        }
        let source = "\
fn shown() -> String { failure_text(\"Couldn\u{2019}t\", &cause, \"\") }\n\
#[cfg(test)]\n\
mod tests {\n\
    fn t() { assert_eq!(format!(\"{e}\"), x); }\n\
}\n\
#[cfg(test)]\n\
fn few() -> impl Iterator<Item = u8> { once(1) }\n\
struct S {\n\
    #[cfg(test)]\n\
    fake: u8,\n\
}\n\
fn late() -> String { format!(\"{error}\") }\n";
        assert_eq!(raw_errors_in(&shipping_text(source)), [(12, "{error}")]);
    }

    #[gpui::test]
    fn main_window_relabels_shell_and_command_notice_live_without_resetting_route(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let meeting = split_meeting(&state, "Synthetic lunar planning", cx);
        let (main, visual) = split_shell(&state, cx);
        visual.simulate_resize(size(px(1440.), px(900.)));
        let host = visual.update(|_, cx| main.read(cx).host);

        assert!(visual.update(|_, cx| {
            MainWindow::show_command_notice_keys(
                main.clone().into(),
                Key::NoticeFinalMeetingTitle,
                crate::notify::FinalMeetingUnavailableReason::Missing.key(),
                cx,
            )
        }));
        visual.run_until_parked();

        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("nav-today")).1, "Today");
            assert_eq!(tree.read(tree.find("nav-meetings")).1, "Meetings");
            assert_eq!(tree.read(tree.find("nav-settings")).1, "Settings");
            assert_eq!(tree.read(tree.find("toolbar-title")).1, "Meetings");
            let notice = tree.read(tree.find("command-notice")).1;
            assert!(
                notice.contains("Couldn't open the transcript.")
                    && notice.contains("The meeting is missing or unavailable in this library."),
                "unexpected command notice: {notice}"
            );
            window.draw(cx).clear(cx);
            assert!(
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| node.placeholder() == Some(TOOLBAR_SEARCH_LABEL))
            );
        });
        assert_eq!(
            visual.window_title(),
            Some(windows::title_for(host, "Meetings"))
        );

        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        visual.run_until_parked();

        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("nav-today")).1, "Aujourd’hui");
            assert_eq!(tree.read(tree.find("nav-meetings")).1, "Réunions");
            assert_eq!(tree.read(tree.find("nav-settings")).1, "Réglages");
            assert_eq!(tree.read(tree.find("toolbar-title")).1, "Réunions");
            assert_eq!(tree.read(tree.find("dismiss-command-notice")).1, "Ignorer");
            let notice = tree.read(tree.find("command-notice")).1;
            assert!(
                notice.contains("Impossible d’ouvrir la transcription.")
                    && notice.contains(
                        "La réunion est introuvable ou indisponible dans cette bibliothèque."
                    ),
                "unexpected French command notice: {notice}"
            );
            window.draw(cx).clear(cx);
            assert!(
                gpui::base::test_support::snapshots(window)
                    .into_iter()
                    .any(|node| {
                        node.placeholder() == Some("Chercher un mot, un nom ou un tag")
                    })
            );
        });
        assert_eq!(
            visual.window_title(),
            Some(windows::title_for(host, "Réunions"))
        );

        state.update(visual, |state, cx| {
            state.navigate(Route::meeting(meeting.clone()), cx)
        });
        visual.run_until_parked();
        let before = visual.update(|_, cx| main.read(cx).meeting_view().unwrap().clone());

        visual.update(|_, cx| i18n::apply_locale(Locale::PtBr, cx));
        visual.run_until_parked();

        assert_eq!(
            state.read_with(visual, |state, _| state.route().clone()),
            Route::meeting(meeting)
        );
        assert_eq!(
            visual.update(|_, cx| main.read(cx).meeting_view().unwrap().clone()),
            before
        );
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.read(tree.find("nav-today")).1, "Hoje");
            assert_eq!(tree.read(tree.find("nav-meetings")).1, "Reuniões");
            assert_eq!(tree.read(tree.find("nav-settings")).1, "Configurações");
        });
    }

    #[gpui::test]
    fn macos_five_state_chrome_clears_traffic_lights_and_drags(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        main.update(visual, |main, cx| {
            main.host = HostPlatform::MacOs;
            cx.notify();
        });
        let window_handle = visual.update(|window, _| window.window_handle());
        let none = gpui::Modifiers::none();

        let assert_drag_moves = |visual: &mut gpui::VisualTestContext, bounds: Bounds<Pixels>| {
            let before = visual.window_requests(window_handle).moves;
            let start = gpui::point(bounds.center().x, bounds.center().y);
            let next = gpui::point(start.x + px(8.), start.y);
            visual.simulate_mouse_move(start, None, none);
            visual.simulate_click(start, none);
            assert_eq!(visual.window_requests(window_handle).moves, before);
            visual.simulate_mouse_down(start, gpui::MouseButton::Left, none);
            assert_eq!(visual.window_requests(window_handle).moves, before);
            visual.simulate_mouse_move(next, gpui::MouseButton::Left, none);
            assert_eq!(visual.window_requests(window_handle).moves, before + 1);
            visual.simulate_mouse_move(start, gpui::MouseButton::Left, none);
            visual.simulate_mouse_up(start, gpui::MouseButton::Left, none);
            assert_eq!(visual.window_requests(window_handle).moves, before + 1);
            visual.simulate_mouse_down(start, gpui::MouseButton::Left, none);
            visual.simulate_mouse_up(start, gpui::MouseButton::Left, none);
            // Exercise double-click path without triggering a move.
            visual.simulate_event(gpui::MouseDownEvent {
                position: start,
                modifiers: none,
                button: gpui::MouseButton::Left,
                click_count: 2,
                first_mouse: false,
            });
            visual.simulate_event(gpui::MouseUpEvent {
                position: start,
                modifiers: none,
                button: gpui::MouseButton::Left,
                click_count: 2,
            });
            visual.run_until_parked();
            assert_eq!(visual.window_requests(window_handle).moves, before + 1);
        };

        for reading in [
            ReadingSize::Small,
            ReadingSize::Standard,
            ReadingSize::Largest,
        ] {
            let saved = save_reading_size(&data, reading);
            state.update(visual, |state, cx| state.set_config(saved, cx));
            visual.update(|window, cx| {
                apply_reading_size(reading, cx);
                window.set_rem_size(cx.theme().font_size);
                window.refresh();
            });
            visual.run_until_parked();

            let (wide, rail_size) = if reading == ReadingSize::Largest {
                (size(px(2200.), px(900.)), size(px(1440.), px(900.)))
            } else {
                (size(px(1200.), px(760.)), size(px(840.), px(760.)))
            };

            // 1. Full docked sidebar: sidebar owns the drag strip; inset card stays inside gutter.
            visual.simulate_resize(wide);
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            visual.update(|window, cx| {
                main.update(cx, |main, cx| main.focus_on_open(window, cx));
            });
            visual.run_until_parked();
            let drag = visual
                .debug_bounds("sidebar-drag-strip")
                .expect("docked macOS sidebar has drag strip");
            assert!(
                drag.size.height >= px(48.),
                "{reading:?} drag strip must clear macOS traffic lights: {drag:?}"
            );
            assert!(visual.debug_bounds("macos-top-titlebar").is_none());
            let gutter = visual.debug_bounds("main-card-gutter").unwrap();
            let card = visual.debug_bounds("main-inset-card").unwrap();
            assert!(
                card.left() >= gutter.left()
                    && card.top() > gutter.top()
                    && card.right() < gutter.right()
                    && card.bottom() < gutter.bottom(),
                "{reading:?}: card {card:?} must sit inside gutter {gutter:?}"
            );
            assert_drag_moves(visual, drag);

            // 2. Rail sidebar: sidebar owns the drag strip; rail clears macOS traffic lights (>= 88px).
            visual.simulate_resize(rail_size);
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            let sidebar = visual.debug_bounds("main-sidebar").unwrap();
            assert!(sidebar.size.width >= px(88.), "{reading:?}: {sidebar:?}");
            let rail_drag = visual
                .debug_bounds("sidebar-drag-strip")
                .expect("rail macOS sidebar has drag strip");
            assert!(rail_drag.size.height >= px(48.));
            assert!(visual.debug_bounds("macos-top-titlebar").is_none());
            assert_drag_moves(visual, rail_drag);

            // 3. Narrow Full overlay: sidebar keeps its drag strip; no top TitleBar.
            visual.dispatch_action(crate::menu::ToggleSidebar);
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            assert!(visual.debug_bounds("sidebar-overlay").is_some());
            assert!(visual.debug_bounds("macos-top-titlebar").is_none());
            let overlay_drag = visual.debug_bounds("sidebar-drag-strip").unwrap();
            assert!(overlay_drag.size.height >= px(48.));
            visual.simulate_keystrokes("escape");
            visual.run_until_parked();

            // 4. Hidden wide sidebar: top TitleBar clears traffic lights; toggle-sidebar in toolbar.
            visual.simulate_resize(wide);
            visual.run_until_parked();
            visual.dispatch_action(crate::menu::ToggleSidebar);
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            let hidden_top_bar = visual.debug_bounds("macos-top-titlebar").unwrap();
            assert!(hidden_top_bar.size.height >= px(40.));
            assert!(visual.debug_bounds("sidebar-drag-strip").is_none());
            assert_drag_moves(visual, hidden_top_bar);
            visual.update(|window, cx| {
                let shell = main.read(cx);
                assert!(shell.toolbar_focus.contains_focused(window, cx));
                assert!(shell.sidebar_toggle_focus.is_focused(window));
            });
            visual.dispatch_action(crate::menu::ToggleSidebar);
            visual.run_until_parked();

            // 5. Identify route: top TitleBar clears traffic lights; no nav-activity.
            state.update(visual, |state, cx| {
                state.navigate(Route::Identify { meeting: None }, cx);
            });
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            let id_top_bar = visual.debug_bounds("macos-top-titlebar").unwrap();
            assert!(id_top_bar.size.height >= px(40.));
            assert!(visual.debug_bounds("identify-toolbar").is_some());
            visual.update(|window, cx| {
                let tree = a11y_tree::draw_and_read(window, cx);
                assert!(tree.all("nav-activity").is_empty());
            });
            state.update(visual, |state, cx| state.navigate(Route::Today, cx));
            visual.run_until_parked();

            // 6. Fullscreen: both top TitleBar and docked drag strip hide.
            visual.update(|window, _| window.toggle_fullscreen());
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            assert!(visual.debug_bounds("sidebar-drag-strip").is_none());
            assert!(visual.debug_bounds("macos-top-titlebar").is_none());
            visual.update(|window, _| window.toggle_fullscreen());
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
            assert!(visual.debug_bounds("macos-top-titlebar").is_none());
            let restored_drag = visual
                .debug_bounds("sidebar-drag-strip")
                .expect("restored macOS sidebar has drag strip after exiting fullscreen");
            assert!(restored_drag.size.height >= px(48.));
            assert_drag_moves(visual, restored_drag);
        }
    }

    #[gpui::test]
    fn k40_progress_and_capture_ticks_do_not_repaint_main_window(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let lib_dir = state.read_with(cx, |state, _| state.library().root().to_path_buf());
        let daemon = cx.update(|cx| {
            crate::daemon::DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(data)),
                cx,
            )
        });
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(760.)));
        visual.run_until_parked();

        // Start a running job first so its count (1 running) is already settled.
        authorize_daemon_for_tests(&state, visual);
        state.update(visual, |state, cx| {
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: "k40-job-1".into(),
                    kind: "enrich".into(),
                    phase: "progress".into(),
                    meeting_id: None,
                    fraction: Some(0.1),
                    failure_attempt: None,
                    message: None,
                },
                cx,
            );
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);

        let main_notifies = Arc::new(AtomicUsize::new(0));
        let activity_notifies = Arc::new(AtomicUsize::new(0));
        let slot_notifies = Arc::new(AtomicUsize::new(0));
        let _watches = visual.update(|_, cx| {
            let m = main_notifies.clone();
            let a = activity_notifies.clone();
            let s = slot_notifies.clone();
            let activity = main.read(cx).sidebar_activity.clone();
            let slot = main.read(cx).sidebar_record_slot.clone();
            vec![
                cx.observe(&main, move |_, _| {
                    m.fetch_add(1, Ordering::SeqCst);
                }),
                cx.observe(&activity, move |_, _| {
                    a.fetch_add(1, Ordering::SeqCst);
                }),
                cx.observe(&slot, move |_, _| {
                    s.fetch_add(1, Ordering::SeqCst);
                }),
            ]
        });

        // Progress churn on an existing job leaves ActivityCounts unchanged:
        // neither MainWindow nor SidebarActivity repaints.
        for fraction in [0.25, 0.5, 0.8] {
            state.update(visual, |state, cx| {
                state.daemon_progress(
                    &broscribe_ipc::JobProgress {
                        job_id: "k40-job-1".into(),
                        kind: "enrich".into(),
                        phase: "progress".into(),
                        meeting_id: None,
                        fraction: Some(fraction),
                        failure_attempt: None,
                        message: None,
                    },
                    cx,
                );
            });
            visual.run_until_parked();
        }
        assert_eq!(main_notifies.load(Ordering::SeqCst), 0);
        assert_eq!(activity_notifies.load(Ordering::SeqCst), 0);

        // Adding a second job changes ActivityCounts: SidebarActivity updates,
        // while MainWindow still does not repaint.
        state.update(visual, |state, cx| {
            state.daemon_progress(
                &broscribe_ipc::JobProgress {
                    job_id: "k40-job-2".into(),
                    kind: "refresh-vectors".into(),
                    phase: "started".into(),
                    meeting_id: None,
                    fraction: None,
                    failure_attempt: None,
                    message: None,
                },
                cx,
            );
        });
        visual.run_until_parked();
        assert!(activity_notifies.load(Ordering::SeqCst) >= 1);
        assert_eq!(main_notifies.load(Ordering::SeqCst), 0);

        // Active capture state transitions MainWindow once; subsequent elapsed
        // tick updates repaint SidebarRecordSlot only, never MainWindow.
        let make_daemon_state = |elapsed_s: f64| -> broscribe_ipc::DaemonState {
            let mut health = broscribe_ipc::CaptureHealth::starting();
            health.disk = None;
            serde_json::from_value(serde_json::json!({
                "pid": 123,
                "version": "synthetic",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": lib_dir.canonicalize().unwrap(),
                "recording": {
                    "session_id": "s-k40",
                    "status": "recording",
                    "elapsed_s": elapsed_s,
                    "started_at": "2026-11-23T00:00:00Z",
                    "health": health,
                },
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" }
            }))
            .unwrap()
        };
        daemon.update(visual, |d, cx| {
            d.received(
                broscribe_ipc::Event::State(Box::new(make_daemon_state(10.))),
                cx,
            );
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        main_notifies.store(0, Ordering::SeqCst);
        slot_notifies.store(0, Ordering::SeqCst);

        for elapsed in [11., 12., 13.] {
            daemon.update(visual, |d, cx| {
                d.received(
                    broscribe_ipc::Event::State(Box::new(make_daemon_state(elapsed))),
                    cx,
                );
            });
            visual
                .executor()
                .advance_clock(std::time::Duration::from_secs(1));
            visual.run_until_parked();
        }
        assert_eq!(main_notifies.load(Ordering::SeqCst), 0);
        assert!(slot_notifies.load(Ordering::SeqCst) >= 1);
    }

    #[gpui::test]
    fn sidebar_mode_decouples_from_pane_layout_and_keeps_single_focus_handles(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        split_meeting(&state, "Synthetic orbital sync", cx);
        split_meeting(&state, "Synthetic launch review", cx);
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let config = Config::update(&data, |config| {
            config.setup.defer_assistant = true;
            config.setup.completed_steps =
                vec!["languages".into(), "models".into(), "permissions".into()];
            Ok(())
        })
        .unwrap()
        .0;
        state.update(cx, |state, cx| {
            state.set_config(config, cx);
            state.refresh_meetings_count(cx);
        });
        cx.run_until_parked();

        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.update(|window, cx| {
            main.update(cx, |main, cx| main.focus_on_open(window, cx));
        });
        visual.run_until_parked();

        // 63.0 rem (1008px at 16px rem): PaneLayout::Wide (>= 62.5 rem), but SidebarMode::Rail (< 65.0 rem).
        visual.simulate_resize(size(px(1008.), px(760.)));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        visual.update(|_, cx| {
            let shell = main.read(cx);
            assert_eq!(shell.pane_layout, PaneLayout::Wide);
            assert_eq!(
                shell.resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Rail, false)
            );
        });

        // 65.0 rem (1040px): SidebarMode::Full docked alongside PaneLayout::Wide.
        visual.simulate_resize(size(px(1040.), px(760.)));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert_eq!(shell.pane_layout, PaneLayout::Wide);
            assert_eq!(
                shell.resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Full, false)
            );
            let tree = a11y_tree::draw_and_read(window, cx);
            let sections = tree.find("sidebar-sections");
            let items: Vec<_> = tree
                .subtree(sections)
                .into_iter()
                .filter(|&index| tree.nodes[index].role == "ListItem")
                .collect();
            assert_eq!(items.len(), 9);
            assert_eq!(
                items
                    .iter()
                    .map(|&index| tree.nodes[index].position_in_set)
                    .collect::<Vec<_>>(),
                (0..9).map(Some).collect::<Vec<_>>()
            );
            assert_eq!(
                tree.read(tree.find("nav-meetings")),
                ("ListItem", "Meetings, 2")
            );
            let setup = tree.find("finish-setup");
            let settings = tree.find("nav-settings");
            assert_eq!(tree.nodes[setup].role, "Button");
            assert_eq!(tree.nodes[settings].role, "Button");
            assert_ne!(tree.parent(setup), Some(sections));
            assert_ne!(tree.parent(settings), Some(sections));
        });
        assert!(visual.debug_bounds("nav-meetings-count").is_some());

        // Narrow overlay keeps single focus handles (no duplicate sidebar elements mounted).
        visual.simulate_resize(size(px(1008.), px(760.)));
        visual.run_until_parked();
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("sidebar-overlay").is_some());
        visual.update(|window, cx| {
            assert_eq!(
                main.read(cx).resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Full, true)
            );
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("nav-today").len(), 1);
            assert_eq!(tree.all("toggle-sidebar").len(), 1);
            assert_eq!(tree.all("finish-setup").len(), 1);
            assert_eq!(tree.all("nav-settings").len(), 1);
        });
    }

    #[gpui::test]
    fn sidebar_arrow_keys_reach_action_items_in_full_and_overlay_modes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        let root_handle =
            visual.update(|window, _| window.window_handle().downcast::<Root>().unwrap());
        visual.update(|window, cx| {
            cx.on_action(move |_: &crate::menu::ShowActionItems, cx| {
                main_window_command(root_handle, crate::menu::AppCommand::ActionItems, cx);
            });
            main.update(cx, |main, cx| main.focus_on_open(window, cx));
        });
        visual.simulate_resize(size(px(1200.), px(760.)));
        visual.run_until_parked();

        // Docked Full: ArrowDown walks all 9 destinations while keeping sidebar focus.
        state.update(visual, |state, cx| state.navigate(Route::Today, cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            main.read(cx).sidebar_rows[0].clone().focus(window, cx);
        });
        visual.run_until_parked();
        for (index, place) in SidebarPlace::ALL.iter().enumerate() {
            if index > 0 {
                visual.simulate_keystrokes("down");
                visual.run_until_parked();
            }
            visual.update(|window, cx| {
                let shell = main.read(cx);
                assert_eq!(state.read(cx).route(), &place.route(), "{place:?}");
                assert_eq!(shell.sidebar_cursor, index, "{place:?}");
                assert!(shell.sidebar_rows[index].is_focused(window), "{place:?}");
                if *place == SidebarPlace::Actions {
                    assert!(!shell.content_focus.is_focused(window));
                }
            });
        }
        // ArrowUp returns to Today and ⌘4 focuses content on Actions.
        for _ in 1..SidebarPlace::ALL.len() {
            visual.simulate_keystrokes("up");
            visual.run_until_parked();
        }
        visual.update(|window, cx| {
            assert_eq!(state.read(cx).route(), &Route::Today);
            assert!(main.read(cx).sidebar_rows[0].is_focused(window));
        });

        visual.dispatch_action(crate::menu::ShowActionItems);
        visual.run_until_parked();
        visual.update(|window, cx| window.simulate_next_frame(cx));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert_eq!(state.read(cx).route(), &Route::Actions);
            assert_eq!(shell.sidebar_cursor, SidebarPlace::Actions as usize);
            assert!(shell.content_focus.is_focused(window));
        });

        // Narrow overlay: Home -> ArrowDown keeps the overlay open across all 9 items.
        visual.simulate_resize(size(px(900.), px(760.)));
        visual.run_until_parked();
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        visual.update(|window, cx| window.simulate_next_frame(cx));
        visual.run_until_parked();
        visual.simulate_keystrokes("home");
        visual.run_until_parked();
        for (index, place) in SidebarPlace::ALL.iter().enumerate() {
            if index > 0 {
                visual.simulate_keystrokes("down");
                visual.run_until_parked();
            }
            visual.update(|window, cx| {
                let shell = main.read(cx);
                assert_eq!(
                    shell.resolved_sidebar_mode(),
                    (crate::ui::sidebar::SidebarMode::Full, true)
                );
                assert_eq!(state.read(cx).route(), &place.route(), "overlay {place:?}");
                assert!(
                    shell.sidebar_rows[index].is_focused(window),
                    "overlay {place:?}"
                );
            });
        }
    }

    #[gpui::test]
    fn narrow_overlay_traps_tab_dismisses_and_survives_narrow_resizes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.update(|window, cx| {
            main.update(cx, |main, cx| main.focus_on_open(window, cx));
        });

        // At 49 rem (784px), both macOS (88px rail -> 43.5 rem) and Linux/Windows
        // (60px rail -> 45.25 rem) stay below the 46 rem inline-search threshold,
        // whereas omitting the retained rail spacer while the overlay is open
        // would cross it (49 rem >= 46 rem).
        visual.simulate_resize(size(px(784.), px(760.)));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("toolbar-show-search").is_some());
        assert!(visual.debug_bounds("toolbar-search-field").is_none());

        let open_overlay = |visual: &mut gpui::VisualTestContext| {
            visual.dispatch_action(crate::menu::ToggleSidebar);
            visual.run_until_parked();
            visual.update(|window, cx| window.simulate_next_frame(cx));
            visual.run_until_parked();
            kit::dialog_gate::draw(visual);
        };
        open_overlay(visual);
        assert!(visual.debug_bounds("toolbar-show-search").is_some());
        assert!(visual.debug_bounds("toolbar-search-field").is_none());
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert!(!main.read_with(visual, |shell, _| shell.sidebar_open_narrow));

        // At 52.5 rem (840px), Rail has inline toolbar search on every host;
        // opening the overlay must not shrink it into compact search.
        visual.simulate_resize(size(px(840.), px(760.)));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert!(visual.debug_bounds("toolbar-search-field").is_some());
        assert!(visual.debug_bounds("toolbar-show-search").is_none());

        open_overlay(visual);
        assert!(visual.debug_bounds("toolbar-search-field").is_some());
        assert!(visual.debug_bounds("toolbar-show-search").is_none());
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert!(shell.sidebar_open_narrow);
            assert_eq!(
                gpui::base::active_focus_trap(window, cx),
                Some(shell.sidebar_overlay_focus.clone())
            );
        });

        // Tab stays trapped inside the narrow overlay without dismissing it.
        for step in 0..20 {
            visual.simulate_keystrokes("tab");
            visual.run_until_parked();
            visual.update(|window, cx| {
                let shell = main.read(cx);
                assert!(shell.sidebar_open_narrow, "tab step {step} closed overlay");
                assert!(
                    shell.sidebar_overlay_focus.contains_focused(window, cx),
                    "tab step {step} escaped sidebar-overlay-focus"
                );
            });
        }

        // F6 closes the overlay into content.
        visual.simulate_keystrokes("f6");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert!(!shell.sidebar_open_narrow);
            assert!(shell.content_focus.contains_focused(window, cx));
        });

        // Shift+F6 closes the overlay back into the main toolbar area.
        open_overlay(visual);
        visual.simulate_keystrokes("shift-f6");
        visual.run_until_parked();
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert!(!shell.sidebar_open_narrow);
            assert!(shell.toolbar_focus.contains_focused(window, cx));
        });

        // SearchMeetings closes the overlay and focuses the toolbar search input.
        open_overlay(visual);
        visual.dispatch_action(crate::menu::SearchMeetings);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let shell = main.read(cx);
            assert!(!shell.sidebar_open_narrow);
            assert!(
                shell
                    .toolbar_search
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
            );
        });

        // Moving focus out programmatically closes the overlay via on_focus_out.
        open_overlay(visual);
        visual.update(|window, cx| {
            main.read(cx).content_focus.clone().focus(window, cx);
        });
        visual.run_until_parked();
        assert!(!main.read_with(visual, |shell, _| shell.sidebar_open_narrow));

        // Narrow resizes across PaneLayout thresholds keep the overlay open until >= 65.0 rem.
        open_overlay(visual);
        for (width, expected_layout) in [
            (px(700.), PaneLayout::Single),
            (px(800.), PaneLayout::Split),
            (px(1008.), PaneLayout::Wide),
        ] {
            visual.simulate_resize(size(width, px(760.)));
            visual.run_until_parked();
            visual.update(|_, cx| {
                let shell = main.read(cx);
                assert_eq!(shell.pane_layout, expected_layout);
                assert!(shell.sidebar_open_narrow);
            });
        }
        visual.simulate_resize(size(px(1040.), px(760.)));
        visual.run_until_parked();
        visual.update(|_, cx| {
            let shell = main.read(cx);
            assert!(!shell.sidebar_open_narrow);
            assert_eq!(
                shell.resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Full, false)
            );
        });
    }

    #[gpui::test]
    fn hidden_mode_hosts_compact_record_trigger_without_main_window_repaints(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = tempfile::tempdir().unwrap();
        let announcer = Arc::new(broscribe_platform::fakes::FakeAnnouncer::new());
        let state = shell_state(cx, dir.path());
        cx.update(|cx| install_announcer(announcer.clone(), cx));
        let data = state.read_with(cx, |state, _| state.paths().data_dir.clone());
        let lib_dir = state.read_with(cx, |state, _| state.library().root().to_path_buf());
        let daemon = cx.update(|cx| {
            crate::daemon::DaemonClient::detached(
                Arc::new(crate::daemon::SocketTransport::new(data)),
                cx,
            )
        });
        state.update(cx, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let (main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.update(|window, cx| {
            main.update(cx, |main, cx| main.focus_on_open(window, cx));
        });
        visual.simulate_resize(size(px(1200.), px(760.)));
        visual.run_until_parked();
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        announcer.take();
        assert!(visual.debug_bounds("main-sidebar").is_none());
        visual.update(|window, cx| {
            assert_eq!(
                main.read(cx).resolved_sidebar_mode(),
                (crate::ui::sidebar::SidebarMode::Hidden, false)
            );
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("sidebar-record-start").len(), 1);
            let toolbar = tree.find("main-toolbar");
            let trigger = tree.find("sidebar-record-start");
            assert!(tree.subtree(toolbar).contains(&trigger));
        });
        visual.run_until_parked();
        announcer.take();

        let make_daemon_state = |status: &str, elapsed_s: f64| -> broscribe_ipc::DaemonState {
            let mut health = broscribe_ipc::CaptureHealth::starting();
            health.disk = None;
            serde_json::from_value(serde_json::json!({
                "pid": 123,
                "version": "synthetic",
                "protocol": broscribe_ipc::PROTOCOL_VERSION,
                "library": lib_dir.canonicalize().unwrap(),
                "recording": {
                    "session_id": "s-hidden",
                    "status": status,
                    "elapsed_s": elapsed_s,
                    "started_at": "2026-11-23T00:00:00Z",
                    "health": health,
                },
                "jobs": { "running": null, "waiting": 0, "deferred": 0 },
                "preview": { "state": "off" }
            }))
            .unwrap()
        };
        let take_recording_announcements = || {
            announcer
                .take()
                .into_iter()
                .filter(|(words, _)| words == "Recording" || words == "Paused")
                .collect::<Vec<_>>()
        };
        daemon.update(visual, |d, cx| {
            d.received(
                broscribe_ipc::Event::State(Box::new(make_daemon_state("recording", 10.))),
                cx,
            );
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        visual.run_until_parked();
        assert_eq!(
            take_recording_announcements(),
            vec![("Recording".to_owned(), AnnouncementPriority::Medium)]
        );

        let main_notifies = Arc::new(AtomicUsize::new(0));
        let slot_notifies = Arc::new(AtomicUsize::new(0));
        let _watches = visual.update(|_, cx| {
            let m = main_notifies.clone();
            let s = slot_notifies.clone();
            let slot = main.read(cx).sidebar_record_slot.clone();
            vec![
                cx.observe(&main, move |_, _| {
                    m.fetch_add(1, Ordering::SeqCst);
                }),
                cx.observe(&slot, move |_, _| {
                    s.fetch_add(1, Ordering::SeqCst);
                }),
            ]
        });
        for elapsed in [11., 12.] {
            daemon.update(visual, |d, cx| {
                d.received(
                    broscribe_ipc::Event::State(Box::new(make_daemon_state("recording", elapsed))),
                    cx,
                );
            });
            visual
                .executor()
                .advance_clock(std::time::Duration::from_secs(1));
            visual.run_until_parked();
        }
        assert_eq!(main_notifies.load(Ordering::SeqCst), 0);
        assert!(slot_notifies.load(Ordering::SeqCst) >= 1);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(tree.all("sidebar-record-active").len(), 1);
            assert_eq!(
                tree.nodes[tree.find("sidebar-record-active")].name,
                "Recording · 0:12 · show recording controls"
            );
        });

        // Container switches across Hidden <-> Full <-> Rail <-> narrow Overlay and
        // Live <-> Identify must not re-announce the unchanged "Recording" status.
        let assert_mode =
            |visual: &mut gpui::VisualTestContext,
             expected: (crate::ui::sidebar::SidebarMode, bool)| {
                assert_eq!(
                    main.read_with(visual, |shell, _| shell.resolved_sidebar_mode()),
                    expected
                );
            };
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert_mode(visual, (crate::ui::sidebar::SidebarMode::Full, false));
        visual.simulate_resize(size(px(840.), px(760.)));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert_mode(visual, (crate::ui::sidebar::SidebarMode::Rail, false));
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert_mode(visual, (crate::ui::sidebar::SidebarMode::Full, true));
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert_mode(visual, (crate::ui::sidebar::SidebarMode::Rail, false));
        visual.simulate_resize(size(px(1200.), px(760.)));
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert_mode(visual, (crate::ui::sidebar::SidebarMode::Full, false));
        visual.dispatch_action(crate::menu::ToggleSidebar);
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert_mode(visual, (crate::ui::sidebar::SidebarMode::Hidden, false));
        state.update(visual, |state, cx| {
            state.navigate(Route::Live, cx);
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert_eq!(
            state.read_with(visual, |s, _| s.route().clone()),
            Route::Live
        );
        state.update(visual, |state, cx| {
            state.navigate(Route::Identify { meeting: None }, cx);
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        assert_eq!(
            state.read_with(visual, |s, _| s.route().clone()),
            Route::Identify { meeting: None }
        );
        visual.run_until_parked();
        let recorded_noise = take_recording_announcements();
        assert!(
            recorded_noise.is_empty(),
            "unexpected Recording re-announcements across shell transitions: {recorded_noise:?}"
        );

        daemon.update(visual, |d, cx| {
            d.received(
                broscribe_ipc::Event::State(Box::new(make_daemon_state("paused", 12.))),
                cx,
            );
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        visual.run_until_parked();
        assert_eq!(
            take_recording_announcements(),
            vec![("Paused".to_owned(), AnnouncementPriority::Medium)]
        );
    }

    #[gpui::test]
    fn sidebar_activity_row_localizes_counts_live(cx: &mut TestAppContext) {
        use broscribe_core::activity::{
            ActivityAction, ActivityItem, ActivityKind, ActivityProgress, ActivityState,
            ActivityVerb,
        };

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_main, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(760.)));
        visual.update(|_, cx| i18n::apply_locale(Locale::FrFr, cx));
        let feed = state.read_with(visual, |state, _| state.activity().clone());
        let start = chrono::Utc::now().fixed_offset();
        feed.update(visual, |feed, cx| {
            feed.set_local_items(
                "fr-activity-fixture",
                vec![
                    ActivityItem {
                        id: "fr-running".into(),
                        kind: ActivityKind::Import,
                        label: "Synthetic import".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::Running,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "Running".into(),
                        },
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        started_at: start,
                        actions: vec![ActivityAction::app(ActivityVerb::Cancel)],
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: None,
                    },
                    ActivityItem {
                        id: "fr-failed".into(),
                        kind: ActivityKind::Import,
                        label: "Synthetic import failure".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::Failed,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "Failed".into(),
                        },
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        started_at: start,
                        actions: vec![ActivityAction::app(ActivityVerb::Retry)],
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: None,
                    },
                ],
                cx,
            );
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("nav-activity")),
                ("ListItem", "Activité, 1 vous attend · 1 en cours")
            );
        });
    }

    #[gpui::test]
    fn p3b_activity_page_d31_groups_time_suppression_queued_subtitle_and_open_recording(
        cx: &mut TestAppContext,
    ) {
        use broscribe_core::activity::{
            ActivityAction, ActivityItem, ActivityKind, ActivityProgress, ActivityState,
            ActivityVerb,
        };
        use chrono::{DateTime, FixedOffset};

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_, visual) = super::u56_tests::root_shell(&state, cx);
        visual.simulate_resize(size(px(1200.), px(800.)));
        let opened_controls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let opened_clone = opened_controls.clone();
        let _event_sub = visual.update(|_, cx| {
            cx.subscribe(&state, move |_, event, _| {
                if matches!(event, crate::state::AppEvent::OpenRecordingControls) {
                    opened_clone.fetch_add(1, std::sync::atomic::Ordering::Release);
                }
            })
        });

        let feed = state.read_with(visual, |state, _| state.activity().clone());
        let start = broscribe_core::schema::now();
        let zero_time = DateTime::<FixedOffset>::default();
        feed.update(visual, |feed, cx| {
            feed.set_local_items(
                "p3b-groups",
                vec![
                    ActivityItem {
                        id: "p3b-failed".into(),
                        kind: ActivityKind::Import,
                        label: "Synthetic import failed".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::Failed,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "File is unreadable.".into(),
                        },
                        started_at: start,
                        failure_attempt: Some("a1".into()),
                        needs_model: false,
                        holds_only_copy: false,
                        actions: vec![ActivityAction::app(ActivityVerb::Retry)],
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: None,
                    },
                    ActivityItem {
                        id: "daemon-recording:s-live-1".into(),
                        kind: ActivityKind::Transcription,
                        label: "Synthetic standup".into(),
                        meeting: None,
                        target: Some("Synthetic standup".into()),
                        state: ActivityState::Running,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "Recording · 02:15".into(),
                        },
                        started_at: start,
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        actions: Vec::new(),
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: Some("s-live-1".into()),
                        missing_model_id: None,
                        copy_meta: None,
                    },
                    ActivityItem {
                        id: "p3b-queued-next".into(),
                        kind: ActivityKind::Summary,
                        label: "Summarizing standup".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::Queued,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "Queued".into(),
                        },
                        started_at: start,
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        actions: Vec::new(),
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: Some(broscribe_core::activity::ActivityCopyMeta {
                            local_runnable_rank: Some(0),
                            ..Default::default()
                        }),
                    },
                    ActivityItem {
                        id: "p3b-queued-ahead".into(),
                        kind: ActivityKind::Summary,
                        label: "Summarizing backlog".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::Queued,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: None,
                            words: "Queued".into(),
                        },
                        started_at: start,
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        actions: Vec::new(),
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: Some(broscribe_core::activity::ActivityCopyMeta {
                            local_runnable_rank: Some(2),
                            ..Default::default()
                        }),
                    },
                    ActivityItem {
                        id: "p3b-done-default-ts".into(),
                        kind: ActivityKind::Transcription,
                        label: "Synthetic done meeting".into(),
                        meeting: None,
                        target: None,
                        state: ActivityState::DoneRecently,
                        confirmation: None,
                        progress: ActivityProgress {
                            fraction: Some(1.0),
                            words: "Transcribed".into(),
                        },
                        started_at: zero_time,
                        failure_attempt: None,
                        needs_model: false,
                        holds_only_copy: false,
                        actions: Vec::new(),
                        expires_at: None,
                        related_meetings: Vec::new(),
                        import_path: None,
                        session_id: None,
                        missing_model_id: None,
                        copy_meta: None,
                    },
                ],
                cx,
            );
        });
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-counts")),
                ("Label", "1 needs you · 1 in progress · 2 queued")
            );
            assert_eq!(
                tree.read(tree.find("activity-group-needs-you-title")),
                ("Heading", "Needs you 1")
            );
            assert_eq!(
                tree.read(tree.find("activity-group-in-progress-title")),
                ("Heading", "In progress 1")
            );
            assert_eq!(
                tree.read(tree.find("activity-group-queued-title")),
                ("Heading", "Queued 2")
            );
            assert_eq!(
                tree.read(tree.find("activity-group-done-today-title")),
                ("Heading", "Done today 1")
            );
            // Active recording suppresses redundant target equal to label and omits timestamp.
            let rec_row = tree.find("activity-job-daemon-recording:s-live-1");
            assert!(
                tree.subtree(rec_row).into_iter().all(|i| !matches!(
                    tree.nodes[i].element_id.as_deref(),
                    Some("job-target" | "job-time")
                )),
                "Running recording row must not duplicate title or render a timestamp"
            );
            // Queued rows render localized tasks_ahead subtitles and show timestamps.
            let q_next = tree.find("activity-job-p3b-queued-next");
            assert!(
                tree.subtree(q_next)
                    .into_iter()
                    .any(|i| tree.read(i) == ("Label", "Starts next")),
                "rank-0 queued item renders Starts next"
            );
            assert!(
                tree.subtree(q_next)
                    .into_iter()
                    .any(|i| tree.nodes[i].element_id.as_deref() == Some("job-time")),
                "Queued row renders its timestamp"
            );
            let q_ahead = tree.find("activity-job-p3b-queued-ahead");
            assert!(
                tree.subtree(q_ahead)
                    .into_iter()
                    .any(|i| tree.read(i) == ("Label", "Starts when 2 tasks finish")),
                "rank-2 queued item renders Starts when 2 tasks finish"
            );
            // Done today row suppresses DateTime::default() timestamp AND renders NO 100% progress bar.
            let done_row = tree.find("activity-job-p3b-done-default-ts");
            assert!(
                tree.subtree(done_row).into_iter().all(|i| !matches!(
                    tree.nodes[i].element_id.as_deref(),
                    Some("job-time" | "job-progress")
                )),
                "DoneRecently row must suppress DateTime::default() and omit job-progress bar"
            );
        });

        // Clicking active recording's "Open" button emits AppEvent::OpenRecordingControls.
        let open_btn = job_button(visual, "Open, Synthetic standup").unwrap();
        visual.simulate_click(open_btn.center(), gpui::Modifiers::default());
        visual.run_until_parked();
        assert_eq!(
            opened_controls.load(std::sync::atomic::Ordering::Acquire),
            1
        );

        // Live locale switch updates group headers, counts, and queued subtitles to French.
        visual.update(|_, cx| {
            i18n::apply_locale(i18n::Locale::FrFr, cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-counts")),
                ("Label", "1 vous attend · 1 en cours · 2 en file")
            );
            assert_eq!(
                tree.read(tree.find("activity-group-needs-you-title")),
                ("Heading", "Vous attend 1")
            );
            assert_eq!(
                tree.read(tree.find("activity-group-done-today-title")),
                ("Heading", "Terminées aujourd’hui 1")
            );
            let q_next = tree.find("activity-job-p3b-queued-next");
            assert!(
                tree.subtree(q_next)
                    .into_iter()
                    .any(|i| tree.read(i) == ("Label", "Démarre ensuite"))
            );
            let q_ahead = tree.find("activity-job-p3b-queued-ahead");
            assert!(
                tree.subtree(q_ahead)
                    .into_iter()
                    .any(|i| tree.read(i) == ("Label", "Démarre après 2 tâches"))
            );
        });

        // Destructive recording discard confirmation localizes in French (Astra R1 H1).
        let lib_root = state
            .read_with(visual, |state, _| state.library().root().to_path_buf())
            .canonicalize()
            .unwrap();
        let data_dir = state.read_with(visual, |state, _| state.paths().data_dir.clone());
        let daemon = visual.update(|_, cx| {
            crate::daemon::DaemonClient::detached(
                std::sync::Arc::new(crate::daemon::SocketTransport::new(data_dir)),
                cx,
            )
        });
        state.update(visual, |state, cx| state.attach_daemon(daemon.clone(), cx));
        let daemon_state: broscribe_ipc::DaemonState = serde_json::from_value(serde_json::json!({
            "pid": 123,
            "version": "synthetic",
            "protocol": broscribe_ipc::PROTOCOL_VERSION,
            "library": lib_root,
            "recording": null,
            "jobs": { "running": null, "waiting": 0, "deferred": 0 },
            "preview": { "state": "off" }
        }))
        .unwrap();
        daemon.update(visual, |daemon, cx| {
            daemon.received(broscribe_ipc::Event::State(Box::new(daemon_state)), cx);
        });
        state.update(visual, |state, cx| state.refresh_activity(cx));
        visual.run_until_parked();
        feed.update(visual, |feed, cx| {
            feed.set_local_items(
                "p3b-groups",
                vec![ActivityItem {
                    id: "p3b-discard-fr".into(),
                    kind: ActivityKind::Transcription,
                    label: "Failed save".into(),
                    meeting: None,
                    target: Some("Synthetic standup".into()),
                    state: ActivityState::Failed,
                    confirmation: None,
                    progress: ActivityProgress {
                        fraction: None,
                        words: "Failed".into(),
                    },
                    started_at: start,
                    failure_attempt: Some("a1".into()),
                    needs_model: false,
                    holds_only_copy: true,
                    actions: vec![ActivityAction::cli(
                        ActivityVerb::Discard,
                        ["record", "discard", "--session", "s-fr"],
                    )],
                    expires_at: None,
                    related_meetings: Vec::new(),
                    import_path: None,
                    session_id: Some("s-fr".into()),
                    missing_model_id: None,
                    copy_meta: None,
                }],
                cx,
            );
        });
        visual.run_until_parked();
        kit::dialog_gate::click(visual, "job-discard-recording", Role::Button);
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-discard-title")).1,
                "Supprimer «\u{00a0}Synthetic standup\u{00a0}»\u{00a0}?"
            );
            assert_eq!(
                tree.read(tree.find("activity-discard-confirm")).1,
                "Supprimer l’enregistrement"
            );
            assert_eq!(
                tree.read(tree.find("activity-discard-warning")).1,
                "Cette action est irréversible."
            );
            assert_eq!(tree.read(tree.find("activity-discard-audio")).1, "L’audio");
        });
        kit::dialog_gate::click(visual, "activity-discard-cancel", Role::Button);
        visual.run_until_parked();

        // Emptying a group omits its band header.
        feed.update(visual, |feed, cx| {
            feed.set_local_items("p3b-groups", Vec::new(), cx);
        });
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(tree.all("activity-group-needs-you-title").is_empty());
            assert!(tree.all("activity-group-in-progress-title").is_empty());
            assert!(tree.all("activity-group-queued-title").is_empty());
            assert!(tree.all("activity-group-done-today-title").is_empty());
            assert_eq!(tree.all("activity-empty").len(), 1);
        });
    }

    #[gpui::test]
    fn p3b_activity_copied_feedback_resets_after_delay_and_cancels_on_route_leave(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_, visual) = split_shell(&state, cx);
        state.update(visual, |state, cx| {
            state.set_worker_state(WorkerState::Unavailable {
                detail: "synthetic-worker-crash-trace".into(),
                crashes: Some(3),
            });
            cx.notify();
        });
        visual.run_until_parked();
        open_activity(visual);

        let copy = job_button(visual, "Copy details").unwrap();
        visual.simulate_click(copy.center(), gpui::Modifiers::default());
        visual.run_until_parked();
        assert_eq!(
            visual
                .read_from_clipboard()
                .and_then(|item| item.text())
                .as_deref(),
            Some("synthetic-worker-crash-trace")
        );
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert_eq!(
                tree.read(tree.find("activity-copied-live-1")),
                ("Status", "Details copied.")
            );
        });
        assert!(job_button(visual, "Copied").is_some());

        // Advancing past 1.5 s resets button label and clears live status.
        visual
            .executor()
            .advance_clock(std::time::Duration::from_millis(1600));
        visual.run_until_parked();
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| node.role == "Status" && node.name == "Details copied.")
            );
        });
        assert!(job_button(visual, "Copy details").is_some());

        // Leaving Route::Activity cancels the active copied state immediately.
        let copy = job_button(visual, "Copy details").unwrap();
        visual.simulate_click(copy.center(), gpui::Modifiers::default());
        visual.run_until_parked();
        assert!(job_button(visual, "Copied").is_some());
        state.update(visual, |state, cx| {
            state.navigate(Route::Meetings, cx);
        });
        visual.run_until_parked();
        open_activity(visual);
        visual.update(|window, cx| {
            let tree = a11y_tree::draw_and_read(window, cx);
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|node| node.role == "Status" && node.name == "Details copied.")
            );
        });
        assert!(job_button(visual, "Copy details").is_some());
    }

    #[gpui::test]
    fn p3b_sidebar_activity_narrow_rail_dots_and_import_runs_subscription(cx: &mut TestAppContext) {
        use broscribe_core::activity::{
            ActivityItem, ActivityKind, ActivityProgress, ActivityState,
        };
        use gpui::component::ActiveTheme as _;

        let dir = tempfile::tempdir().unwrap();
        let state = shell_state(cx, dir.path());
        let (_, visual) = split_shell(&state, cx);
        // Narrow width triggers rail sidebar mode.
        visual.simulate_resize(size(px(820.), px(640.)));
        kit::dialog_gate::draw(visual);
        assert!(
            visual.debug_bounds("nav-activity-dot").is_none(),
            "idle Activity has no rail dot"
        );

        let activity = state.read_with(visual, |state, _| state.activity().clone());
        let make_item = |state: ActivityState| ActivityItem {
            id: "rail-synthetic".into(),
            kind: ActivityKind::Other,
            label: "Synthetic".into(),
            meeting: None,
            target: None,
            state,
            confirmation: None,
            progress: ActivityProgress {
                fraction: None,
                words: String::new(),
            },
            started_at: broscribe_core::schema::now(),
            failure_attempt: None,
            needs_model: false,
            holds_only_copy: false,
            actions: Vec::new(),
            expires_at: None,
            related_meetings: Vec::new(),
            import_path: None,
            session_id: None,
            missing_model_id: None,
            copy_meta: None,
        };

        for (status, expected_colour) in [
            (ActivityState::Running, "primary"),
            (ActivityState::Queued, "primary"),
            (ActivityState::DoneWithProblems, "badge"),
            (ActivityState::Failed, "danger"),
        ] {
            activity.update(visual, |feed, cx| {
                feed.set_local_items("rail-test", vec![make_item(status)], cx);
            });
            kit::dialog_gate::draw(visual);
            let dot = visual
                .debug_bounds("nav-activity-dot")
                .expect("rail dot visible");
            visual.update(|window, cx| {
                let expected = match expected_colour {
                    "primary" => cx.theme().primary,
                    "badge" => brand::brand(cx).badge,
                    "danger" => cx.theme().danger,
                    _ => unreachable!(),
                };
                let dot = dot.scale(window.scale_factor());
                let matched = window
                    .painted_quads()
                    .iter()
                    .any(|quad| quad.bounds == dot && quad.background == expected.into());
                assert!(matched, "{status:?} expected {expected_colour} rail dot");
            });
        }

        // WorkerState::Unavailable also paints the danger rail dot when feed is empty.
        activity.update(visual, |feed, cx| {
            feed.set_local_items("rail-test", Vec::new(), cx);
        });
        state.update(visual, |state, cx| {
            state.set_worker_state(WorkerState::Unavailable {
                detail: "synthetic".into(),
                crashes: None,
            });
            cx.notify();
        });
        visual.run_until_parked();
        kit::dialog_gate::draw(visual);
        let dot = visual
            .debug_bounds("nav-activity-dot")
            .expect("Unavailable paints danger rail dot");
        visual.update(|window, cx| {
            let dot = dot.scale(window.scale_factor());
            assert!(
                window
                    .painted_quads()
                    .iter()
                    .any(|quad| quad.bounds == dot && quad.background == cx.theme().danger.into())
            );
        });
    }
}
