use broscribe_core::calendar::EventRecordingPolicy;
use broscribe_integrations::calendar::upcoming::UpcomingEvent;
use chrono::{Local, Utc};
use gpui::component::ActiveTheme as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, Context, Div, InteractiveElement as _, IntoElement, ParentElement as _, Role,
    StatefulInteractiveElement as _, Styled as _, Window, div,
};

use super::{body, caption, column, label, row, section};
use crate::state::{AppEvent, SettingsPage};
use crate::ui::kit::{
    self, ActionSize, ActionStyle, ActionVariant, AvatarIdentity, FlagKind, StatusKind,
};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, format, text_line};
use crate::views::today::{Calendar, TodayView, data::attendee_hue};

impl TodayView {
    pub(super) fn dismiss_expired_policy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.policy_popover.is_open(cx) {
            return;
        }
        let current = match &self.calendar {
            Calendar::Current(calendar) => calendar
                .events
                .iter()
                .find(|event| event.start >= Utc::now())
                .and_then(|event| event.event_id.as_deref()),
            _ => None,
        };
        if current.is_none() || current != self.policy_target.as_deref() {
            self.policy_popover.dismiss_to(&self.next_focus, window, cx);
            self.policy_target = None;
        }
    }

    pub(super) fn next(&self, window: &Window, cx: &Context<Self>) -> gpui::Stateful<Div> {
        let padding = if self.layout.compact() {
            kit::SPACE_3
        } else {
            kit::SPACE_4
        };
        let section = |meta| {
            section("today-next", "Next", meta, None, cx)
                .id("today-next-region")
                .track_focus(&self.next_focus)
        };
        let Calendar::Current(calendar) = &self.calendar else {
            let (kind, text) = match &self.calendar {
                Calendar::Unavailable(reason) => (StatusKind::Failed, reason.as_str()),
                _ => (StatusKind::Pending, "Reading upcoming calendar events…"),
            };
            return section(None).child(
                kit::desk_card("today-calendar-status-card", cx)
                    .p(padding)
                    .child(kit::status_line(
                        "today-calendar-status",
                        kind,
                        text.to_owned(),
                        cx,
                    )),
            );
        };
        let now = Utc::now();
        let mut events = calendar.events.iter().filter(|event| event.start >= now);
        let Some(first) = events.next() else {
            let connected = !calendar.sources.is_empty();
            let checked = calendar
                .sources
                .iter()
                .any(|source| source.last_synced_at.is_some());
            let text = match (connected, checked) {
                (false, _) => "No calendar connected.",
                (true, true) => "No upcoming events in the calendar snapshot.",
                (true, false) => "No events have been read from your calendars yet.",
            };
            return section(None).child(
                kit::desk_card("today-no-next", cx)
                    .debug_selector(|| "today-no-next".into())
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(kit::SPACE_2)
                    .p(padding)
                    .child(body("today-no-event-text", text))
                    .when(!connected || !checked, |card| {
                        card.child(kit::focus_target(kit::design_button(
                            "today-connect-calendar",
                            if connected {
                                "Open calendar settings"
                            } else {
                                "Connect a calendar"
                            },
                            ActionStyle {
                                size: ActionSize::Small,
                                before: Some(gpui::assets::IconName::Calendar),
                                ..ActionStyle::default()
                            },
                            cx,
                            |view, _, cx| {
                                view.emit(
                                    AppEvent::OpenSettings(Some(SettingsPage::Calendars)),
                                    cx,
                                );
                            },
                        )))
                    }),
            );
        };

        let attendees = first
            .attendees
            .iter()
            .enumerate()
            .filter_map(|(i, attendee)| {
                let identity = if attendee.attendee.is_self {
                    AvatarIdentity::Me
                } else {
                    AvatarIdentity::Person {
                        name: attendee
                            .attendee
                            .name
                            .as_deref()
                            .filter(|name| !name.trim().is_empty())
                            .or(attendee.attendee.email.as_deref())?,
                        hue: attendee_hue(attendee.person_id.as_ref()),
                    }
                };
                Some(kit::person_chip(("today-invitee", i), identity, cx))
            });
        let mut policy = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .child(policy_line("today-next-policy", first, cx));
        if let Some(id) = &first.event_id {
            policy = policy.child(kit::focus_target(
                self.policy_trigger(first, id, window, cx),
            ));
        }
        let later: Vec<_> = events.collect();
        let minutes = (first.start - now).num_minutes();
        let next_caption = (minutes < 60).then(|| {
            if minutes == 0 {
                "Starting soon".to_owned()
            } else {
                format!("in {minutes} min")
            }
        });
        section(next_caption)
            .child(
                kit::desk_card("today-next-event", cx)
                    .gap(kit::SPACE_3)
                    .p(kit::SPACE_4)
                    .child(
                        column(kit::SPACE_1)
                            .child(
                                text_line(
                                    "today-next-title",
                                    Role::Heading,
                                    event_title(first).to_owned(),
                                )
                                .aria_level(3)
                                .text_role(TextRole::Subheading)
                                .whitespace_normal(),
                            )
                            .child(event_date("today-next-time", first, true, cx)),
                    )
                    .child(
                        div()
                            .id("today-invited")
                            .role(Role::Group)
                            .aria_label("Invited")
                            .flex()
                            .flex_wrap()
                            .gap(kit::SPACE_1)
                            .children(attendees),
                    )
                    .child(policy)
                    .children(
                        self.policy_feedback
                            .as_ref()
                            .filter(|(id, _, _)| first.event_id.as_ref() == Some(id))
                            .map(|(_, kind, text)| {
                                kit::status_line("today-policy-feedback", *kind, text.clone(), cx)
                            }),
                    ),
            )
            .when(!later.is_empty(), |section| {
                section.child(
                    kit::desk_card("today-later", cx)
                        .role(Role::List)
                        .aria_label("Later meetings")
                        .children(later.into_iter().enumerate().map(|(index, event)| {
                            row(("today-later-row", index), index != 0, cx)
                                .role(Role::ListItem)
                                .py(kit::SPACE_2)
                                .child(event_date(("today-later-time", index), event, false, cx))
                                .child(
                                    column(kit::SPACE_1)
                                        .flex_1()
                                        .min_w_0()
                                        .child(label(
                                            ("today-later-title", index),
                                            event_title(event).to_owned(),
                                        ))
                                        .child(caption(
                                            ("today-later-policy", index),
                                            event.policy_label.clone(),
                                            cx,
                                        )),
                                )
                        })),
                )
            })
    }

    fn policy_trigger(
        &self,
        event: &UpcomingEvent,
        id: &str,
        window: &Window,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let target = id.to_owned();
        let trigger = kit::design_button(
            "today-policy-change",
            "Change…",
            ActionStyle {
                variant: ActionVariant::Link,
                ..ActionStyle::default()
            },
            cx,
            move |view, window, cx| {
                if view.policy_pending {
                    return;
                }
                view.policy_target = (!view.policy_popover.is_open(cx)).then(|| target.clone());
                view.policy_popover.toggle(window, cx);
                cx.notify();
            },
        )
        .track_focus(&self.policy_opener)
        .accessibility_label(format!(
            "Change recording policy for {}",
            event_title(event)
        ))
        .tooltip(format!(
            "Change recording policy for {}",
            event_title(event)
        ));
        let choices = [
            ("auto", "Record automatically", EventRecordingPolicy::Auto),
            ("ask", "Ask before recording", EventRecordingPolicy::Ask),
            (
                "never",
                "Don’t record automatically",
                EventRecordingPolicy::Never,
            ),
        ];
        let title = format!("When {} starts", event_title(event));
        let checked = event
            .effective_policy
            .or_else(|| event.policy.filter(|choice| event.allows_policy(*choice)));
        let app_cap = match event.app_policy {
            Some(EventRecordingPolicy::Ask) => Some(
                "The meeting app is set to Ask me in Recording settings. A choice here replaces that for this event.",
            ),
            Some(EventRecordingPolicy::Never) => Some(
                "The meeting app is set to Don’t record in Recording settings. A choice here replaces that for this event.",
            ),
            _ => None,
        };
        self.policy_popover.render(
            "today-policy",
            trigger,
            title.clone(),
            move || {
                let options = choices
                    .into_iter()
                    .map(|(key, words, policy)| {
                        let id = id.to_owned();
                        kit::radio_option(
                            format!("today-policy-option-{key}"),
                            words,
                            checked == Some(policy),
                            event.allows_policy(policy),
                            cx,
                            move |view, window, cx| {
                                view.policy_popover.dismiss(window, cx);
                                view.set_policy(id.clone(), policy, cx);
                            },
                        )
                    })
                    .fold(
                        kit::ChoiceGroup::new(column(kit::SPACE_1), "today-policy-options", title),
                        kit::ChoiceGroup::option,
                    );
                column(kit::SPACE_2)
                    .child(options)
                    .when_some(app_cap, |content, reason| {
                        content.child(
                            crate::ui::text_line("today-policy-cap", Role::Note, reason)
                                .text_role(TextRole::Caption)
                                .whitespace_normal()
                                .text_color(cx.theme().muted_foreground),
                        )
                    })
                    .child(kit::text_action(
                        "today-recording-settings",
                        "Recording settings",
                        cx,
                        |view, window, cx| {
                            view.policy_popover.dismiss(window, cx);
                            view.emit(AppEvent::OpenSettings(Some(SettingsPage::Recording)), cx);
                        },
                    ))
                    .into_any_element()
            },
            window,
            cx,
        )
    }
}

fn event_title(event: &UpcomingEvent) -> &str {
    event
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or("Untitled event")
}

fn event_date(
    id: impl Into<gpui::ElementId>,
    event: &UpcomingEvent,
    end: bool,
    cx: &App,
) -> impl IntoElement {
    let start = event.start.fixed_offset();
    let mut shown = format::local_date_time(&start);
    let mut spoken = format::spoken_date_time(&start);
    if end {
        let end = event.end.fixed_offset();
        if event.start.with_timezone(&Local).date_naive()
            == event.end.with_timezone(&Local).date_naive()
        {
            shown.push_str(&format!("–{}", format::local_time(&end)));
            spoken.push_str(&format!(" to {}", format::local_time(&end)));
        } else {
            shown.push_str(&format!(" – {}", format::local_date_time(&end)));
            spoken.push_str(&format!(" to {}", format::spoken_date_time(&end)));
        }
        if let Some(app) = event.app.as_deref() {
            shown.push_str(&format!(" · {app}"));
            spoken.push_str(&format!(" · {app}"));
        }
    }
    div()
        .id(id)
        .spoken(Role::Label, spoken)
        .text_role(TextRole::Caption)
        .whitespace_normal()
        .text_color(cx.theme().muted_foreground)
        .child(shown)
}

fn policy_line(id: &'static str, event: &UpcomingEvent, cx: &App) -> impl IntoElement {
    kit::flag(
        id,
        match event.effective_policy {
            Some(EventRecordingPolicy::Auto) => FlagKind::Done,
            Some(EventRecordingPolicy::Ask) => FlagKind::Attention,
            _ => FlagKind::Pending,
        },
        event.policy_label.clone(),
        cx,
    )
}
