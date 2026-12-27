use std::collections::{BTreeSet, HashMap};

use broscribe_core::PersonId;
use broscribe_core::calendar::EventRecordingPolicy;
use broscribe_core::index::Index;
use broscribe_integrations::calendar::upcoming::{PolicySource, SavedChoice, UpcomingEvent};
use broscribe_ipc::Call;
use chrono::{DateTime, Local, Utc};
use gpui::component::ActiveTheme as _;
use gpui::prelude::FluentBuilder as _;
use gpui::{
    App, AppContext as _, Context, Div, InteractiveElement as _, IntoElement, ParentElement as _,
    Role, StatefulInteractiveElement as _, Styled as _, Window, div,
};

use super::{body, caption, column, label, row, section};
use crate::i18n::{self, Key};
use crate::state::{AppEvent, SettingsPage};
use crate::ui::kit::{
    self, ActionSize, ActionStyle, ActionVariant, AvatarIdentity, FlagKind, StatusKind,
};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{Spoken as _, format, text_line};
use crate::views::actions::data::meeting_title;
use crate::views::today::data::{Invitee, LibraryRows, attendee_hue};
use crate::views::today::{AgendaButton, Calendar, Feedback, TodayView};

impl Calendar {
    /// Today's events that have started, and the next one unless it hides behind them.
    fn shown(&self, now: DateTime<Utc>) -> (Vec<&UpcomingEvent>, Option<&UpcomingEvent>) {
        let today = |event: &&UpcomingEvent| {
            event.start.with_timezone(&Local).date_naive() == now.with_timezone(&Local).date_naive()
        };
        let earlier = self.events().iter();
        let earlier = earlier.filter(|event| event.start < now && today(event));
        let earlier: Vec<_> = earlier.collect();
        let next = self.upcoming(now).next();
        let next = next.filter(|event| earlier.is_empty() || today(event));
        (earlier, next)
    }

    fn events(&self) -> &[UpcomingEvent] {
        match self {
            Self::Current(calendar) => &calendar.events,
            _ => &[],
        }
    }

    fn upcoming(&self, now: DateTime<Utc>) -> impl Iterator<Item = &UpcomingEvent> {
        self.events().iter().filter(move |event| event.start >= now)
    }
}

impl TodayView {
    pub(super) fn dismiss_expired_policy(
        &mut self,
        now: DateTime<Utc>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open = self.policy_popover.is_open(cx);
        // A meeting can start while its override is in flight. Keep the
        // target until the reply tells us whether there is an alert to reveal.
        if !open && (self.policy_target.is_none() || self.policy_pending()) {
            return;
        }
        let current = self
            .calendar
            .upcoming(now)
            .next()
            .and_then(|event| event.event_id.as_deref());
        if current.is_none() || current != self.policy_target.as_deref() {
            if open {
                self.policy_popover.dismiss_to(&self.next_focus, window, cx);
            } else if self.policy_opener.is_focused(window)
                && let Some((id, Feedback::AgentFailed(..))) = &self.policy_feedback
                && self.policy_target.as_ref() == Some(id)
            {
                // A failed save can outlive its opener. Reveal its alert once,
                // without taking focus from a user who has already moved on.
                self.next_focus.focus(window, cx);
            }
            self.policy_target = None;
        }
    }

    /// Follows what the agenda shows: a focus target per Join and guest, and "Last time".
    pub(super) fn sync_next(
        &mut self,
        now: DateTime<Utc>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut old = std::mem::take(&mut self.agenda_focus);
        let (earlier, next) = self.calendar.shown(now);
        let guests = next.map(|event| self.guests(event)).unwrap_or_default();
        let joins = earlier.into_iter().chain(next);
        let joins = joins.filter(|event| event.end > now);
        let buttons = joins.filter_map(|event| {
            let link = event.join_link()?;
            Some((join_id(&self.calendar, event), Some(link)))
        });
        let buttons = buttons.chain(guests.0.iter().map(|person| (guest_id(person), None)));
        let focus: HashMap<_, _> = buttons
            .map(|(id, link)| {
                // Removing a calendar copy can renumber a different Join to
                // the same ID. Leave its old handle behind for focus recovery.
                let button = if old
                    .get(&id)
                    .is_some_and(|button| button.link.as_deref() == link)
                {
                    old.remove(&id).unwrap()
                } else {
                    AgendaButton {
                        focus: cx.focus_handle(),
                        link: link.map(str::to_owned),
                    }
                };
                (id, button)
            })
            .collect();
        self.agenda_focus = focus;
        self.join_failed.take_if(|id| old.contains_key(id));
        if old.values().any(|button| button.focus.is_focused(window)) {
            self.next_focus.focus(window, cx);
        }
        // An answer about other guests goes at once, also one still to come. The same guests
        // keep theirs while the library is read again, so that nothing on the page moves.
        let asked = self.last_time_for.as_ref();
        if asked.is_some_and(|(_, asked)| *asked != guests) {
            (self.last_time, self.last_time_for, self.last_time_read) = (None, None, None);
        }
        // The rows, once read, prove that the index is current.
        let wanted = self.rows.as_ref().map(|_| (self.library_reads, guests));
        if self.library_read.is_some() || wanted == self.last_time_for {
            return;
        }
        self.last_time_for = wanted.clone();
        self.last_time_read = wanted
            .filter(|(_, (known, guests))| 2 * known.len() > *guests)
            .map(|(_, (known, guests))| {
                let root = self.state.read(cx).library().root().to_owned();
                let words = crate::ui::format::voice_words_in(i18n::locale(cx));
                let read = cx.background_spawn(async move {
                    let index = Index::open_unmigrated(&root)?.with_voice_words(words);
                    index.last_shared_meeting(&known, guests, &now.fixed_offset())
                });
                cx.spawn(async move |view, cx| {
                    let last = read.await.unwrap_or_else(|error| {
                        tracing::warn!(code = error.code(), "reading the last shared meeting");
                        None
                    });
                    let _ = view.update(cx, |view, cx| {
                        view.last_time = last;
                        cx.notify();
                    });
                })
            });
    }

    /// The guests known to the library, and how many guests there are. The user is no guest.
    fn guests(&self, event: &UpcomingEvent) -> (BTreeSet<PersonId>, usize) {
        let (mut known, mut unknown) = (BTreeSet::new(), 0);
        for invitee in &event.attendees {
            match LibraryRows::invitee(self.rows.as_ref(), &invitee.attendee) {
                Invitee::Known(person) => drop(known.insert(person)),
                Invitee::Unknown => unknown += 1,
                Invitee::Me => {}
            }
        }
        let guests = known.len() + unknown;
        (known, guests)
    }

    fn last_time(&self, cx: &Context<Self>) -> Option<Div> {
        let last = self.last_time.as_ref()?;
        let locale = i18n::locale(cx);
        let title = meeting_title(last.title.as_deref(), locale);
        let date = format::local_date_in(locale, &last.started_at);
        let id = last.meeting_id.clone();
        let link = kit::text_action(
            format!("today-last-time-{id}"),
            i18n::fmt(Key::TodayLastTime, &[("title", title), ("date", &date)], cx),
            cx,
            move |view, _, cx| view.open_meeting(id.clone(), cx),
        );
        let actions = last.open_actions.iter().enumerate().map(|(ix, item)| {
            let text = match self.owner_label(item, locale) {
                Some(owner) => format!("{} · {owner}", item.text),
                None => item.text.clone(),
            };
            caption(("today-last-action", ix), text, cx).role(Role::ListItem)
        });
        let open = i18n::t(Key::TodayLastTimeOpen, cx);
        Some(
            column(kit::SPACE_1)
                .child(link)
                .when(!last.open_actions.is_empty(), |el| {
                    el.child(caption("today-last-open", open, cx)).child(
                        column(kit::SPACE_1)
                            .id("today-last-actions")
                            .role(Role::List)
                            .aria_label(open)
                            .children(actions),
                    )
                }),
        )
    }

    fn join_action(&self, event: &UpcomingEvent, cx: &Context<Self>) -> Option<Div> {
        let link = event.join_link()?.to_owned();
        let id = join_id(&self.calendar, event);
        let failed = self.join_failed.as_ref() == Some(&id);
        let name = event_title(event, cx);
        let name = i18n::fmt(Key::TodayJoinEvent, &[("event", name)], cx);
        let style = ActionStyle {
            size: ActionSize::Small,
            ..ActionStyle::default()
        };
        let focus = &self.agenda_focus.get(&id)?.focus;
        let words = i18n::t(Key::TodayJoin, cx);
        let button = kit::design_button(id.clone(), words, style, cx, move |view, _, cx| {
            view.join(id.clone(), link.clone(), cx)
        });
        Some(
            column(kit::SPACE_1)
                .child(button.track_focus(focus).accessibility_label(name))
                .when(failed, |el| {
                    el.child(kit::status_line(
                        "today-join-failed",
                        StatusKind::Failed,
                        i18n::t(Key::TemplatesLinkFailed, cx),
                        cx,
                    ))
                }),
        )
    }

    pub(super) fn next(
        &self,
        now: DateTime<Utc>,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Stateful<Div> {
        let padding = if self.layout.compact() {
            kit::SPACE_3
        } else {
            kit::SPACE_4
        };
        let (earlier, first) = self.calendar.shown(now);
        let local_day = now.with_timezone(&Local).date_naive();
        let agenda_today = !earlier.is_empty()
            || first
                .is_some_and(|event| event.start.with_timezone(&Local).date_naive() == local_day);
        // A refresh after a refusal can fail or remove the event.
        // Keep that alert in Next, never on a different event's card.
        let (card, alert) = match &self.policy_feedback {
            Some((id, status)) if first.and_then(|event| event.event_id.as_ref()) == Some(id) => {
                (Some(status), None)
            }
            Some((_, failure @ Feedback::AgentFailed(..))) => (None, Some(failure)),
            _ => (None, None),
        };
        let line = |feedback: &Feedback| feedback.line("today-policy-feedback", cx);
        let section = |meta| {
            let region = section(
                "today-next",
                i18n::t(
                    if agenda_today {
                        Key::TodayAgenda
                    } else {
                        Key::TodayNext
                    },
                    cx,
                ),
                meta,
                None,
                cx,
            )
            .id("today-next-region")
            .when(!earlier.is_empty(), |region| {
                region.child(
                    kit::desk_card("today-earlier", cx)
                        .role(Role::List)
                        .aria_label(i18n::t(Key::TodayAgenda, cx))
                        .children(earlier.iter().enumerate().map(|(ix, event)| {
                            let title = event_title(event, cx);
                            let recordings = self
                                .rows
                                .as_ref()
                                .filter(|rows| rows.recorded_today)
                                .into_iter()
                                .flat_map(|rows| &rows.recent)
                                .filter(|r| {
                                    !event.conflicting_start
                                        && event
                                            .event_id
                                            .iter()
                                            .chain(&event.other_event_ids)
                                            .any(|id| r.calendar_occurrence.as_ref() == Some(id))
                                });
                            row(("today-earlier-row", ix), ix != 0, cx)
                                .role(Role::ListItem)
                                .py(kit::SPACE_2)
                                .child(event_date(("today-earlier-time", ix), event, true, cx))
                                .child(
                                    column(kit::SPACE_1)
                                        .flex_1()
                                        .min_w_0()
                                        .child(label(("today-earlier-title", ix), title.to_owned()))
                                        .children(recordings.map(|r| {
                                            let id = r.hit.meeting_id.clone();
                                            let name = r.hit.title.as_deref().unwrap_or(title);
                                            kit::focus_target(kit::text_action(
                                                format!("today-open-{ix}-{id}"),
                                                i18n::fmt(
                                                    Key::TodayRecentOpen,
                                                    &[("title", name)],
                                                    cx,
                                                ),
                                                cx,
                                                move |view, _, cx| {
                                                    view.open_meeting(id.clone(), cx)
                                                },
                                            ))
                                        }))
                                        // People also join just after the start.
                                        .children(self.join_action(event, cx)),
                                )
                        })),
                )
            });
            if let Some(alert) = alert {
                region.child(kit::focus_target(
                    line(alert)
                        .debug_selector(|| "today-policy-feedback".into())
                        .track_focus(&self.next_focus),
                ))
            } else {
                region.track_focus(&self.next_focus)
            }
        };
        let Calendar::Current(calendar) = &self.calendar else {
            let (kind, text) = match &self.calendar {
                Calendar::Unavailable(reason) => {
                    (StatusKind::Failed, i18n::t(*reason, cx).to_owned())
                }
                Calendar::Failed(error) => (
                    StatusKind::Failed,
                    crate::daemon::agent_error_text_in(i18n::locale(cx), error),
                ),
                _ => (
                    StatusKind::Pending,
                    i18n::t(Key::TodayCalendarLoading, cx).to_owned(),
                ),
            };
            return section(None).child(
                kit::desk_card("today-calendar-status-card", cx)
                    .p(padding)
                    .child(kit::status_line("today-calendar-status", kind, text, cx)),
            );
        };
        let Some(first) = first else {
            if !earlier.is_empty() {
                return section(None);
            }
            let connected = !calendar.sources.is_empty();
            let checked = calendar
                .sources
                .iter()
                .any(|source| source.last_synced_at.is_some());
            let text = match (connected, checked) {
                (false, _) => i18n::t(Key::TodayCalendarDisconnected, cx),
                (true, true) => i18n::t(Key::TodayCalendarChecked, cx),
                (true, false) => i18n::t(Key::TodayCalendarUnread, cx),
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
                    .child(body("today-no-event-text", text).min_w_0().max_w_full())
                    .when(!connected || !checked, |card| {
                        card.child(kit::focus_target(kit::design_button(
                            "today-connect-calendar",
                            if connected {
                                i18n::t(Key::TodayCalendarSettings, cx)
                            } else {
                                i18n::t(Key::TodayCalendarConnect, cx)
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

        let mut buttons = BTreeSet::new();
        let attendees = first
            .attendees
            .iter()
            .enumerate()
            .filter_map(|(i, attendee)| {
                let label = |identity| {
                    Some(kit::person_chip(("today-invitee", i), identity, cx).into_any_element())
                };
                let person = match LibraryRows::invitee(self.rows.as_ref(), &attendee.attendee) {
                    Invitee::Me => return label(AvatarIdentity::Me),
                    Invitee::Known(person) => Some(person),
                    Invitee::Unknown => None,
                };
                let name = attendee
                    .attendee
                    .name
                    .as_deref()
                    .filter(|name| !name.trim().is_empty())
                    .or(attendee.attendee.email.as_deref())?;
                let identity = AvatarIdentity::Person {
                    name,
                    hue: attendee_hue(person.as_ref()),
                };
                // Someone invited under two addresses gets one button.
                let Some(person) = person.filter(|person| buttons.insert(person.clone())) else {
                    return label(identity);
                };
                let id = guest_id(&person);
                let focus = &self.agenda_focus.get(&id)?.focus;
                let open = i18n::fmt(Key::MeetingHeaderOpenPerson, &[("name", name)], cx);
                let chip =
                    kit::person_chip_button(id, identity, open, focus, cx, move |view, _, cx| {
                        view.state
                            .update(cx, |state, cx| state.open_person(person.clone(), cx));
                    });
                Some(chip.into_any_element())
            });
        // The rule stays under the outcome it explains, whatever wraps beside them.
        let outcome = column(kit::SPACE_HALF)
            .child(policy_line("today-next-policy", first, cx))
            .children(first.decided_by.map(|rule| {
                let words = match rule {
                    PolicySource::Event => Key::TodayPolicyByEvent,
                    PolicySource::Series => Key::TodayPolicyBySeries,
                    PolicySource::App => Key::TodayPolicyByApp,
                };
                caption("today-next-rule", i18n::t(words, cx), cx)
            }));
        let mut policy = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(kit::SPACE_2)
            .child(outcome);
        if let Some(id) = &first.event_id {
            policy = policy.child(kit::focus_target(
                self.policy_trigger(first, id, window, cx),
            ));
        }
        let later: Vec<_> = self
            .calendar
            .upcoming(now)
            .skip(1)
            .take_while(|event| {
                event.start.with_timezone(&chrono::Local).date_naive()
                    == first.start.with_timezone(&chrono::Local).date_naive()
            })
            .collect();
        if self.capture.live.is_none() {
            policy = policy.child(kit::focus_target(self.start_button(
                "today-next-record",
                ActionVariant::Link,
                cx,
            )));
        }
        let minutes = (first.start - now).num_minutes();
        let next_caption = (minutes < 60).then(|| {
            if minutes == 0 {
                i18n::t(Key::TodayCalendarSoon, cx).to_owned()
            } else {
                i18n::fmt(
                    Key::TodayCalendarInMinutes,
                    &[("minutes", &minutes.to_string())],
                    cx,
                )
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
                                    event_title(first, cx).to_owned(),
                                )
                                .aria_level(3)
                                .text_role(TextRole::Subheading)
                                .whitespace_normal(),
                            )
                            .child(event_date("today-next-time", first, true, cx)),
                    )
                    .children(self.join_action(first, cx))
                    .child(
                        div()
                            .id("today-invited")
                            .role(Role::Group)
                            .aria_label(i18n::t(Key::TodayCalendarInvited, cx))
                            .flex()
                            .flex_wrap()
                            .gap(kit::SPACE_1)
                            .when(first.details_omitted, |el| {
                                el.child(body(
                                    "today-details-omitted",
                                    i18n::t(Key::TodayDetailsOmitted, cx).to_owned(),
                                ))
                            })
                            .children(attendees),
                    )
                    .children(self.last_time(cx))
                    .child(policy)
                    .children(card.map(line)),
            )
            .when(!later.is_empty(), |section| {
                section.child(
                    kit::desk_card("today-later", cx)
                        .role(Role::List)
                        .aria_label(i18n::t(Key::TodayCalendarLater, cx))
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
                                            event_title(event, cx).to_owned(),
                                        ))
                                        .child(caption(
                                            ("today-later-policy", index),
                                            policy_label(event, cx),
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
        let event_name = event_title(event, cx);
        let change = i18n::fmt(Key::TodayPolicyChangeFor, &[("event", event_name)], cx);
        let trigger = kit::design_button(
            "today-policy-change",
            i18n::t(Key::TodayPolicyChange, cx),
            ActionStyle {
                variant: ActionVariant::Link,
                ..ActionStyle::default()
            },
            cx,
            move |view, window, cx| {
                if view.policy_pending() {
                    return;
                }
                view.policy_target = (!view.policy_popover.is_open(cx)).then(|| target.clone());
                view.policy_popover.toggle(window, cx);
                cx.notify();
            },
        )
        .track_focus(&self.policy_opener)
        .accessibility_label(change.clone())
        .tooltip(change);
        let title = i18n::fmt(Key::TodayPolicyWhen, &[("event", event_name)], cx);
        let app_cap = match event.app_policy {
            Some(EventRecordingPolicy::Ask) => Some(i18n::t(Key::TodayPolicyAppAsk, cx)),
            Some(EventRecordingPolicy::Never) => Some(i18n::t(Key::TodayPolicyAppNever, cx)),
            _ => None,
        };
        self.policy_popover.render(
            "today-policy",
            trigger,
            title.clone(),
            move || {
                let series = event.series.is_some();
                // Not a choice of the group: arrow keys save each choice they pass.
                let follow = event.own.map(|_| {
                    let words = match event.series {
                        Some(_) => i18n::t(Key::TodayPolicyFollow, cx),
                        None => i18n::t(Key::TodayPolicySeriesDefault, cx),
                    };
                    kit::text_action("today-policy-follow", words, cx, save(event, None, false))
                });
                column(kit::SPACE_2)
                    .child(choice_group("today-policy-options", event, false, cx))
                    .children(follow)
                    .when_some(app_cap, |content, reason| {
                        content.child(
                            crate::ui::text_line("today-policy-cap", Role::Note, reason)
                                .text_role(TextRole::Caption)
                                .whitespace_normal()
                                .text_color(cx.theme().muted_foreground),
                        )
                    })
                    .children(series.then(|| {
                        choice_group("today-policy-series", event, true, cx).pt(kit::SPACE_2)
                    }))
                    .child(kit::text_action(
                        "today-recording-settings",
                        i18n::t(Key::SetupStepsRecordingSettings, cx),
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

/// Closes the popover and saves this choice for the event or its `series`.
fn save(
    event: &UpcomingEvent,
    policy: Option<EventRecordingPolicy>,
    series: bool,
) -> impl Fn(&mut TodayView, &mut Window, &mut Context<TodayView>) + use<> {
    let id = event.event_id.clone().unwrap_or_default();
    let call = Call::calendar_choice(id.clone(), policy, series);
    move |view, window, cx| {
        view.policy_popover.dismiss(window, cx);
        view.set_policy(id.clone(), call.clone(), cx);
    }
}

/// What is saved for this event, or for its whole `series`, among the other choices.
fn choice_group(
    name: &'static str,
    event: &UpcomingEvent,
    series: bool,
    cx: &Context<TodayView>,
) -> Div {
    let (title, saved) = match series {
        true => (Key::TodayPolicySeries, event.series),
        false => (Key::TodayPolicyWhen, event.own),
    };
    let auto = Some(EventRecordingPolicy::Auto);
    let first = match series {
        true => (Key::TodayPolicySeriesDefault, None),
        false => (Key::SettingsRecordingPolicyAuto, auto),
    };
    let options = [
        first,
        (Key::TodayPolicyAsk, Some(EventRecordingPolicy::Ask)),
        (Key::TodayPolicyNever, Some(EventRecordingPolicy::Never)),
    ];
    let title = i18n::fmt(title, &[("event", event_title(event, cx))], cx);
    let mut group = kit::ChoiceGroup::new(column(kit::SPACE_1), name, title.clone());
    for (ix, (words, policy)) in options.into_iter().enumerate() {
        let checked = saved == Some(policy.map_or(SavedChoice::Default, SavedChoice::Policy));
        let (id, words, save) = ((name, ix), i18n::t(words, cx), save(event, policy, series));
        let option = kit::radio_option(id, words, checked, true, cx, save);
        // A saved choice that does not decide can be made to by saving it again.
        let again = !series && event.decided_by != Some(PolicySource::Event);
        group = group.option(option.allow_reselect(again));
    }
    let note = |ix: usize, words| caption((name, ix), i18n::t(words, cx), cx);
    let broken = saved == Some(SavedChoice::Unreadable);
    column(kit::SPACE_2)
        // Two groups with the same choices must show what each covers.
        .children(event.series.map(|_| label((name, 3_usize), title)))
        .child(group)
        .children(broken.then(|| note(4, Key::TodayPolicyUnreadable)))
        .children(series.then(|| note(5, Key::TodayPolicySeriesNote)))
}

/// Unique within an agenda snapshot. Copies can share an ID and start or have no ID.
fn join_id(calendar: &Calendar, event: &UpcomingEvent) -> String {
    fn name(event: &UpcomingEvent) -> &str {
        let id = event.event_id.as_deref();
        id.or(event.title.as_deref()).unwrap_or_default()
    }
    let (id, start) = (name(event), event.start);
    let before = calendar.events().iter();
    let before = before.take_while(|other| !std::ptr::eq(*other, event));
    let copy = before.filter(|other| (name(other), other.start) == (id, start));
    format!("today-join-{id}-{start}-{}", copy.count())
}

fn guest_id(person: &PersonId) -> String {
    format!("today-guest-{person}")
}

fn event_title<'a>(event: &'a UpcomingEvent, cx: &App) -> &'a str {
    event
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or_else(|| i18n::t(Key::TodayCalendarUntitled, cx))
}

fn event_date(
    id: impl Into<gpui::ElementId>,
    event: &UpcomingEvent,
    end: bool,
    cx: &App,
) -> impl IntoElement {
    let locale = i18n::locale(cx);
    let start = event.start.fixed_offset();
    let mut shown = format::local_date_time_in(locale, &start);
    let mut spoken = format::spoken_date_time_in(locale, &start);
    if end {
        let end = event.end.fixed_offset();
        let same_day = event.start.with_timezone(&Local).date_naive()
            == event.end.with_timezone(&Local).date_naive();
        let until = if same_day {
            let time = format::local_time_in(locale, &end);
            shown.push_str(&format!("–{time}"));
            time
        } else {
            shown.push_str(&format!(" – {}", format::local_date_time_in(locale, &end)));
            format::spoken_date_time_in(locale, &end)
        };
        spoken = i18n::fmt_in(
            locale,
            Key::TodayCalendarRange,
            &[("start", &spoken), ("end", &until)],
        );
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

// Only the refreshed, effective policy describes what the agent will do.
// A saved preference or the app default can differ from it.
fn policy_label(event: &UpcomingEvent, cx: &App) -> &'static str {
    let key = match event.effective_policy {
        Some(EventRecordingPolicy::Auto) => Key::TodayPolicyEffectiveAuto,
        Some(EventRecordingPolicy::Ask) => Key::TodayPolicyEffectiveAsk,
        Some(EventRecordingPolicy::Never) => Key::TodayPolicyEffectiveNever,
        None => Key::TodayPolicyUnconfirmed,
    };
    i18n::t(key, cx)
}

fn policy_line(id: &'static str, event: &UpcomingEvent, cx: &App) -> impl IntoElement {
    kit::flag(
        id,
        match event.effective_policy {
            Some(EventRecordingPolicy::Auto) => FlagKind::Done,
            Some(EventRecordingPolicy::Ask) => FlagKind::Attention,
            _ => FlagKind::Pending,
        },
        policy_label(event, cx),
        cx,
    )
}
