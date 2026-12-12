//! Primary navigation rail and sidebar chrome (design §4).

use std::rc::Rc;

use broscribe_platform::HostPlatform;
use gpui::component::ActiveTheme as _;
use gpui::component::button::ButtonVariants as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Pixels, Rems, Render, Role, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled as _, Subscription, Window, div, px, rems,
};

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::state::{AppState, Route};
use crate::ui::brand;
use crate::ui::chrome;
use crate::ui::icons;
use crate::ui::kit::{self, Button, InSet as _, SetSize as _};
use crate::ui::type_scale::{TextRole, TextRoleExt as _, tabular};
use crate::ui::{MainWindow, heading, text_line};
use crate::views::activity::{ActivityCounts, counts_for, summary_text};
use crate::views::import_sheet::ImportRuns;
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
pub(super) enum SidebarPlace {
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

/// K40-safe leaf view for the sidebar's System > Activity navigation row.
/// Observes activity counts directly so job progress churn never repaints
/// [`MainWindow`] or sibling surfaces.
pub(super) struct SidebarActivity {
    state: Entity<AppState>,
    imports: Entity<ImportRuns>,
    counts: ActivityCounts,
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
        let (feed, counts, selected) = {
            let app = state.read(cx);
            let counts = counts_for(app, imports.read(cx), cx);
            let selected =
                SidebarPlace::for_route(app.route()) == Some(SidebarPlace::Activity as usize);
            (app.activity().clone(), counts, selected)
        };
        let sync = |this: &mut Self, cx: &mut Context<Self>| {
            let app = this.state.read(cx);
            let next_counts = counts_for(app, this.imports.read(cx), cx);
            let next_selected =
                SidebarPlace::for_route(app.route()) == Some(SidebarPlace::Activity as usize);
            if next_counts != this.counts || next_selected != this.selected {
                this.counts = next_counts;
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
            imports,
            counts,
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
        let counts = self.counts;
        let (summary, _) = summary_text(counts);
        let label = i18n::t_in(locale, Key::NavActivity);
        let spoken: SharedString = if summary.is_empty() {
            label.into()
        } else {
            i18n::fmt_in(locale, Key::NavActivityWithStatus, &[("status", &summary)]).into()
        };
        let total = counts.total();
        let dot_colour = if counts.failed > 0 {
            Some(theme.danger)
        } else if counts.needs_attention() > 0 {
            Some(brand::brand(cx).badge)
        } else if counts.running + counts.waiting > 0 {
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
                el.child(status_dot(colour).absolute().top(px(6.)).right(px(6.)))
            })
            .tooltip(kit::title_tooltip(spoken))
        } else {
            row.child(div().flex_1().min_w_0().whitespace_normal().child(label))
                .when(total > 0, |el| {
                    let text = total.to_string();
                    let badge = if counts.failed > 0 {
                        let danger = theme.danger;
                        kit::badge(kit::BadgeTone::Neutral, text, cx)
                            .bg(theme.background)
                            .border_color(danger)
                            .text_color(danger)
                    } else if counts.needs_attention() > 0 {
                        kit::badge(kit::BadgeTone::Attention, text, cx)
                    } else {
                        kit::badge(kit::BadgeTone::Neutral, text, cx)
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

fn section_divider(title: Option<&'static str>, cx: &App) -> Div {
    let theme = cx.theme();
    match title {
        Some(title) => div()
            .pt(kit::SPACE_2)
            .pb(kit::SPACE_HALF)
            .px(kit::SPACE_2)
            .text_role(TextRole::Caption)
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(title),
        None => div()
            .mx(kit::SPACE_2)
            .my(kit::SPACE_1)
            .h(rems(0.0625))
            .bg(theme.sidebar_border),
    }
}

fn nav_row(
    index: usize,
    props: &SidebarProps<'_>,
    rail: bool,
    _window: &Window,
    cx: &App,
) -> AnyElement {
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
            .id(match place {
                SidebarPlace::Today => "nav-today",
                SidebarPlace::Meetings => "nav-meetings",
                SidebarPlace::Review => "nav-review",
                SidebarPlace::Actions => "nav-actions",
                SidebarPlace::People => "nav-people",
                SidebarPlace::Live => "nav-live",
                SidebarPlace::Import => "nav-import",
                SidebarPlace::Dictation => "nav-dictation",
                SidebarPlace::Activity => "nav-activity",
            })
            .debug_selector(move || {
                match place {
                    SidebarPlace::Today => "nav-today",
                    SidebarPlace::Meetings => "nav-meetings",
                    SidebarPlace::Review => "nav-review",
                    SidebarPlace::Actions => "nav-actions",
                    SidebarPlace::People => "nav-people",
                    SidebarPlace::Live => "nav-live",
                    SidebarPlace::Import => "nav-import",
                    SidebarPlace::Dictation => "nav-dictation",
                    SidebarPlace::Activity => "nav-activity",
                }
                .into()
            }),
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
            .debug_selector(move || {
                match place {
                    SidebarPlace::Today => "nav-today-icon",
                    SidebarPlace::Meetings => "nav-meetings-icon",
                    SidebarPlace::Review => "nav-review-icon",
                    SidebarPlace::Actions => "nav-actions-icon",
                    SidebarPlace::People => "nav-people-icon",
                    SidebarPlace::Live => "nav-live-icon",
                    SidebarPlace::Import => "nav-import-icon",
                    SidebarPlace::Dictation => "nav-dictation-icon",
                    SidebarPlace::Activity => "nav-activity-icon",
                }
                .into()
            })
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

pub(super) fn render_sidebar(
    props: SidebarProps<'_>,
    window: &mut Window,
    cx: &mut Context<MainWindow>,
) -> impl IntoElement {
    let mac_sidebar_drag = props.host == HostPlatform::MacOs
        && !window.is_fullscreen()
        && props.mode != SidebarMode::Hidden;
    let drag_strip = mac_sidebar_drag.then(|| {
        chrome::window_drag_strip("sidebar-drag-strip", sidebar_drag_strip_height(window))
    });
    let theme = cx.theme();
    let locale = i18n::locale(cx);
    let rail = props.mode == SidebarMode::Rail;
    let toggle_label = i18n::t_in(
        locale,
        if props.mode == SidebarMode::Full {
            Key::ShellSidebarHide
        } else {
            Key::ShellSidebarShow
        },
    );
    let on_toggle = props.on_toggle_sidebar.clone();
    let toggle_button = Button::new("toggle-sidebar")
        .track_focus(props.sidebar_toggle_focus)
        .icon(icons::SIDEBAR)
        .accessibility_label(toggle_label)
        .tooltip_with_action(
            toggle_label,
            &crate::menu::ToggleSidebar,
            Some("BroScribeMain"),
        )
        .ghost()
        .on_click(move |_, window, cx| on_toggle(window, cx));

    let brand_header = if rail {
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
                    .child(heading("sidebar-brand", "BroScribe")),
            )
            .child(toggle_button)
            .into_any_element()
    };

    let main_rows =
        (0..=SidebarPlace::People as usize).map(|index| nav_row(index, &props, rail, window, cx));
    let capture_rows = (SidebarPlace::Live as usize..=SidebarPlace::Dictation as usize)
        .map(|index| nav_row(index, &props, rail, window, cx));

    let settings_label = i18n::t_in(locale, Key::NavSettings);
    let on_settings = props.on_open_settings.clone();
    let settings_button = Button::new("nav-settings")
        .tab_stop(true)
        .flex_none()
        .accessibility_label(settings_label)
        .ghost()
        .when(rail, |btn| {
            btn.justify_center().px(kit::SPACE_1).tooltip_with_action(
                settings_label,
                &crate::menu::OpenSettings,
                None,
            )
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
                        .child(icons::icon(icons::SETTINGS).text_color(theme.muted_foreground)),
                )
                .when(!rail, |row| {
                    row.child(text_line("nav-settings-text", Role::Label, settings_label))
                }),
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
                                .child(text_line("finish-setup-text", Role::Label, finish_label)),
                        )
                        .child(tabular(
                            text_line("finish-setup-progress", Role::Label, progress_short)
                                .text_role(TextRole::Caption)
                                .text_color(theme.muted_foreground),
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
                    (!rail).then(|| i18n::t_in(locale, Key::ShellSidebarSectionCapture)),
                    cx,
                ))
                .children(capture_rows)
                .child(section_divider(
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
