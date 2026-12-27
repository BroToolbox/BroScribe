//! D31 Activity page layout, SHL-F85 worker banner, accessible announcements and row actions.

use std::rc::Rc;

use broscribe_core::activity::{
    ActivityConfirmation, ActivityItem, ActivityKind, ActivityState, ActivityVerb,
};
use chrono::{DateTime, FixedOffset};
use gpui::component::button::ButtonVariants as _;
use gpui::component::{ActiveTheme as _, Sizable as _};
use gpui::prelude::FluentBuilder as _;
use gpui::{
    AnyElement, App, Context, Div, ElementId, FontWeight, InteractiveElement as _, IntoElement,
    KeyDownEvent, ListState, ParentElement, Pixels, Role, StatefulInteractiveElement as _, Styled,
    Window, div, point, rems,
};

use crate::i18n::{self, Key, Locale, PluralKey};
use crate::jobs::activity::CommandStatus;
use crate::jobs::{WorkerNotice, WorkerState};
use crate::ui::kit::Button;
use crate::ui::type_scale::{TextRole, TextRoleExt as _, tabular};
use crate::ui::{brand, format, icons, kit, text_line};

use super::actions::Operation;
use super::model::{self, ActivityGroup, ActivitySummary, ButtonIdKind, Row, SemanticText};
use super::{ActivityController, CleanupDismissKind, CopiedTarget};

#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ActivityCounts {
    pub failed: usize,
    pub partial: usize,
    pub confirmations: usize,
    pub running: usize,
    pub waiting: usize,
}

#[cfg(test)]
impl ActivityCounts {
    pub(super) fn from_items<'a>(items: impl IntoIterator<Item = &'a ActivityItem>) -> Self {
        let mut counts = Self::default();
        for item in items {
            match item.state {
                ActivityState::Failed if foreign_removal_needs_attention(item) => {
                    counts.partial += 1;
                }
                ActivityState::Failed => counts.failed += 1,
                ActivityState::DoneWithProblems => counts.partial += 1,
                ActivityState::Queued if is_confirmation(item) => counts.confirmations += 1,
                ActivityState::Queued => counts.waiting += 1,
                ActivityState::Running => counts.running += 1,
                ActivityState::Stopped | ActivityState::DoneRecently => {}
            }
        }
        counts
    }

    pub(super) fn from_rows(rows: &[Row]) -> Self {
        Self::from_items(rows.iter().map(|row| &row.item))
    }

    pub fn needs_attention(self) -> usize {
        self.partial + self.confirmations
    }

    pub fn total(self) -> usize {
        self.failed + self.partial + self.confirmations + self.running + self.waiting
    }
}

pub(super) fn is_confirmation(item: &ActivityItem) -> bool {
    item.confirmation.is_some()
}

/// Shared localized summary subtitle used by BOTH `ActivityPage` (`activity-counts`)
/// and `SidebarActivity` (label & tooltip).
pub(crate) fn summary_text_in(summary: ActivitySummary, locale: Locale) -> String {
    [
        (summary.needs_you_count, PluralKey::ActivitySummaryNeedsYou),
        (
            summary.in_progress_count,
            PluralKey::ActivitySummaryInProgress,
        ),
        (summary.queued_count, PluralKey::ActivitySummaryQueued),
    ]
    .into_iter()
    .filter(|(count, _)| *count != 0)
    .map(|(count, key)| i18n::plural_in(locale, key, count as u64))
    .collect::<Vec<_>>()
    .join(" · ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum AnnouncementKind {
    Alert,
    Status,
}

fn announcement_label(row: &Row) -> SemanticText {
    row.announcement_label
        .clone()
        .unwrap_or_else(|| SemanticText::Raw(row.item.label.clone()))
}

/// Locale-independent announcement key cached by [`super::ActivityAnnouncements`].
/// Progress percentage ticks and lazy `ModelDisplayNames` resolution leave this
/// key unchanged so they never re-announce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AnnouncementKey {
    Failed {
        is_cleanup: bool,
        label: SemanticText,
        subject: Option<SemanticText>,
        detail: SemanticText,
    },
    DoneWithProblems {
        label: SemanticText,
    },
    Running {
        label: SemanticText,
        detail: Option<SemanticText>,
    },
    Confirmation {
        label: SemanticText,
        subject: Option<SemanticText>,
        detail: SemanticText,
    },
}

fn announcement_subject(item: &ActivityItem) -> Option<SemanticText> {
    // Cleanup embeds the recording name in its detail already.
    if item.meeting.is_none() && item.id.starts_with(model::CLEANUP_ROW) {
        return None;
    }
    model::generated_title(item)
        .map(SemanticText::Generated)
        .or_else(|| {
            item.meeting
                .as_ref()
                .map(|m| SemanticText::Raw(m.title.clone()))
        })
}

pub(super) fn announcement_key(row: &Row) -> Option<(String, AnnouncementKind, AnnouncementKey)> {
    let item = &row.item;
    let (kind, key) = match item.state {
        ActivityState::Failed => {
            let is_cleanup = item.id.starts_with(model::CLEANUP_ROW);
            let subject = announcement_subject(item).or_else(|| {
                item.target
                    .as_ref()
                    .filter(|_| !is_cleanup)
                    .cloned()
                    .map(SemanticText::Raw)
            });
            (
                AnnouncementKind::Alert,
                AnnouncementKey::Failed {
                    is_cleanup,
                    label: announcement_label(row),
                    subject,
                    detail: row.announcement_failure_detail.clone(),
                },
            )
        }
        ActivityState::DoneWithProblems => (
            AnnouncementKind::Status,
            AnnouncementKey::DoneWithProblems {
                label: announcement_label(row),
            },
        ),
        ActivityState::Running => (
            AnnouncementKind::Status,
            AnnouncementKey::Running {
                label: announcement_label(row),
                detail: row.announcement_detail.clone(),
            },
        ),
        ActivityState::Queued if is_confirmation(item) => (
            AnnouncementKind::Status,
            AnnouncementKey::Confirmation {
                label: announcement_label(row),
                subject: announcement_subject(item),
                detail: row.announcement_failure_detail.clone(),
            },
        ),
        _ => return None,
    };
    Some((item.id.clone(), kind, key))
}

pub(super) fn announcement_keys(rows: &[Row]) -> Vec<(String, AnnouncementKind, AnnouncementKey)> {
    rows.iter().filter_map(announcement_key).collect()
}

pub(super) fn format_announcement(key: &AnnouncementKey, locale: Locale) -> String {
    match key {
        AnnouncementKey::Failed {
            is_cleanup,
            label,
            subject,
            detail,
        } => {
            let label = label.resolve(locale);
            let detail_text = detail.resolve(locale);
            let subject = subject.as_ref().map(|subject| subject.resolve(locale));
            if *is_cleanup {
                return format_subject_detail(&label, subject.as_deref(), &detail_text, locale);
            }
            if detail_text.is_empty() {
                match subject.as_deref() {
                    Some(subject) => i18n::fmt_in(
                        locale,
                        Key::ActivityAnnouncementFailedSubject,
                        &[("label", &label), ("subject", subject)],
                    ),
                    None => i18n::fmt_in(
                        locale,
                        Key::ActivityAnnouncementFailedPlain,
                        &[("label", &label)],
                    ),
                }
            } else if detail.includes_failure_heading() {
                detail_text
            } else {
                format_subject_detail(&label, subject.as_deref(), &detail_text, locale)
            }
        }
        AnnouncementKey::DoneWithProblems { label } => label.resolve(locale),
        AnnouncementKey::Running { label, detail } => {
            let label = label.resolve(locale);
            match detail.as_ref().map(|text| text.resolve(locale)).as_deref() {
                Some(detail) if !detail.is_empty() => i18n::fmt_in(
                    locale,
                    Key::ActivityAnnouncementRunningDetail,
                    &[("label", &label), ("detail", detail)],
                ),
                _ => label,
            }
        }
        AnnouncementKey::Confirmation {
            label,
            subject,
            detail,
        } => format_subject_detail(
            &label.resolve(locale),
            subject.as_ref().map(|s| s.resolve(locale)).as_deref(),
            &detail.resolve(locale),
            locale,
        ),
    }
}

fn format_subject_detail(
    label: &str,
    subject: Option<&str>,
    detail: &str,
    locale: Locale,
) -> String {
    match subject {
        Some(subject) => i18n::fmt_in(
            locale,
            Key::ActivityAnnouncementFailedSubjectDetail,
            &[("label", label), ("subject", subject), ("detail", detail)],
        ),
        None => i18n::fmt_in(
            locale,
            Key::ActivityAnnouncementFailedPlainDetail,
            &[("label", label), ("detail", detail)],
        ),
    }
}

pub(super) fn foreign_removal_needs_attention(item: &ActivityItem) -> bool {
    item.state == ActivityState::Failed
        && item
            .actions
            .iter()
            .any(|action| action.dismisses_foreign_cleanup())
        && !item
            .actions
            .iter()
            .any(|action| action.verb == ActivityVerb::Retry)
}

pub(crate) fn pending_removal_words_in(
    item: &ActivityItem,
    target_name: Option<&str>,
    locale: Locale,
) -> String {
    let generated = model::generated_title(item);
    let meeting = item
        .meeting
        .as_ref()
        .and_then(|_| announcement_subject(item))
        .map(|s| s.resolve(locale));
    format_subject_detail(
        &super::pending_removal_label_in(item, locale),
        meeting.as_deref(),
        &super::cleanup::detail_in(&item.progress.words, target_name, generated, locale),
        locale,
    )
}

pub(crate) fn pending_removal_title_in(
    item: &ActivityItem,
    target_name: Option<&str>,
    locale: Locale,
) -> String {
    let generated = model::generated_title(item).map(|t| model::generated_title_in(t, locale));
    let name = generated
        .as_deref()
        .or(target_name)
        .or_else(|| item.meeting.as_ref().map(|meeting| meeting.title.as_str()));
    let label = super::pending_removal_label_in(item, locale);
    match name {
        Some(name) => format!("{label} · {name}"),
        None => label,
    }
}

pub(crate) fn cleanup_dismiss_kind(item: &ActivityItem) -> CleanupDismissKind {
    if item.actions.iter().any(|action| action.keeps_discard()) {
        CleanupDismissKind::KeepRecording
    } else if item
        .actions
        .iter()
        .any(|action| action.verb == ActivityVerb::Retry)
    {
        CleanupDismissKind::Legacy
    } else {
        CleanupDismissKind::Foreign
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum ActivityListKey {
    Empty,
    GroupHeader(ActivityGroup),
    WorkerUnavailable,
    Job(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct JobRowState {
    pub divided: bool,
    pub command: Option<CommandStatus>,
    pub has_folder: bool,
    pub has_details: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ActivityListItem {
    Empty,
    GroupHeader {
        group: ActivityGroup,
        title: &'static str,
        count: usize,
        heading_a11y: String,
    },
    WorkerUnavailable(WorkerNotice),
    Job {
        row_ix: usize,
        state: JobRowState,
    },
}

fn scroll_list_on_key(list: &ListState, event: &KeyDownEvent, window: &mut Window) -> bool {
    if event.keystroke.modifiers != gpui::Modifiers::default() {
        return false;
    }
    let page = list.viewport_bounds().size.height;
    let step = match event.keystroke.key.as_str() {
        "pageup" => page,
        "pagedown" => -page,
        _ => return false,
    };
    let offset = list.scroll_px_offset_for_scrollbar();
    let max_y = list.max_offset_for_scrollbar().y;
    list.set_offset_from_scrollbar(point(
        offset.x,
        (offset.y + step).clamp(-max_y, Pixels::ZERO),
    ));
    window.refresh();
    true
}

pub(super) fn render_list_item(
    view: &ActivityController,
    index: usize,
    locale: Locale,
    cx: &Context<ActivityController>,
) -> AnyElement {
    match view.list_items.get(index) {
        Some(ActivityListItem::Empty) => render_empty_state(locale, cx).into_any_element(),
        Some(ActivityListItem::GroupHeader {
            group,
            title,
            count,
            heading_a11y,
        }) => group_band_header(*group, title, *count, heading_a11y.clone(), cx).into_any_element(),
        Some(ActivityListItem::WorkerUnavailable(notice)) => div()
            .id("activity-worker-unavailable")
            .role(Role::ListItem)
            .aria_label(worker_banner_text(notice, locale))
            .px(kit::SPACE_6)
            .py(kit::SPACE_3)
            .child(render_worker_banner(view, notice, locale, cx))
            .into_any_element(),
        Some(ActivityListItem::Job { row_ix, state }) => view
            .list_rows
            .get(*row_ix)
            .map(|row| kit::focus_target(job_row(view, row, *state, locale, cx)).into_any_element())
            .unwrap_or_else(|| div().into_any_element()),
        None => div().into_any_element(),
    }
}

pub(super) fn render_page(
    view: &mut ActivityController,
    rows: &Rc<Vec<Row>>,
    cx: &Context<ActivityController>,
) -> AnyElement {
    let locale = i18n::locale(cx);
    let worker = &view.state.read(cx).jobs().worker;
    let worker_notice = WorkerNotice::from_worker_state(worker);
    let summary = ActivitySummary::from_items(rows.iter().map(|r| &r.item), worker);
    let counts = summary_text_in(summary, locale);

    let restarting_notice = match worker_notice.as_ref() {
        Some(notice @ WorkerNotice::Restarting { .. }) => Some(notice.clone()),
        _ => None,
    };
    let unavailable_notice = match worker_notice.as_ref() {
        Some(notice @ WorkerNotice::Unavailable { .. }) => Some(notice.clone()),
        _ => None,
    };
    let has_jobs = !rows.is_empty() || unavailable_notice.is_some();

    let (items, keys, tab_flags) = {
        let feed = view.state.read(cx).activity().read(cx);
        build_list_items(
            rows,
            feed,
            restarting_notice.as_ref(),
            unavailable_notice.as_ref(),
            summary,
            locale,
        )
    };
    view.sync_list_state(rows, items, keys, locale);

    let header = build_page_header(view, restarting_notice.as_ref(), counts, locale, cx);
    let list_state = view.list_state.clone();
    let list_state_for_key = list_state.clone();
    let controller = cx.weak_entity();
    let list_el = kit::virtual_list("activity-page", &list_state, move |index, _, cx| {
        controller
            .update(cx, |view, cx| {
                render_list_item(view, index, i18n::locale(cx), cx)
            })
            .unwrap_or_else(|_| div().into_any_element())
    })
    .tab_items(move |index| tab_flags.get(index).copied().unwrap_or(false))
    .size_full()
    .pr(kit::LIST_SCROLLBAR_GUTTER);

    let body = if has_jobs {
        div()
            .id("activity-jobs")
            .role(Role::List)
            .aria_label(i18n::t_in(locale, Key::ActivityListAria))
            .debug_selector(|| "activity-page".into())
    } else {
        div()
            .id("activity-empty-region")
            .debug_selector(|| "activity-page".into())
    }
    .flex_1()
    .min_h_0()
    .min_w_0()
    .w_full()
    .relative()
    .child(list_el)
    .child(kit::vertical_scrollbar(&list_state));

    div()
        .size_full()
        .min_h_0()
        .flex()
        .flex_col()
        .track_focus(&view.page_focus)
        .on_key_down(move |event, window, cx| {
            if scroll_list_on_key(&list_state_for_key, event, window) {
                cx.stop_propagation();
            }
        })
        .child(header)
        .child(body)
        .into_any_element()
}

fn build_page_header(
    view: &ActivityController,
    restarting_notice: Option<&WorkerNotice>,
    counts: String,
    locale: Locale,
    cx: &Context<ActivityController>,
) -> Div {
    let mut container = div().w_full().min_w_0().flex().flex_col().flex_none();

    // Subtitle bar (MainWindow already renders the localized "Activity" H1 toolbar title).
    let has_counts = !counts.is_empty();
    if has_counts {
        container = container.child(
            div().px(kit::SPACE_6).py(kit::SPACE_3).child(
                tabular(text_line("activity-counts", Role::Label, counts))
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
            ),
        );
    }

    // Transient action feedback strip + copied status live announcement (K43).
    let has_feedback = view.feedback.is_some() || view.feedback_details.is_some();
    if has_feedback {
        container = container.child(
            div()
                .px(kit::SPACE_6)
                .when(!has_counts, |el| el.pt(kit::SPACE_3))
                .pb(kit::SPACE_3)
                .flex()
                .flex_col()
                .gap(kit::SPACE_2)
                .when_some(view.feedback.as_ref(), |panel, feedback| {
                    let (kind, words) = feedback.render_in(locale);
                    panel.child(kit::status_without_wait_clock(
                        "activity-feedback",
                        kind,
                        words,
                        cx,
                    ))
                })
                .when_some(view.feedback_details.clone(), |panel, details| {
                    let is_copied = view.copied_target == Some(CopiedTarget::Feedback);
                    let label = if is_copied {
                        i18n::t_in(locale, Key::ActivityCopied)
                    } else {
                        i18n::t_in(locale, Key::CommonCopyDetails)
                    };
                    panel.child(kit::text_action(
                        "activity-feedback-copy",
                        label,
                        cx,
                        move |controller: &mut ActivityController, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(details.clone()));
                            controller.mark_copied(CopiedTarget::Feedback, cx);
                        },
                    ))
                }),
        );
    }

    if view.copied_target.is_some() {
        container = container.child(
            div()
                .id("activity-copied-status")
                .absolute()
                .size_0()
                .child(text_line(
                    format!("activity-copied-live-{}", view.copied_gen),
                    Role::Status,
                    i18n::t_in(locale, Key::ActivityDetailsCopied),
                )),
        );
    }

    // SHL-F85: `Restarting` renders above groups on Activity ONLY (static Attention, no spinner, uncounted).
    if let Some(notice) = restarting_notice {
        container = container.child(
            div()
                .px(kit::SPACE_6)
                .when(!has_counts && !has_feedback, |el| el.pt(kit::SPACE_3))
                .pb(kit::SPACE_3)
                .child(render_worker_banner(view, notice, locale, cx)),
        );
    }

    container
}

fn job_list_item(
    row_ix: usize,
    row: &Row,
    divided: bool,
    feed: &crate::jobs::activity::ActivityFeed,
) -> ActivityListItem {
    let item = &row.item;
    ActivityListItem::Job {
        row_ix,
        state: JobRowState {
            divided,
            command: feed.command_status(item),
            has_folder: model::reveal_folder_path(feed, item).is_some(),
            has_details: feed.cleanup_details(&item.id).is_some()
                || feed.job_failure_details(&item.id).is_some(),
        },
    }
}

fn build_list_items(
    rows: &[Row],
    feed: &crate::jobs::activity::ActivityFeed,
    restarting_notice: Option<&WorkerNotice>,
    unavailable_notice: Option<&WorkerNotice>,
    summary: ActivitySummary,
    locale: Locale,
) -> (Vec<ActivityListItem>, Vec<ActivityListKey>, Vec<bool>) {
    let mut items = Vec::new();
    let mut keys = Vec::new();
    let mut tab_flags = Vec::new();

    if rows.is_empty() && unavailable_notice.is_none() {
        if restarting_notice.is_none() {
            items.push(ActivityListItem::Empty);
            keys.push(ActivityListKey::Empty);
            tab_flags.push(false);
        }
        return (items, keys, tab_flags);
    }

    // Partition row indices into the 4 D31 priority groups.
    let mut needs_you: Vec<usize> = Vec::new();
    let mut in_progress: Vec<usize> = Vec::new();
    let mut queued: Vec<usize> = Vec::new();
    let mut done_today: Vec<usize> = Vec::new();
    for (ix, row) in rows.iter().enumerate() {
        match ActivityGroup::of(&row.item) {
            ActivityGroup::NeedsYou => needs_you.push(ix),
            ActivityGroup::InProgress => in_progress.push(ix),
            ActivityGroup::Queued => queued.push(ix),
            ActivityGroup::DoneToday => done_today.push(ix),
        }
    }

    let capacity = rows.len() + 5;
    items.reserve(capacity);
    keys.reserve(capacity);
    tab_flags.reserve(capacity);

    if !needs_you.is_empty() || unavailable_notice.is_some() {
        let count = summary.needs_you_count;
        let title = i18n::t_in(locale, Key::ActivityGroupNeedsYou);
        let heading_a11y = group_heading_a11y(title, count, locale);
        items.push(ActivityListItem::GroupHeader {
            group: ActivityGroup::NeedsYou,
            title,
            count,
            heading_a11y,
        });
        keys.push(ActivityListKey::GroupHeader(ActivityGroup::NeedsYou));
        tab_flags.push(false);

        if let Some(notice) = unavailable_notice {
            items.push(ActivityListItem::WorkerUnavailable(notice.clone()));
            keys.push(ActivityListKey::WorkerUnavailable);
            tab_flags.push(true);
        }

        let divided_first = unavailable_notice.is_some();
        for (idx, row_ix) in needs_you.into_iter().enumerate() {
            let row = &rows[row_ix];
            items.push(job_list_item(row_ix, row, divided_first || idx != 0, feed));
            keys.push(ActivityListKey::Job(row.item.id.clone()));
            tab_flags.push(true);
        }
    }

    for (group, heading_key, group_rows) in [
        (
            ActivityGroup::InProgress,
            Key::ActivityGroupInProgress,
            in_progress,
        ),
        (ActivityGroup::Queued, Key::ActivityGroupQueued, queued),
        (
            ActivityGroup::DoneToday,
            Key::ActivityGroupDoneToday,
            done_today,
        ),
    ] {
        if group_rows.is_empty() {
            continue;
        }
        let title = i18n::t_in(locale, heading_key);
        let count = group_rows.len();
        let heading_a11y = group_heading_a11y(title, count, locale);
        items.push(ActivityListItem::GroupHeader {
            group,
            title,
            count,
            heading_a11y,
        });
        keys.push(ActivityListKey::GroupHeader(group));
        tab_flags.push(false);

        for (idx, row_ix) in group_rows.into_iter().enumerate() {
            let row = &rows[row_ix];
            items.push(job_list_item(row_ix, row, idx != 0, feed));
            keys.push(ActivityListKey::Job(row.item.id.clone()));
            tab_flags.push(true);
        }
    }

    (items, keys, tab_flags)
}

fn group_heading_a11y(title: &'static str, count: usize, locale: Locale) -> String {
    let count = count.to_string();
    i18n::fmt_in(
        locale,
        Key::ActivityGroupHeadingA11y,
        &[("title", title), ("count", &count)],
    )
}

fn group_band_header(
    group: ActivityGroup,
    title: &'static str,
    count: usize,
    heading_a11y: String,
    cx: &App,
) -> impl IntoElement {
    let id = model::group_band_id(group);
    let theme = cx.theme();
    let surface = brand::brand(cx).surface_inset;
    div()
        .id(id)
        .w_full()
        .px(kit::SPACE_6)
        .py(kit::SPACE_2)
        .bg(surface)
        .border_t_1()
        .border_b_1()
        .border_color(theme.border)
        .flex()
        .items_center()
        .gap(kit::SPACE_2)
        .child(
            div()
                .id(format!("{id}-title"))
                .role(Role::Heading)
                .aria_level(2)
                .aria_label(heading_a11y)
                .text_role(TextRole::Caption)
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(title),
        )
        .child(
            tabular(div())
                .text_role(TextRole::Caption)
                .text_color(theme.muted_foreground)
                .child(count.to_string()),
        )
}

fn render_empty_state(locale: Locale, cx: &App) -> impl IntoElement {
    let theme = cx.theme();
    div()
        .px(kit::SPACE_6)
        .py(kit::SPACE_8)
        .flex()
        .flex_col()
        .gap(kit::SPACE_1)
        .child(
            text_line(
                "activity-empty",
                Role::Label,
                i18n::t_in(locale, Key::ActivityEmptyTitle),
            )
            .text_role(TextRole::Label)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground),
        )
        .child(
            text_line(
                "activity-empty-body",
                Role::Label,
                i18n::t_in(locale, Key::ActivityEmptyBody),
            )
            .text_role(TextRole::Caption)
            .whitespace_normal()
            .text_color(theme.muted_foreground)
            .max_w(rems(34.)),
        )
}

fn worker_banner_text(notice: &WorkerNotice, locale: Locale) -> String {
    match notice {
        WorkerNotice::Restarting { attempt } => {
            let attempt = attempt.to_string();
            i18n::fmt_in(locale, Key::ShellJobsRestarting, &[("attempt", &attempt)])
        }
        WorkerNotice::Unavailable { crashes } => match crashes {
            Some(crashes) => i18n::plural_in(
                locale,
                PluralKey::ShellJobsUnavailableCrashes,
                u64::from(*crashes),
            ),
            None => i18n::t_in(locale, Key::ShellJobsUnavailableCli).to_owned(),
        },
    }
}

fn render_worker_banner(
    view: &ActivityController,
    notice: &WorkerNotice,
    locale: Locale,
    cx: &Context<ActivityController>,
) -> AnyElement {
    let text = worker_banner_text(notice, locale);
    let (kind, role, retry) = match notice {
        WorkerNotice::Restarting { .. } => (kit::StatusKind::Attention, Role::Status, false),
        WorkerNotice::Unavailable { .. } => (kit::StatusKind::Failed, Role::Alert, true),
    };
    let is_copied = view.copied_target == Some(CopiedTarget::Worker);
    let copy_label = if is_copied {
        i18n::t_in(locale, Key::ActivityCopied)
    } else {
        i18n::t_in(locale, Key::CommonCopyDetails)
    };
    kit::banner("jobs-worker", kind, role, text, cx)
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(kit::SPACE_2)
                .when(retry, |actions| {
                    actions.child(kit::primary(
                        Button::new("jobs-worker-retry")
                            .label(i18n::t_in(locale, Key::CommonTryAgain))
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |state, cx| state.kick_jobs(cx));
                            })),
                        false,
                        cx,
                    ))
                })
                .when(!retry, |actions| {
                    actions.child(
                        Button::new("jobs-worker-diagnostics")
                            .label(i18n::t_in(locale, Key::CommonDiagnostics))
                            .small()
                            .ghost()
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(crate::menu::ShowAbout), cx)
                            }),
                    )
                })
                .child(
                    Button::new("jobs-worker-copy")
                        .label(copy_label)
                        .small()
                        .ghost()
                        .on_click(cx.listener(|this, _, _, cx| {
                            let detail = {
                                let jobs = this.state.read(cx).jobs();
                                match &jobs.worker {
                                    WorkerState::Unavailable { detail, .. } => Some(detail.clone()),
                                    _ => jobs.last_crash.clone(),
                                }
                            };
                            if let Some(detail) = detail {
                                cx.write_to_clipboard(gpui::ClipboardItem::new_string(detail));
                                this.mark_copied(CopiedTarget::Worker, cx);
                            }
                        })),
                ),
        )
        .into_any_element()
}

fn row_icon(item: &ActivityItem) -> gpui::assets::IconName {
    match item.kind {
        ActivityKind::Transcription | ActivityKind::PlaybackPreparation => icons::AUDIO_LINES,
        ActivityKind::Import => icons::IMPORT,
        ActivityKind::Summary | ActivityKind::Template | ActivityKind::Translation => {
            icons::STICKY_NOTE
        }
        ActivityKind::ModelDownload => icons::DOWNLOAD,
        ActivityKind::SpeakerRecheck | ActivityKind::VoiceLearning => icons::PEOPLE,
        ActivityKind::SearchRefresh => icons::SEARCH,
        ActivityKind::Other => icons::ACTIVITY,
    }
}

fn row_icon_colour(item: &ActivityItem, cx: &App) -> gpui::Hsla {
    let theme = cx.theme();
    let colours = brand::brand(cx);
    match item.state {
        ActivityState::Failed if foreign_removal_needs_attention(item) => theme.warning,
        ActivityState::Failed => theme.danger,
        ActivityState::DoneWithProblems => theme.warning,
        ActivityState::Queued if is_confirmation(item) => theme.warning,
        ActivityState::DoneRecently => colours.success,
        ActivityState::Running | ActivityState::Queued | ActivityState::Stopped => {
            theme.muted_foreground
        }
    }
}

fn row_status_badge(item: &ActivityItem, locale: Locale) -> Option<(kit::BadgeTone, &'static str)> {
    match item.state {
        ActivityState::Failed if foreign_removal_needs_attention(item) => Some((
            kit::BadgeTone::Attention,
            i18n::t_in(locale, Key::ActivityBadgeAttention),
        )),
        ActivityState::Failed => Some((
            kit::BadgeTone::Failed,
            i18n::t_in(locale, Key::ActivityBadgeFailed),
        )),
        ActivityState::DoneWithProblems => Some((
            kit::BadgeTone::Attention,
            i18n::t_in(locale, Key::ActivityBadgeAttention),
        )),
        ActivityState::Queued if is_confirmation(item) => Some((
            kit::BadgeTone::Attention,
            i18n::t_in(locale, Key::ActivityBadgeConfirm),
        )),
        _ => None,
    }
}

fn row_status_words(item: &ActivityItem, locale: Locale) -> &'static str {
    match item.state {
        ActivityState::Failed if foreign_removal_needs_attention(item) => {
            i18n::t_in(locale, Key::ActivityBadgeAttention)
        }
        ActivityState::Failed => i18n::t_in(locale, Key::ActivityBadgeFailed),
        ActivityState::DoneWithProblems => i18n::t_in(locale, Key::ActivityBadgeAttention),
        ActivityState::Queued if is_confirmation(item) => {
            i18n::t_in(locale, Key::ActivityBadgeConfirm)
        }
        ActivityState::Running => i18n::t_in(locale, Key::ActivityBadgeInProgress),
        ActivityState::Queued => i18n::t_in(locale, Key::ActivityBadgeQueued),
        ActivityState::DoneRecently => i18n::t_in(locale, Key::ActivityBadgeDone),
        ActivityState::Stopped => i18n::t_in(locale, Key::ActivityBadgeStopped),
    }
}

fn queued_subtitle(row: &Row, locale: Locale) -> String {
    let item = &row.item;
    if item.state == ActivityState::Queued
        && !is_confirmation(item)
        && let Some(ahead) = row.tasks_ahead
    {
        return model::queue_position_in(locale, ahead);
    }
    item.progress.words.clone()
}

fn job_row(
    view: &ActivityController,
    row: &Row,
    state: JobRowState,
    locale: Locale,
    cx: &Context<ActivityController>,
) -> impl IntoElement {
    let item = &row.item;
    let failed = item.state == ActivityState::Failed;
    let title = item.label.clone();
    let request = match state.command {
        Some(CommandStatus::Sending) => Some(i18n::t_in(locale, Key::ActivityRequestSending)),
        Some(CommandStatus::AwaitingRefresh) => {
            Some(i18n::t_in(locale, Key::ActivityRequestAwaiting))
        }
        None => None,
    };
    let row_id = item.id.clone();
    let actions = buttons(view, row, state, locale, cx);
    let badge = row_status_badge(item, locale);
    // D31: right-aligned timestamps appear on Needs you, Queued, and Done today
    // rows only (never on In progress rows, and never for sentinel default timestamps).
    let time_text = (item.state != ActivityState::Running
        && item.started_at != DateTime::<FixedOffset>::default())
    .then(|| format::local_time_in(locale, &item.started_at));
    let progress_words = queued_subtitle(row, locale);
    let progress_aria = i18n::fmt_in(locale, Key::ActivityProgressAria, &[("title", &title)]);

    let base_aria_title = if item.id.starts_with(super::model::CLEANUP_ROW) {
        pending_removal_title_in(item, row.cleanup_target_name.as_deref(), locale)
    } else {
        title.clone()
    };
    let row_aria = i18n::fmt_in(
        locale,
        Key::ActivityRowA11yWithStatus,
        &[
            ("title", &base_aria_title),
            ("status", row_status_words(item, locale)),
        ],
    );

    let header_line = div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .gap(kit::SPACE_2)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(kit::SPACE_2)
                .child(
                    text_line("job-title", Role::Label, title)
                        .debug_selector(|| format!("activity-title-{row_id}"))
                        .min_w_0()
                        .max_w_full()
                        .whitespace_normal()
                        .text_role(TextRole::Label)
                        .font_weight(FontWeight::SEMIBOLD),
                )
                .when_some(badge, |line, (tone, words)| {
                    line.child(kit::badge(tone, words, cx))
                }),
        )
        .when_some(time_text, |line, time| {
            line.child(
                tabular(text_line("job-time", Role::Label, time))
                    .debug_selector(|| format!("activity-time-{row_id}"))
                    .flex_none()
                    .text_role(TextRole::Caption)
                    .text_color(cx.theme().muted_foreground),
            )
        });

    let details = div()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .gap(kit::SPACE_1)
        .child(header_line)
        .when_some(item.meeting.as_ref(), |col, meeting| {
            col.child(
                text_line("job-meeting", Role::Label, meeting.title.clone())
                    .text_role(TextRole::Caption)
                    .whitespace_normal()
                    .text_color(cx.theme().muted_foreground),
            )
        })
        .when(item.meeting.is_none(), |col| {
            col.when_some(
                item.target.as_ref().filter(|t| t.as_str() != item.label),
                |col, target| {
                    col.child(
                        text_line("job-target", Role::Label, target.clone())
                            .text_role(TextRole::Caption)
                            .whitespace_normal()
                            .text_color(cx.theme().muted_foreground),
                    )
                },
            )
        })
        .when_some(row.detail.as_ref(), |col, detail| {
            col.child(
                text_line("job-detail", Role::Label, detail.clone())
                    .text_role(TextRole::Caption)
                    .whitespace_normal()
                    .text_color(cx.theme().muted_foreground),
            )
        })
        .when(!failed && !progress_words.is_empty(), |col| {
            col.child(
                tabular(text_line("job-progress-words", Role::Label, progress_words))
                    .text_role(TextRole::Caption)
                    .whitespace_normal()
                    .text_color(cx.theme().muted_foreground),
            )
        })
        .when(item.state == ActivityState::Running, |col| {
            col.when_some(
                item.progress.fraction.filter(|f| f.is_finite()),
                |col, fraction| {
                    col.child(
                        div().w_full().max_w(rems(22.5)).pt(kit::SPACE_HALF).child(
                            kit::progress(
                                "job-progress",
                                progress_aria,
                                fraction.clamp(0., 1.) as f32,
                            )
                            .max_w(rems(22.5)),
                        ),
                    )
                },
            )
        })
        .when(failed && !item.progress.words.is_empty(), |col| {
            col.child(
                text_line("job-failure", Role::Label, item.progress.words.clone())
                    .text_role(TextRole::Caption)
                    .whitespace_normal()
                    .text_color(cx.theme().muted_foreground),
            )
        })
        .when_some(request, |col, request| {
            col.child(
                text_line("job-request", Role::Label, request)
                    .text_role(TextRole::Caption)
                    .whitespace_normal()
                    .text_color(cx.theme().muted_foreground),
            )
        })
        .when(!actions.is_empty(), |col| {
            col.child(
                div()
                    .pt(kit::SPACE_1)
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(kit::SPACE_2)
                    .children(actions.into_iter().map(kit::focus_target)),
            )
        });

    div()
        .id(format!("activity-job-{}", item.id))
        .debug_selector(move || format!("activity-row-{row_id}"))
        .role(Role::ListItem)
        .aria_label(row_aria)
        .w_full()
        .min_w_0()
        .px(kit::SPACE_6)
        .py(kit::SPACE_4)
        .flex()
        .items_start()
        .gap(kit::SPACE_3)
        .when(state.divided, |el| {
            el.border_t_1().border_color(cx.theme().border)
        })
        .child(
            div()
                .flex_none()
                .pt(kit::SPACE_HALF)
                .child(icons::icon(row_icon(item)).text_color(row_icon_colour(item, cx))),
        )
        .child(details)
}

fn buttons(
    view: &ActivityController,
    row: &Row,
    state: JobRowState,
    locale: Locale,
    cx: &Context<ActivityController>,
) -> Vec<Button> {
    let JobRowState {
        command,
        has_folder,
        has_details,
        ..
    } = state;
    let item = &row.item;
    let older_notice = item.id == broscribe_core::ledger::older::ROW;
    let in_needs_you = ActivityGroup::of(item) == ActivityGroup::NeedsYou;
    let mut actions = Vec::new();

    if model::is_active_recording(item) {
        actions.push(row_button(
            RowButtonKind::OpenRecording,
            row,
            Operation::OpenRecordingControls,
            true,
            false,
            locale,
            cx,
        ));
    }
    if older_notice && has_folder {
        actions.push(row_button(
            RowButtonKind::ShowFolder,
            row,
            Operation::ShowFolder,
            true,
            false,
            locale,
            cx,
        ));
    }
    let mut durable_dismiss = None;
    for action in &item.actions {
        if action.verb == ActivityVerb::Dismiss {
            durable_dismiss = Some(action);
            continue;
        }
        let kind = match action.verb {
            ActivityVerb::Cancel if older_notice => RowButtonKind::Ok,
            ActivityVerb::Cancel
                if action.dismisses_foreign_cleanup() || action.keeps_discard() =>
            {
                RowButtonKind::CleanupDismiss(cleanup_dismiss_kind(item))
            }
            ActivityVerb::Cancel
                if item.id.starts_with(model::CLEANUP_ROW)
                    || item.id == broscribe_core::activity::SCHEDULED_STORAGE_ROW =>
            {
                RowButtonKind::Dismiss
            }
            ActivityVerb::Cancel => RowButtonKind::Cancel,
            ActivityVerb::Retry
                if item.kind == ActivityKind::ModelDownload
                    && !has_download_retry(view, item, cx) =>
            {
                continue;
            }
            ActivityVerb::Retry if item.confirmation == Some(ActivityConfirmation::Discard) => {
                RowButtonKind::ReviewDiscard
            }
            ActivityVerb::Retry => RowButtonKind::TryAgain,
            ActivityVerb::Open => RowButtonKind::OpenMeeting,
            ActivityVerb::Discard => RowButtonKind::DiscardRecording,
            ActivityVerb::Dismiss => unreachable!(),
        };
        let is_primary =
            in_needs_you && matches!(kind, RowButtonKind::TryAgain | RowButtonKind::ReviewDiscard);
        let button = row_button(
            kind,
            row,
            Operation::Item(action.clone()),
            command.is_none()
                || (command == Some(CommandStatus::AwaitingRefresh)
                    && action.verb == ActivityVerb::Open),
            is_primary,
            locale,
            cx,
        )
        .when_some(
            match kind {
                RowButtonKind::ReviewDiscard => view.discard_review_focus.get(&item.id),
                RowButtonKind::DiscardRecording | RowButtonKind::CleanupDismiss(_) => {
                    view.dismissal_focus.get(&item.id)
                }
                _ => None,
            },
            |button, focus| button.track_focus(focus),
        );
        actions.push(button);
    }
    if row.show_import {
        actions.push(row_button(
            RowButtonKind::ShowImport,
            row,
            Operation::ShowImport,
            true,
            false,
            locale,
            cx,
        ));
    }
    if row.can_open_models() {
        actions.push(row_button(
            RowButtonKind::OpenModels,
            row,
            Operation::OpenModels,
            true,
            false,
            locale,
            cx,
        ));
    }
    for (index, id) in item.related_meetings.iter().enumerate() {
        actions.push(row_button(
            RowButtonKind::OpenRelated(index),
            row,
            Operation::OpenMeeting(id.clone()),
            true,
            false,
            locale,
            cx,
        ));
    }
    if !older_notice && has_folder {
        actions.push(row_button(
            RowButtonKind::ShowFolder,
            row,
            Operation::ShowFolder,
            true,
            false,
            locale,
            cx,
        ));
    }
    if has_details {
        let copied = view.copied_target.as_ref() == Some(&CopiedTarget::Row(item.id.clone()));
        actions.push(row_button(
            RowButtonKind::CopyDetails { copied },
            row,
            Operation::CopyDetails,
            true,
            false,
            locale,
            cx,
        ));
    }
    if !row.daemon_managed_non_dismissible() {
        if let Some(action) = durable_dismiss {
            actions.push(row_button(
                RowButtonKind::Dismiss,
                row,
                Operation::Item(action.clone()),
                command.is_none(),
                false,
                locale,
                cx,
            ));
        } else if row.dismissible() {
            actions.push(row_button(
                RowButtonKind::Dismiss,
                row,
                Operation::Dismiss(row.failure_attempt()),
                command != Some(CommandStatus::Sending),
                false,
                locale,
                cx,
            ));
        }
    }
    actions
}

fn has_download_retry(view: &ActivityController, item: &ActivityItem, cx: &App) -> bool {
    // Setup OCR retries directly in activate_item. Settings downloads still
    // require their own callback to enforce the model's licence checks.
    item.id.starts_with("setup-linux-ocr-download:")
        || view
            .state
            .read(cx)
            .activity()
            .read(cx)
            .download_action(&item.id, ActivityVerb::Retry)
            .is_some()
}

#[derive(Clone, Copy)]
enum RowButtonKind {
    Ok,
    CleanupDismiss(CleanupDismissKind),
    Dismiss,
    Cancel,
    ReviewDiscard,
    TryAgain,
    OpenMeeting,
    OpenRecording,
    DiscardRecording,
    ShowImport,
    OpenModels,
    OpenRelated(usize),
    ShowFolder,
    CopyDetails { copied: bool },
}

impl RowButtonKind {
    fn id(self) -> ElementId {
        let id_kind = match self {
            Self::Ok => ButtonIdKind::Ok,
            Self::CleanupDismiss(kind) => match kind {
                CleanupDismissKind::KeepRecording => ButtonIdKind::KeepRecording,
                CleanupDismissKind::Foreign => ButtonIdKind::DismissForeign,
                CleanupDismissKind::Legacy => ButtonIdKind::DismissLegacy,
                CleanupDismissKind::DiscardRecording => ButtonIdKind::DiscardRecording,
            },
            Self::Dismiss => ButtonIdKind::Dismiss,
            Self::Cancel => ButtonIdKind::Cancel,
            Self::ReviewDiscard => ButtonIdKind::ReviewDiscard,
            Self::TryAgain => ButtonIdKind::TryAgain,
            Self::OpenMeeting => ButtonIdKind::OpenMeeting,
            Self::OpenRecording => ButtonIdKind::OpenRecording,
            Self::DiscardRecording => ButtonIdKind::DiscardRecording,
            Self::ShowImport => ButtonIdKind::ShowImport,
            Self::OpenModels => ButtonIdKind::OpenModels,
            Self::OpenRelated(index) => ButtonIdKind::OpenRelated(index),
            Self::ShowFolder => ButtonIdKind::ShowFolder,
            Self::CopyDetails { .. } => ButtonIdKind::CopyDetails,
        };
        model::button_element_id(id_kind)
    }

    fn label_in(self, locale: Locale) -> String {
        match self {
            Self::Ok => i18n::t_in(locale, Key::ActivityActionOk).to_owned(),
            Self::CleanupDismiss(kind) => kind.label_in(locale).to_owned(),
            Self::Dismiss => i18n::t_in(locale, Key::CommonDismiss).to_owned(),
            Self::Cancel => i18n::t_in(locale, Key::CommonCancel).to_owned(),
            Self::ReviewDiscard => i18n::t_in(locale, Key::ActivityActionReviewDiscard).to_owned(),
            Self::TryAgain => i18n::t_in(locale, Key::CommonTryAgain).to_owned(),
            Self::OpenMeeting | Self::OpenRecording => {
                i18n::t_in(locale, Key::ActivityActionOpen).to_owned()
            }
            Self::DiscardRecording => {
                i18n::t_in(locale, Key::ActivityActionDiscardRecording).to_owned()
            }
            Self::ShowImport => i18n::t_in(locale, Key::ActivityActionShowImport).to_owned(),
            Self::OpenModels => i18n::t_in(locale, Key::ActivityActionSpeechModels).to_owned(),
            Self::OpenRelated(index) => {
                let n = (index + 1).to_string();
                i18n::fmt_in(locale, Key::ActivityActionOpenRelated, &[("n", &n)])
            }
            Self::ShowFolder => i18n::t_in(locale, Key::ActivityActionShowFolder).to_owned(),
            Self::CopyDetails { copied: true } => {
                i18n::t_in(locale, Key::ActivityCopied).to_owned()
            }
            Self::CopyDetails { copied: false } => {
                i18n::t_in(locale, Key::CommonCopyDetails).to_owned()
            }
        }
    }
}

fn row_button(
    kind: RowButtonKind,
    row: &Row,
    operation: Operation,
    enabled: bool,
    primary: bool,
    locale: Locale,
    cx: &Context<ActivityController>,
) -> Button {
    let item = &row.item;
    let job_id = item.id.clone();
    let label = kind.label_in(locale);
    let uses_meeting_target = matches!(
        kind,
        RowButtonKind::CleanupDismiss(CleanupDismissKind::Foreign | CleanupDismissKind::Legacy)
    );
    let target_name = row.cleanup_target_name.as_deref().or_else(|| {
        uses_meeting_target
            .then(|| item.meeting.as_ref().map(|meeting| meeting.title.as_str()))
            .flatten()
    });
    let target_label = target_name.map(|target| {
        i18n::fmt_in(
            locale,
            Key::ActivityActionForTarget,
            &[("action", &label), ("target", target)],
        )
    });
    let button_text = match (&target_label, kind) {
        (Some(text), RowButtonKind::TryAgain) => text.as_str(),
        _ => label.as_str(),
    };
    let named_action = target_label.as_deref().map(|text| {
        i18n::fmt_in(
            locale,
            Key::ActivityActionA11yWithItem,
            &[("action", text), ("item", &item.label)],
        )
    });
    let a11y_label = named_action.unwrap_or_else(|| match &item.meeting {
        Some(meeting) if matches!(kind, RowButtonKind::OpenMeeting) => i18n::fmt_in(
            locale,
            Key::ActivityActionOpenMeetingA11y,
            &[("title", &meeting.title)],
        ),
        Some(meeting) => i18n::fmt_in(
            locale,
            Key::ActivityActionA11yWithTarget,
            &[
                ("action", &label),
                ("item", &item.label),
                ("target", &meeting.title),
            ],
        ),
        None => item
            .target
            .as_deref()
            .filter(|target| *target != item.label)
            .map_or_else(
                || {
                    item.import_path.as_deref().map_or_else(
                        || {
                            i18n::fmt_in(
                                locale,
                                Key::ActivityActionA11yWithItem,
                                &[("action", &label), ("item", &item.label)],
                            )
                        },
                        |path| {
                            let file = crate::views::import_sheet::file_label(path);
                            i18n::fmt_in(
                                locale,
                                Key::ActivityActionA11yWithFile,
                                &[("action", &label), ("file", &file)],
                            )
                        },
                    )
                },
                |target| {
                    i18n::fmt_in(
                        locale,
                        Key::ActivityActionA11yWithTarget,
                        &[
                            ("action", &label),
                            ("item", &item.label),
                            ("target", target),
                        ],
                    )
                },
            ),
    });

    let btn = kit::button(
        kind.id(),
        button_text,
        enabled,
        cx,
        move |view, window, cx| {
            super::actions::activate(view, &job_id, &operation, window, cx);
        },
    )
    .small()
    .accessibility_label(a11y_label);

    if primary {
        kit::primary(btn, !enabled, cx)
    } else if matches!(kind, RowButtonKind::OpenModels | RowButtonKind::ShowImport) {
        btn.outline()
    } else {
        btn.ghost()
    }
}

#[cfg(test)]
mod tests {
    use broscribe_core::activity::{ActivityItem, ActivityKind, ActivityMeeting, ActivityState};

    use super::{AnnouncementKey, format_announcement};
    use crate::i18n::Locale;

    fn row(id: &str, meeting: Option<&str>) -> ActivityItem {
        ActivityItem {
            meeting: meeting.map(|title| ActivityMeeting {
                id: broscribe_core::MeetingId::parse(id).unwrap(),
                title: title.into(),
            }),
            failure_attempt: Some("digest".into()),
            ..ActivityItem::new(
                format!("cleanup-recording:{id}"),
                ActivityKind::Other,
                "Recording deletion needs attention",
                ActivityState::Failed,
                "1 item may still be in use. Move the listed items…",
                broscribe_core::schema::now(),
            )
        }
    }

    #[gpui::test]
    fn only_setup_ocr_can_retry_without_a_download_callback(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext as _;

        let (_dir, state) = crate::test_support::activity_state(cx);
        let controller = cx.new(|cx| super::ActivityController::new(state, cx));
        controller.read_with(cx, |view, cx| {
            for (id, direct) in [
                ("setup-linux-ocr-download:1", true),
                ("setup-model-download:1", false),
                ("settings-download:synthetic:1", false),
            ] {
                let item = ActivityItem::new(
                    id,
                    ActivityKind::ModelDownload,
                    "Model",
                    ActivityState::Failed,
                    "Synthetic",
                    broscribe_core::schema::now(),
                );
                assert_eq!(super::has_download_retry(view, &item, cx), direct, "{id}");
            }
        });
    }

    #[test]
    fn activity_relabels_cached_job_failures_without_repeating_the_heading() {
        let download = crate::model_catalog::DownloadFailure::new(
            Some("Acorn"),
            crate::jobs::CliError::answered("io", "/private/synthetic"),
        );
        let label = super::SemanticText::Label {
            key: crate::i18n::Key::FeedbackModelDownloadFailed,
            name: "Acorn".into(),
        };
        let failed_download = AnnouncementKey::Failed {
            is_cleanup: false,
            label: label.clone(),
            subject: None,
            detail: super::SemanticText::DownloadFailure(download.clone()),
        };
        let key = AnnouncementKey::Failed {
            is_cleanup: false,
            label: super::SemanticText::Static(
                crate::i18n::Key::FeedbackGenerationActivitySummaryFailed,
            ),
            subject: Some(super::SemanticText::Raw("Synthetic".into())),
            detail: super::SemanticText::WorkerFailure {
                kind: broscribe_core::queue::ENRICH_KIND.into(),
                title: Some("Synthetic".into()),
                template: None,
                stored: "inference error: /private/synthetic (inference)".into(),
            },
        };
        for (locale, expected) in [
            (
                Locale::EnUs,
                "Couldn't finish generating the summary for “Synthetic”. The AI provider didn't give a usable answer.",
            ),
            (
                Locale::PtBr,
                "Não foi possível concluir o resumo de “Synthetic”. O provedor de IA não deu uma resposta útil.",
            ),
            (
                Locale::FrFr,
                "Impossible de terminer le résumé de « Synthetic ». La réponse du fournisseur d’IA est inutilisable.",
            ),
        ] {
            assert_eq!(format_announcement(&key, locale), expected);
            let heading = match locale {
                Locale::EnUs => "Download failed · Acorn",
                Locale::PtBr => "Falha no download · Acorn",
                Locale::FrFr => "Échec du téléchargement · Acorn",
            };
            assert_eq!(label.resolve(locale), heading);
            assert_eq!(
                format_announcement(&failed_download, locale),
                download.words_in(locale)
            );
        }
    }

    /// R20C-4: the alert says what needs attention and of which meeting
    /// before the reason, so two meetings with the same reason are told
    /// apart.
    #[test]
    fn a_pending_removal_alert_names_what_and_which_meeting_first() {
        let first_item = row("m-000001", Some("Synthetic sync"));
        let second_item = row("m-000002", Some("Synthetic review"));
        let first = format_announcement(
            &AnnouncementKey::Failed {
                is_cleanup: true,
                label: super::SemanticText::Raw(first_item.label),
                subject: first_item
                    .meeting
                    .map(|m| super::SemanticText::Raw(m.title)),
                detail: super::SemanticText::Raw(first_item.progress.words),
            },
            Locale::EnUs,
        );
        let second = format_announcement(
            &AnnouncementKey::Failed {
                is_cleanup: true,
                label: super::SemanticText::Raw(second_item.label),
                subject: second_item
                    .meeting
                    .map(|m| super::SemanticText::Raw(m.title)),
                detail: super::SemanticText::Raw(second_item.progress.words),
            },
            Locale::EnUs,
        );
        assert!(
            first.starts_with("Recording deletion needs attention: Synthetic sync. 1 item"),
            "{first}"
        );
        assert_ne!(first, second);
    }

    use super::super::model::Row;
    use broscribe_core::activity::{ActivityAction, ActivityConfirmation, ActivityVerb};

    fn make(
        id: &str,
        state: ActivityState,
        confirmation: Option<ActivityConfirmation>,
        label: &str,
        actions: Vec<ActivityAction>,
    ) -> Row {
        Row {
            item: ActivityItem {
                confirmation,
                actions,
                ..ActivityItem::new(
                    id,
                    ActivityKind::Other,
                    label,
                    state,
                    "Synthetic",
                    broscribe_core::schema::now(),
                )
            },
            show_import: false,
            open_models: false,
            detail: None,
            announcement_label: None,
            announcement_detail: None,
            announcement_failure_detail: super::SemanticText::Raw("Synthetic".into()),
            cleanup_target_name: None,
            from_queue: false,
            has_durable_dismiss: false,
            tasks_ahead: None,
        }
    }

    #[test]
    fn cached_discard_confirmation_follows_the_current_language() {
        use super::SemanticText;
        use crate::i18n::{self, Key};
        let mut row = make(
            "cleanup-session:s-0000a2",
            ActivityState::Queued,
            Some(ActivityConfirmation::Discard),
            "Discard needs confirmation",
            vec![],
        );
        row.announcement_label = Some(SemanticText::Static(Key::CleanupConfirmDiscard));
        let name = "Orbit: {words}";
        row.item.progress.words = format!("{name}: 1 item is damaged.");
        row.announcement_failure_detail = SemanticText::Cleanup {
            generated: None,
            name: Some(name.into()),
            words: row.item.progress.words.clone(),
        };
        let (_, _, cached) = super::announcement_key(&row).unwrap();
        for locale in Locale::ALL {
            let text = format_announcement(&cached, locale);
            assert!(text.contains(i18n::t_in(locale, Key::CleanupConfirmDiscard)));
            let reason = i18n::plural_in(locale, i18n::PluralKey::DeleteReasonDamaged, 1);
            let detail = i18n::fmt_in(
                locale,
                Key::RetentionItem,
                &[("name", name), ("words", &reason)],
            );
            assert!(text.contains(&detail));
            assert_eq!(
                text,
                super::pending_removal_words_in(&row.item, Some(name), locale)
            );
            assert!(
                super::pending_removal_words_in(&row.item, Some("Orbit"), locale)
                    .contains("1 item is damaged.")
            );
        }
    }

    #[test]
    fn mixed_activity_counts_are_mutually_exclusive() {
        let foreign_action = ActivityAction {
            verb: ActivityVerb::Cancel,
            command: Some(vec![
                "cleanup".into(),
                "dismiss".into(),
                "--from-other-profile".into(),
            ]),
        };
        let rows = vec![
            make("f-1", ActivityState::Failed, None, "Failed job", vec![]),
            make(
                "cleanup-recording:foreign",
                ActivityState::Failed,
                None,
                "Foreign",
                vec![foreign_action],
            ),
            make(
                "p-1",
                ActivityState::DoneWithProblems,
                None,
                "Done with problems",
                vec![],
            ),
            make(
                "c-1",
                ActivityState::Queued,
                Some(ActivityConfirmation::Discard),
                "Confirm discard",
                vec![],
            ),
            make("r-1", ActivityState::Running, None, "Running job", vec![]),
            make("q-1", ActivityState::Queued, None, "Queued job", vec![]),
            make("d-1", ActivityState::DoneRecently, None, "Done", vec![]),
            make("s-1", ActivityState::Stopped, None, "Stopped", vec![]),
        ];
        let counts = super::ActivityCounts::from_rows(&rows);
        assert_eq!(counts.failed, 1);
        assert_eq!(counts.partial, 2);
        assert_eq!(counts.confirmations, 1);
        assert_eq!(counts.running, 1);
        assert_eq!(counts.waiting, 1);
        assert_eq!(counts.needs_attention(), 3);
        assert_eq!(counts.total(), 6);
    }

    #[test]
    fn summary_text_localizes_in_en_pt_and_fr() {
        use super::{ActivitySummary, summary_text_in};

        let s = ActivitySummary {
            needs_you_count: 2,
            failure_count: 1,
            in_progress_count: 3,
            queued_count: 1,
            done_today_count: 4,
        };
        assert_eq!(
            summary_text_in(s, Locale::EnUs),
            "2 need you · 3 in progress · 1 queued"
        );
        assert_eq!(
            summary_text_in(s, Locale::PtBr),
            "2 precisam de você · 3 em andamento · 1 na fila"
        );
        assert_eq!(
            summary_text_in(s, Locale::FrFr),
            "2 vous attendent · 3 en cours · 1 en file"
        );
    }
}
