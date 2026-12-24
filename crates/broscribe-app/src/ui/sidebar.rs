//! Primary navigation rail and sidebar chrome (design §4).

use std::rc::Rc;

use broscribe_platform::HostPlatform;
use gpui::component::ActiveTheme as _;
use gpui::component::button::ButtonVariants as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Rems, Render, Role, ScrollHandle, SharedString,
    Stateful, StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px, rems,
};

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::state::{AppState, Route, SettingsPage};
use crate::ui::brand;
use crate::ui::chrome;
use crate::ui::icons;
use crate::ui::kit::{self, Button, InSet as _, SetSize as _};
use crate::ui::select::Picker;
use crate::ui::type_scale::{TextRole, TextRoleExt as _, tabular};
use crate::ui::{MainWindow, heading, text_line};
use crate::views::activity::{ActivitySummary, summary as activity_summary, summary_text_in};
use crate::views::import_sheet::ImportRuns;
use crate::views::settings;
use crate::views::setup;

pub(super) const SIDEBAR_FULL_WIDTH: Rems = rems(14.5);
pub(super) const SIDEBAR_RAIL_WIDTH: Rems = rems(3.75);
pub(super) const SIDEBAR_FULL_BREAKPOINT: f32 = 65.0;

pub(super) fn sidebar_rail_width(host: HostPlatform, fullscreen: bool, rem: Pixels) -> Pixels {
    let base = SIDEBAR_RAIL_WIDTH.to_pixels(rem);
    if host == HostPlatform::MacOs && !fullscreen {
        px(88.).max(base)
    } else {
        base
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum SidebarMode {
    #[default]
    Full,
    Rail,
    Hidden,
}

impl SidebarMode {
    pub(super) fn resolve(
        width_rems: f32,
        sidebar_visible: bool,
        sidebar_open_narrow: bool,
        shows_navigation: bool,
    ) -> (Self, bool) {
        if !shows_navigation {
            return (Self::Hidden, false);
        }
        if width_rems >= SIDEBAR_FULL_BREAKPOINT {
            if sidebar_visible {
                (Self::Full, false)
            } else {
                (Self::Hidden, false)
            }
        } else if sidebar_open_narrow {
            (Self::Full, true)
        } else if sidebar_visible {
            (Self::Rail, false)
        } else {
            (Self::Hidden, false)
        }
    }
}

pub(super) fn sidebar_hosts_inline(mode: SidebarMode, overlay: bool) -> bool {
    mode == SidebarMode::Full && !overlay
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SidebarPlace {
    Today,
    Meetings,
    Review,
    Actions,
    People,
    Live,
    Import,
    Dictation,
    Activity,
}

impl SidebarPlace {
    pub(super) const ALL: [Self; 9] = [
        Self::Today,
        Self::Meetings,
        Self::Review,
        Self::Actions,
        Self::People,
        Self::Live,
        Self::Import,
        Self::Dictation,
        Self::Activity,
    ];

    pub(super) fn route(self) -> Route {
        match self {
            Self::Today => Route::Today,
            Self::Meetings => Route::Meetings,
            Self::Review => Route::Review,
            Self::Actions => Route::Actions,
            Self::People => Route::People { person: None },
            Self::Live => Route::Live,
            Self::Import => Route::Import,
            Self::Dictation => Route::Dictation,
            Self::Activity => Route::Activity,
        }
    }

    pub(super) fn icon(self) -> gpui::assets::IconName {
        match self {
            Self::Today => icons::TODAY,
            Self::Meetings => icons::MEETINGS,
            Self::Review => icons::REVIEW_QUEUE,
            Self::Actions => icons::ACTIONS,
            Self::People => icons::PEOPLE,
            Self::Live => icons::LIVE,
            Self::Import => icons::IMPORT,
            Self::Dictation => icons::DICTATION,
            Self::Activity => icons::ACTIVITY,
        }
    }

    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::Today => "nav-today",
            Self::Meetings => "nav-meetings",
            Self::Review => "nav-review",
            Self::Actions => "nav-actions",
            Self::People => "nav-people",
            Self::Live => "nav-live",
            Self::Import => "nav-import",
            Self::Dictation => "nav-dictation",
            Self::Activity => "nav-activity",
        }
    }

    pub(super) const fn icon_selector(self) -> &'static str {
        match self {
            Self::Today => "nav-today-icon",
            Self::Meetings => "nav-meetings-icon",
            Self::Review => "nav-review-icon",
            Self::Actions => "nav-actions-icon",
            Self::People => "nav-people-icon",
            Self::Live => "nav-live-icon",
            Self::Import => "nav-import-icon",
            Self::Dictation => "nav-dictation-icon",
            Self::Activity => "nav-activity-icon",
        }
    }

    pub(super) fn label_in(self, locale: Locale) -> &'static str {
        let key = match self {
            Self::Today => Key::NavToday,
            Self::Meetings => Key::NavMeetings,
            Self::Review => Key::NavReview,
            Self::Actions => Key::NavActions,
            Self::People => Key::NavPeople,
            Self::Live => Key::NavLive,
            Self::Import => Key::NavImport,
            Self::Dictation => Key::NavDictation,
            Self::Activity => Key::NavActivity,
        };
        i18n::t_in(locale, key)
    }

    pub(super) fn action(self) -> Option<&'static dyn gpui::Action> {
        match self {
            Self::Today => Some(&crate::menu::ShowToday),
            Self::Meetings => Some(&crate::menu::ShowLibrary),
            Self::Review => Some(&crate::menu::ShowReviewQueue),
            Self::Actions => Some(&crate::menu::ShowActionItems),
            Self::People => Some(&crate::menu::ShowPeople),
            Self::Live => Some(&crate::menu::ShowLive),
            Self::Import => None,
            Self::Dictation => Some(&crate::menu::ShowDictation),
            Self::Activity => Some(&crate::menu::ShowActivity),
        }
    }

    pub(super) fn for_route(route: &Route) -> Option<usize> {
        match crate::ui_state::Section::of(route) {
            crate::ui_state::Section::Today => Some(Self::Today as usize),
            crate::ui_state::Section::Meetings => Some(Self::Meetings as usize),
            crate::ui_state::Section::Review => Some(Self::Review as usize),
            crate::ui_state::Section::Actions => Some(Self::Actions as usize),
            crate::ui_state::Section::People => Some(Self::People as usize),
            crate::ui_state::Section::Live => Some(Self::Live as usize),
            crate::ui_state::Section::Import => Some(Self::Import as usize),
            crate::ui_state::Section::Dictation => Some(Self::Dictation as usize),
            crate::ui_state::Section::Activity => Some(Self::Activity as usize),
            crate::ui_state::Section::Search => None,
        }
    }
}

type SidebarAction = Rc<dyn Fn(&mut Window, &mut App)>;
type SidebarPlaceAction = Rc<dyn Fn(usize, &mut Window, &mut App)>;
pub(super) type SettingsPageSelectAction =
    Rc<dyn Fn(SettingsPage, bool, &mut Window, &mut App) -> bool>;

pub(super) struct SettingsSidebarProps<'a> {
    pub mode: SidebarMode,
    pub overlay: bool,
    pub host: HostPlatform,
    pub selected: SettingsPage,
    pub sidebar_focus: &'a FocusHandle,
    pub sidebar_toggle_focus: &'a FocusHandle,
    pub list_focus: &'a FocusHandle,
    pub list_scroll: &'a ScrollHandle,
    pub on_toggle_sidebar: SidebarAction,
    pub on_select_page: SettingsPageSelectAction,
    pub on_back_to_app: SidebarAction,
}

/// K40-safe leaf view for the sidebar's System > Activity navigation row.
/// Observes activity summary counts directly so job progress churn never
/// repaints [`MainWindow`] or sibling surfaces.
pub(super) struct SidebarActivity {
    state: Entity<AppState>,
    summary: ActivitySummary,
    selected: bool,
    tab_stop: bool,
    rail: bool,
    focus: FocusHandle,
    on_select: SidebarAction,
    _subscriptions: [Subscription; 3],
}

impl SidebarActivity {
    pub(super) fn new(
        state: Entity<AppState>,
        focus: FocusHandle,
        tab_stop: bool,
        rail: bool,
        on_select: SidebarAction,
        cx: &mut Context<Self>,
    ) -> Self {
        let imports = ImportRuns::global(cx);
        let (feed, summary, selected) = {
            let app = state.read(cx);
            let summary = activity_summary(app, cx);
            let selected =
                SidebarPlace::for_route(app.route()) == Some(SidebarPlace::Activity as usize);
            (app.activity().clone(), summary, selected)
        };
        let sync = |this: &mut Self, cx: &mut Context<Self>| {
            let app = this.state.read(cx);
            let next_summary = activity_summary(app, cx);
            let next_selected =
                SidebarPlace::for_route(app.route()) == Some(SidebarPlace::Activity as usize);
            if next_summary != this.summary || next_selected != this.selected {
                this.summary = next_summary;
                this.selected = next_selected;
                cx.notify();
            }
        };
        Self {
            _subscriptions: [
                cx.observe(&state, move |this, _, cx| sync(this, cx)),
                cx.observe(&feed, move |this, _, cx| sync(this, cx)),
                cx.observe(&imports, move |this, _, cx| sync(this, cx)),
            ],
            state,
            summary,
            selected,
            tab_stop,
            rail,
            focus,
            on_select,
        }
    }

    pub(super) fn set_display(&mut self, tab_stop: bool, rail: bool, cx: &mut Context<Self>) {
        if self.tab_stop != tab_stop || self.rail != rail {
            self.tab_stop = tab_stop;
            self.rail = rail;
            cx.notify();
        }
    }
}

impl Render for SidebarActivity {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let locale = i18n::locale(cx);
        let summary = self.summary;
        let status = summary_text_in(summary, locale);
        let label = i18n::t_in(locale, Key::NavActivity);
        let spoken: SharedString = if status.is_empty() {
            label.into()
        } else {
            i18n::fmt_in(locale, Key::NavActivityWithStatus, &[("status", &status)]).into()
        };
        let dot_colour = if summary.failure_count > 0 {
            Some(theme.danger)
        } else if summary.needs_you_count > 0 {
            Some(brand::brand(cx).badge)
        } else if summary.in_progress_count + summary.queued_count > 0 {
            Some(theme.primary)
        } else {
            None
        };
        let on_select = self.on_select.clone();
        let row = sidebar_row_frame(
            div()
                .id("nav-activity")
                .debug_selector(|| "nav-activity".into()),
            SidebarPlace::Activity as usize,
            self.selected,
            self.tab_stop,
            self.rail,
            &self.focus,
            spoken.clone(),
            cx,
        )
        .on_click(move |_, window, cx| on_select(window, cx))
        .child(
            div()
                .flex_none()
                .debug_selector(|| "nav-activity-icon".into())
                .child(
                    icons::icon(icons::ACTIVITY)
                        .text_color(kit::sidebar_icon_colour(self.selected, cx)),
                ),
        );
        let row = if self.rail {
            row.when_some(dot_colour, |el, colour| {
                el.child(
                    status_dot(colour)
                        .debug_selector(|| "nav-activity-dot".into())
                        .absolute()
                        .top(px(6.))
                        .right(px(6.)),
                )
            })
            .tooltip(kit::action_tooltip(spoken, &crate::menu::ShowActivity))
        } else {
            row.child(div().flex_1().min_w_0().whitespace_normal().child(label))
                .when(summary.needs_you_count > 0, |el| {
                    let badge = if summary.failure_count > 0 {
                        kit::badge(
                            kit::BadgeTone::Failed,
                            summary.needs_you_count.to_string(),
                            cx,
                        )
                        .font_weight(FontWeight::SEMIBOLD)
                    } else {
                        kit::count_badge(summary.needs_you_count, cx)
                    };
                    el.child(badge.debug_selector(|| "nav-activity-badge".into()))
                })
        };
        kit::focus_target(kit::focus_ring(&self.focus, row).rounded(kit::RADIUS_CONTROL))
    }
}

pub(super) struct SidebarProps<'a> {
    pub mode: SidebarMode,
    pub overlay: bool,
    pub host: HostPlatform,
    pub selected_place: Option<usize>,
    pub postponed_update: Option<String>,
    pub cursor: usize,
    pub meetings_count: Option<usize>,
    pub review_count: Option<usize>,
    pub review_count_error: Option<&'a str>,
    pub index_upgrade_progress: Option<Key>,
    pub setup_progress: Option<usize>,
    pub in_capture: bool,
    pub sidebar_focus: &'a FocusHandle,
    pub sidebar_toggle_focus: &'a FocusHandle,
    pub sidebar_rows: &'a [FocusHandle; SidebarPlace::ALL.len()],
    pub record_slot: &'a Entity<crate::ui::record_control::SidebarRecordSlot>,
    pub activity: &'a Entity<SidebarActivity>,
    pub on_toggle_sidebar: SidebarAction,
    pub on_select_place: SidebarPlaceAction,
    pub on_open_setup: SidebarAction,
    pub on_open_settings: SidebarAction,
}

#[allow(clippy::too_many_arguments)]
fn sidebar_row_frame(
    base: Stateful<Div>,
    index: usize,
    selected: bool,
    tab_stop: bool,
    rail: bool,
    focus: &FocusHandle,
    spoken: SharedString,
    cx: &App,
) -> Stateful<Div> {
    let row = base.w_full().flex().text_role(TextRole::Label);
    let styled = kit::sidebar_item(row, selected, false, cx)
        .role(Role::ListItem)
        .aria_label(spoken)
        .in_set(index, SidebarPlace::ALL.len())
        .aria_selected(selected)
        .track_focus(
            &focus
                .clone()
                .tab_index(if tab_stop { 0 } else { -1 })
                .tab_stop(tab_stop),
        )
        .min_h(kit::CONTROL_MD)
        .flex_none()
        .py(kit::SPACE_1)
        .flex()
        .items_center();
    if rail {
        styled.relative().px(kit::SPACE_1).justify_center()
    } else {
        styled.px(kit::SPACE_2).gap(kit::SPACE_2)
    }
}

fn status_dot(colour: gpui::Hsla) -> Div {
    div()
        .w(rems(0.375))
        .h(rems(0.375))
        .rounded_full()
        .flex_none()
        .bg(colour)
}

fn section_divider(id: &'static str, title: Option<&'static str>, cx: &App) -> AnyElement {
    let theme = cx.theme();
    match title {
        Some(title) => div()
            .pt(kit::SPACE_2)
            .pb(kit::SPACE_HALF)
            .px(kit::SPACE_2)
            .child(
                text_line(id, Role::Heading, title)
                    .aria_level(3)
                    .text_role(TextRole::Caption)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground),
            )
            .into_any_element(),
        None => div()
            .mx(kit::SPACE_2)
            .my(kit::SPACE_1)
            .h(rems(0.0625))
            .bg(theme.sidebar_border)
            .into_any_element(),
    }
}

fn nav_row(index: usize, props: &SidebarProps<'_>, rail: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let locale = i18n::locale(cx);
    let place = SidebarPlace::ALL[index];
    let label = place.label_in(locale);
    let selected = props.selected_place == Some(index);
    let tab_stop = index == props.cursor;
    let progress = (place == SidebarPlace::Review)
        .then_some(props.index_upgrade_progress)
        .flatten()
        .map(|key| i18n::t_in(locale, key));
    let (spoken, review_badge, review_error): (SharedString, Option<usize>, Option<String>) = match (
        place,
        props.meetings_count,
        props.review_count,
        props.review_count_error,
        progress,
    ) {
        (SidebarPlace::Review, _, _, _, Some(progress)) => (
            i18n::fmt_in(locale, Key::NavReviewProgress, &[("progress", progress)]).into(),
            None,
            None,
        ),
        (SidebarPlace::Review, _, _, Some(error), _) => (
            i18n::t_in(locale, Key::NavReviewCountUnavailable).into(),
            None,
            Some(i18n::fmt_in(
                locale,
                Key::NavReviewCountError,
                &[("error", &crate::jobs::sentence(error))],
            )),
        ),
        (SidebarPlace::Review, _, Some(count), _, _) if count > 0 => {
            let decisions = i18n::plural_in(locale, PluralKey::NavReviewDecisions, count as u64);
            (
                i18n::fmt_in(
                    locale,
                    Key::NavReviewWithCount,
                    &[("decisions", &decisions)],
                )
                .into(),
                Some(count),
                None,
            )
        }
        (SidebarPlace::Meetings, Some(count), _, _, _) => {
            let count_text = count.to_string();
            (
                i18n::fmt_in(locale, Key::NavMeetingsWithCount, &[("count", &count_text)]).into(),
                None,
                None,
            )
        }
        _ => (SharedString::from(label), None, None),
    };
    let on_select = props.on_select_place.clone();
    let row = sidebar_row_frame(
        div()
            .id(place.id())
            .debug_selector(move || place.id().into()),
        index,
        selected,
        tab_stop,
        rail,
        &props.sidebar_rows[index],
        spoken.clone(),
        cx,
    )
    .on_click(move |_, window, cx| on_select(index, window, cx))
    .child(
        div()
            .flex_none()
            .debug_selector(move || place.icon_selector().into())
            .child(icons::icon(place.icon()).text_color(kit::sidebar_icon_colour(selected, cx))),
    );

    let row = if rail {
        let dot = if place == SidebarPlace::Review && review_badge.is_some() {
            Some(brand::brand(cx).badge)
        } else if (place == SidebarPlace::Review && review_error.is_some())
            || (place == SidebarPlace::Live && props.in_capture)
        {
            Some(theme.danger)
        } else {
            None
        };
        let row = row.when_some(dot, |el, colour| {
            el.child(status_dot(colour).absolute().top(px(6.)).right(px(6.)))
        });
        if let Some(error) = review_error {
            row.tooltip(kit::title_tooltip(error))
        } else if let Some(action) = place.action() {
            row.tooltip(kit::action_tooltip(spoken, action))
        } else {
            row.tooltip(kit::title_tooltip(spoken))
        }
    } else {
        row.child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_normal()
                .child(label)
                .when_some(progress, |el, progress| {
                    el.child(div().text_role(TextRole::Caption).child(progress))
                }),
        )
        .when(place == SidebarPlace::Meetings, |el| {
            el.when_some(props.meetings_count, |el, count| {
                el.child(
                    tabular(
                        div()
                            .debug_selector(|| "nav-meetings-count".into())
                            .text_role(TextRole::Caption)
                            .text_color(theme.muted_foreground),
                    )
                    .child(count.to_string()),
                )
            })
        })
        .when(place == SidebarPlace::Live && props.in_capture, |el| {
            el.child(status_dot(theme.danger).debug_selector(|| "nav-live-dot".into()))
        })
        .when_some(review_badge, |el, count| {
            el.child(kit::count_badge(count, cx).debug_selector(|| "nav-review-badge".into()))
        })
        .when_some(review_error, |el, error| {
            el.tooltip(kit::title_tooltip(error))
                .child(kit::glyph(crate::ui::assets::STATUS_FAILED, theme.danger))
        })
    };
    kit::focus_target(kit::focus_ring(&props.sidebar_rows[index], row).rounded(kit::RADIUS_CONTROL))
        .into_any_element()
}

fn sidebar_drag_strip_height(window: &Window) -> Pixels {
    px(48.).max(rems(2.75).to_pixels(window.rem_size()))
}

fn sidebar_drag_strip(
    host: HostPlatform,
    mode: SidebarMode,
    window: &Window,
) -> (bool, Option<AnyElement>) {
    let mac_sidebar_drag =
        host == HostPlatform::MacOs && !window.is_fullscreen() && mode != SidebarMode::Hidden;
    let strip = mac_sidebar_drag.then(|| {
        chrome::window_drag_strip("sidebar-drag-strip", sidebar_drag_strip_height(window))
            .into_any_element()
    });
    (mac_sidebar_drag, strip)
}

fn sidebar_toggle_button(
    mode: SidebarMode,
    toggle_focus: &FocusHandle,
    on_toggle: SidebarAction,
    locale: Locale,
) -> Button {
    let toggle_label = i18n::t_in(
        locale,
        if mode == SidebarMode::Full {
            Key::ShellSidebarHide
        } else {
            Key::ShellSidebarShow
        },
    );
    Button::new("toggle-sidebar")
        .track_focus(toggle_focus)
        .icon(icons::SIDEBAR)
        .accessibility_label(toggle_label)
        .tooltip_with_action(
            toggle_label,
            &crate::menu::ToggleSidebar,
            Some("BroScribeMain"),
        )
        .ghost()
        .on_click(move |_, window, cx| on_toggle(window, cx))
}

fn sidebar_brand_header(
    heading_el: AnyElement,
    rail: bool,
    toggle_button: Button,
    cx: &App,
) -> AnyElement {
    if rail {
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(kit::SPACE_1)
            .py(kit::SPACE_1)
            .child(kit::bro_logo(px(32.), cx))
            .child(toggle_button)
            .into_any_element()
    } else {
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(kit::SPACE_2)
            .px(kit::SPACE_2)
            .py(kit::SPACE_2)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .min_w_0()
                    .child(kit::bro_logo(px(32.), cx))
                    .child(heading_el),
            )
            .child(toggle_button)
            .into_any_element()
    }
}

pub(super) fn render_sidebar(
    props: SidebarProps<'_>,
    window: &mut Window,
    cx: &mut Context<MainWindow>,
) -> impl IntoElement {
    let (mac_sidebar_drag, drag_strip) = sidebar_drag_strip(props.host, props.mode, window);
    let theme = cx.theme();
    let locale = i18n::locale(cx);
    let rail = props.mode == SidebarMode::Rail;
    let toggle_button = sidebar_toggle_button(
        props.mode,
        props.sidebar_toggle_focus,
        props.on_toggle_sidebar.clone(),
        locale,
    );
    let brand_header = sidebar_brand_header(
        heading("sidebar-brand", "BroScribe").into_any_element(),
        rail,
        toggle_button,
        cx,
    );

    let main_rows =
        (0..=SidebarPlace::People as usize).map(|index| nav_row(index, &props, rail, cx));
    let capture_rows = (SidebarPlace::Live as usize..=SidebarPlace::Dictation as usize)
        .map(|index| nav_row(index, &props, rail, cx));

    let settings_label = i18n::t_in(locale, Key::NavSettings);
    let settings_name = props.postponed_update.as_deref().map_or_else(
        || settings_label.to_owned(),
        |version| {
            let update = i18n::fmt_in(locale, Key::UpdateBannerAvailable, &[("version", version)]);
            format!("{settings_label} · {update}")
        },
    );
    let on_settings = props.on_open_settings.clone();
    let settings_button = Button::new("nav-settings")
        .tab_stop(true)
        .flex_none()
        .accessibility_label(settings_name.clone())
        .ghost()
        .when(rail, |btn| btn.justify_center().px(kit::SPACE_1))
        .when(rail || props.postponed_update.is_some(), |btn| {
            btn.tooltip_with_action(settings_name, &crate::menu::OpenSettings, None)
        })
        .when(!rail, |btn| btn.justify_start().px(kit::SPACE_2))
        .child(
            div()
                .flex()
                .w_full()
                .items_center()
                .when(rail, |row| row.justify_center())
                .when(!rail, |row| row.gap(kit::SPACE_2))
                .text_role(TextRole::Label)
                .child(
                    div()
                        .flex_none()
                        .debug_selector(|| "nav-settings-icon".into())
                        .relative()
                        .when(props.postponed_update.is_some(), |icon| {
                            icon.child(
                                status_dot(theme.primary)
                                    .debug_selector(|| "nav-settings-update-dot".into())
                                    .absolute()
                                    .top_0()
                                    .right_0(),
                            )
                        })
                        .child(icons::icon(icons::SETTINGS).text_color(theme.muted_foreground)),
                )
                .when(!rail, |row| row.child(settings_label)),
        )
        .on_click(move |_, window, cx| on_settings(window, cx));

    let finish_setup = props.setup_progress.map(|completed| {
        let completed_text = completed.to_string();
        let total_text = setup::ESSENTIAL_SETUP_COUNT.to_string();
        let finish_label = i18n::t_in(locale, Key::ShellSetupFinish);
        let progress_short = i18n::fmt_in(
            locale,
            Key::ShellSetupProgressShort,
            &[("completed", &completed_text), ("total", &total_text)],
        );
        let a11y_label = i18n::fmt_in(
            locale,
            Key::ShellSetupFinishWithProgress,
            &[("completed", &completed_text), ("total", &total_text)],
        );
        let on_setup = props.on_open_setup.clone();
        Button::new("finish-setup")
            .tab_stop(true)
            .flex_none()
            .accessibility_label(a11y_label.clone())
            .ghost()
            .when(rail, |btn| {
                btn.justify_center().px(kit::SPACE_1).tooltip(a11y_label)
            })
            .when(!rail, |btn| {
                btn.h_auto()
                    .min_h(kit::CONTROL_MD)
                    .py(kit::SPACE_1)
                    .justify_start()
                    .px(kit::SPACE_2)
            })
            .child(
                div()
                    .flex()
                    .w_full()
                    .items_center()
                    .when(rail, |row| row.justify_center())
                    .when(!rail, |row| row.gap(kit::SPACE_2))
                    .text_role(TextRole::Label)
                    .child(
                        div()
                            .flex_none()
                            .debug_selector(|| "finish-setup-icon".into())
                            .child(
                                icons::icon(icons::SETUP_PROGRESS)
                                    .text_color(brand::brand(cx).accent_ink),
                            ),
                    )
                    .when(!rail, |row| {
                        row.child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .whitespace_normal()
                                .child(finish_label),
                        )
                        .child(tabular(
                            div()
                                .text_role(TextRole::Caption)
                                .text_color(theme.muted_foreground)
                                .child(progress_short),
                        ))
                    }),
            )
            .on_click(move |_, window, cx| on_setup(window, cx))
    });

    let scroll = kit::scroll_y("sidebar")
        .debug_selector(|| "main-sidebar".into())
        .role(Role::Navigation)
        .aria_label(i18n::t_in(locale, Key::ShellSidebarAria))
        .track_focus(props.sidebar_focus)
        .tab_index(1)
        .tab_group()
        .capture_key_down(cx.listener(MainWindow::sidebar_key))
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .gap(kit::SPACE_2)
        .px(kit::SPACE_2)
        .pb(kit::SPACE_2)
        .when(!mac_sidebar_drag, |el| el.pt(kit::SPACE_2))
        .child(brand_header)
        .child(props.record_slot.clone())
        .child(
            div()
                .id("sidebar-sections")
                .role(Role::List)
                .aria_label(i18n::t_in(locale, Key::ShellSidebarMainSectionsAria))
                .set_size(SidebarPlace::ALL.len())
                .flex()
                .flex_col()
                .flex_none()
                .gap(kit::SPACE_HALF)
                .children(main_rows)
                .child(section_divider(
                    "sidebar-section-capture",
                    (!rail).then(|| i18n::t_in(locale, Key::ShellSidebarSectionCapture)),
                    cx,
                ))
                .children(capture_rows)
                .child(section_divider(
                    "sidebar-section-system",
                    (!rail).then(|| i18n::t_in(locale, Key::ShellSidebarSectionSystem)),
                    cx,
                ))
                .child(props.activity.clone()),
        )
        .child(div().flex_1())
        .children(finish_setup)
        .child(settings_button)
        .child(div().flex_none().h(kit::SPACE_1));

    div()
        .flex()
        .flex_col()
        .w_full()
        .h_full()
        .bg(theme.sidebar)
        .when(props.overlay, |el| {
            el.border_r_1().border_color(theme.sidebar_border)
        })
        .when_some(drag_strip, |el, strip| el.child(strip))
        .child(scroll)
}

pub(super) fn settings_sidebar_child_index(page: SettingsPage) -> usize {
    let mut child_index = 0usize;
    for (group_index, group) in SettingsPage::GROUPS.iter().enumerate() {
        if group_index > 0 {
            child_index += 1;
        }
        for item in *group {
            if *item == page {
                return child_index;
            }
            child_index += 1;
        }
    }
    0
}

pub(super) fn render_settings_sidebar(
    props: SettingsSidebarProps<'_>,
    window: &mut Window,
    cx: &mut Context<MainWindow>,
) -> impl IntoElement {
    let (mac_sidebar_drag, drag_strip) = sidebar_drag_strip(props.host, props.mode, window);
    let theme = cx.theme();
    let locale = i18n::locale(cx);
    let rail = props.mode == SidebarMode::Rail;
    let toggle_button = sidebar_toggle_button(
        props.mode,
        props.sidebar_toggle_focus,
        props.on_toggle_sidebar.clone(),
        locale,
    );
    let settings_title = i18n::t_in(locale, Key::SettingsTitle);
    let brand_header = sidebar_brand_header(
        heading("settings-sidebar-brand", settings_title).into_any_element(),
        rail,
        toggle_button,
        cx,
    );
    let search = (!rail).then(|| {
        let label = i18n::t_in(locale, Key::SettingsSearch);
        // The picker fills its parent, so its height comes from here.
        div().flex_none().w_full().child(
            Picker::shared(
                "settings-search",
                label,
                settings::search_options(locale),
                "",
                cx,
                |this: &mut MainWindow, result, window, cx| {
                    this.open_settings_result(result, window, cx)
                },
            )
            .placeholder(label),
        )
    });
    let list_focused = props.list_focus.is_focused(window);
    let on_select_key = props.on_select_page.clone();
    let list_scroll = props.list_scroll.clone();
    let selected = props.selected;

    let mut page_index = 0usize;
    let mut rows: Vec<AnyElement> = Vec::with_capacity(SettingsPage::ALL.len() + 2);
    for (group_index, group) in SettingsPage::GROUPS.iter().enumerate() {
        if group_index > 0 {
            rows.push(section_divider(
                match group_index {
                    1 => "settings-sidebar-group-1",
                    _ => "settings-sidebar-group-2",
                },
                None,
                cx,
            ));
        }
        for &item in *group {
            let index = page_index;
            page_index += 1;
            let is_selected = item == selected;
            let item_title = item.title_in(locale);
            let on_select = props.on_select_page.clone();
            let row = div()
                .id(("settings-page", index))
                .debug_selector(move || format!("settings-page-{index}"))
                .role(Role::ListBoxOption)
                .aria_label(item_title)
                .in_set(index, SettingsPage::ALL.len())
                .aria_selected(is_selected)
                .flex_none()
                .w_full()
                .min_w_0()
                .min_h(kit::CONTROL_MD)
                .py(kit::SPACE_1)
                .flex()
                .items_center()
                .text_role(TextRole::Label)
                .when(rail, |row| {
                    row.px(kit::SPACE_1)
                        .justify_center()
                        .tooltip(kit::title_tooltip(item_title))
                })
                .when(!rail, |row| row.px(kit::SPACE_2).gap(kit::SPACE_2))
                .on_click({
                    let close_overlay = props.overlay;
                    move |_, window, cx| {
                        on_select(item, close_overlay, window, cx);
                    }
                })
                .child(
                    icons::icon(icons::settings_page_icon(item))
                        .text_color(kit::sidebar_icon_colour(is_selected, cx)),
                )
                .when(!rail, |row| {
                    row.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .child(item_title),
                    )
                });
            rows.push(
                kit::sidebar_item(row, is_selected, list_focused && is_selected, cx)
                    .when(is_selected, |row| row.aria_active_descendant())
                    .into_any_element(),
            );
        }
    }

    let pages_scroll = kit::scroll_y("settings-sidebar-pages")
        .track_scroll(props.list_scroll)
        .debug_selector(|| "settings-sidebar-pages".into())
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .gap(kit::SPACE_HALF)
        .children(rows);

    let pages_owner = div()
        .id("settings-sidebar-owner")
        .debug_selector(|| "settings-sidebar-owner".into())
        .role(Role::ListBox)
        .aria_label(i18n::t_in(locale, Key::SettingsPanesAria))
        .aria_description(i18n::t_in(locale, Key::SettingsSavingHelp))
        .set_size(SettingsPage::ALL.len())
        .track_focus(&props.list_focus.clone().tab_index(0).tab_stop(true))
        .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
            if event.keystroke.modifiers.modified() {
                return;
            }
            let pages = &SettingsPage::ALL;
            let current = pages
                .iter()
                .position(|item| *item == selected)
                .unwrap_or_default();
            let (next, focus_content) = match event.keystroke.key.as_str() {
                "up" => (current.saturating_sub(1), false),
                "down" => ((current + 1).min(pages.len() - 1), false),
                "home" => (0, false),
                "end" => (pages.len() - 1, false),
                "enter" | "space" => (current, true),
                _ => return,
            };
            let target = pages[next];
            if on_select_key(target, focus_content, window, cx) {
                let scroll = list_scroll.clone();
                let child = settings_sidebar_child_index(target);
                window.on_next_frame(move |_, _| scroll.scroll_to_item(child));
            }
            cx.stop_propagation();
        })
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .child(pages_scroll);

    let back_label = i18n::t_in(locale, Key::SettingsBackToApp);
    let back_shortcut = i18n::t_in(locale, Key::SettingsBackToAppShortcut);
    let on_back = props.on_back_to_app.clone();
    let back_button = Button::new("settings-back-to-app")
        .tab_stop(true)
        .flex_none()
        .accessibility_label(back_label)
        .ghost()
        .when(rail, |btn| {
            btn.justify_center().px(kit::SPACE_1).tooltip(back_label)
        })
        .when(!rail, |btn| btn.justify_start().px(kit::SPACE_2))
        .child(
            div()
                .flex()
                .w_full()
                .items_center()
                .when(rail, |row| row.justify_center())
                .when(!rail, |row| row.gap(kit::SPACE_2))
                .text_role(TextRole::Label)
                .child(icons::icon(icons::MOVE_EARLIER).text_color(theme.muted_foreground))
                .when(!rail, |row| {
                    row.child(div().flex_1().min_w_0().child(back_label)).child(
                        div()
                            .px(kit::SPACE_1)
                            .py(rems(0.125))
                            .rounded(kit::RADIUS_CONTROL)
                            .bg(theme.muted)
                            .text_role(TextRole::Caption)
                            .text_color(theme.muted_foreground)
                            .child(back_shortcut),
                    )
                }),
        )
        .on_click(move |_, window, cx| on_back(window, cx));

    let inner = div()
        .id("settings-main-sidebar")
        .debug_selector(|| "settings-main-sidebar".into())
        .role(Role::Navigation)
        .aria_label(i18n::t_in(locale, Key::SettingsLandmarkAria))
        .track_focus(props.sidebar_focus)
        .tab_index(1)
        .tab_group()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .w_full()
        .gap(kit::SPACE_2)
        .px(kit::SPACE_2)
        .pb(kit::SPACE_2)
        .when(!mac_sidebar_drag, |el| el.pt(kit::SPACE_2))
        .child(brand_header)
        .children(search)
        .child(pages_owner)
        .child(section_divider("settings-sidebar-footer-divider", None, cx))
        .child(back_button)
        .child(div().flex_none().h(kit::SPACE_1));

    div()
        .flex()
        .flex_col()
        .w_full()
        .h_full()
        .bg(theme.sidebar)
        .when(props.overlay, |el| {
            el.border_r_1().border_color(theme.sidebar_border)
        })
        .when_some(drag_strip, |el, strip| el.child(strip))
        .child(inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use broscribe_core::MeetingId;

    #[test]
    fn sidebar_mode_resolves_wide_narrow_overlay_hidden_and_identify() {
        assert_eq!(
            SidebarMode::resolve(SIDEBAR_FULL_BREAKPOINT, true, false, true),
            (SidebarMode::Full, false)
        );
        assert_eq!(
            SidebarMode::resolve(64.9, true, false, true),
            (SidebarMode::Rail, false)
        );
        assert_eq!(
            SidebarMode::resolve(64.9, true, true, true),
            (SidebarMode::Full, true)
        );
        assert_eq!(
            SidebarMode::resolve(64.9, false, false, true),
            (SidebarMode::Hidden, false)
        );
        assert_eq!(
            SidebarMode::resolve(80.0, false, true, true),
            (SidebarMode::Hidden, false)
        );
        assert_eq!(
            SidebarMode::resolve(80.0, true, false, false),
            (SidebarMode::Hidden, false)
        );
        assert!(sidebar_hosts_inline(SidebarMode::Full, false));
        assert!(!sidebar_hosts_inline(SidebarMode::Full, true));
        assert!(!sidebar_hosts_inline(SidebarMode::Rail, false));
        assert!(!sidebar_hosts_inline(SidebarMode::Hidden, false));
    }

    #[test]
    fn sidebar_place_covers_all_nine_destinations_and_keeps_search_unselected() {
        assert_eq!(SidebarPlace::ALL.len(), 9);
        for (idx, place) in SidebarPlace::ALL.iter().enumerate() {
            assert_eq!(SidebarPlace::for_route(&place.route()), Some(idx));
            assert_eq!(place.action().is_some(), *place != SidebarPlace::Import);
        }
        assert_eq!(
            SidebarPlace::for_route(&Route::meeting(MeetingId::random())),
            Some(SidebarPlace::Meetings as usize)
        );
        assert_eq!(
            SidebarPlace::for_route(&Route::Identify {
                meeting: Some(MeetingId::random()),
            }),
            Some(SidebarPlace::Review as usize)
        );
        assert_eq!(
            SidebarPlace::for_route(&Route::Search {
                query: "orbit".into(),
            }),
            None
        );
    }
}
