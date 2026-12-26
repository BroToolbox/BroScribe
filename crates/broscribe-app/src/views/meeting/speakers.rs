//! Saved speakers, their sample player and the decisions attached to each row.

use super::*;
use crate::learning::{
    Focus, RecheckText, affected_links_in, recheck_failure_in, recheck_lines_in, recheck_outcome,
    recheck_phase, render_recheck,
};
use crate::ui::kit::{BadgeTone, InSet as _, OpenRowMenu, SetSize as _};
use crate::views::review::{ReviewKey, review_key, step};
use crate::views::speaker_review::SampleControls;
use gpui::base::TestSupportExt as _;
use gpui::component::kbd::Kbd;
use gpui::{ClickEvent, FocusHandle, MouseButton, Pixels, Point, point};

gpui::actions!(
    speaker_list,
    [
        Decide,
        Reject,
        Name,
        Dismiss,
        PlaySample,
        PreviousSample,
        NextSample
    ]
);

pub(super) type RecheckRevision = (JobId, u64, u64, Option<JobState>);

pub(super) struct OpenSpeakerMenu {
    pub(super) speaker: SpeakerId,
    pub(super) fence: SpeakerFence,
    pub(super) popup: kit::RowPopup,
}

#[derive(Clone)]
enum MenuCommand {
    Dismiss,
    Unconfirm(PersonId),
    Group(GroupingChange),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Decision {
    Suggested,
    Automatic,
    Unnamed,
    Confirmed,
    Dismissed,
}

impl Decision {
    fn of(row: &SpeakerRow) -> Self {
        match (row.review_dismissed, row.assignment, &row.proposal) {
            (true, _, _) => Self::Dismissed,
            (_, Assignment::Confirmed, _) => Self::Confirmed,
            (_, Assignment::Auto, Some(_)) => Self::Automatic,
            (_, Assignment::Suggested, Some(_)) => Self::Suggested,
            _ => Self::Unnamed,
        }
    }

    fn needs_decision(self) -> bool {
        matches!(self, Self::Suggested | Self::Unnamed)
    }

    fn badge(self, row: &SpeakerRow, locale: Locale) -> (BadgeTone, String) {
        let (tone, label) = match self {
            Self::Dismissed => (BadgeTone::Outline, Key::MeetingVoiceDismissed),
            Self::Confirmed => (BadgeTone::Strong, Key::ReviewByYou),
            Self::Automatic => (BadgeTone::Neutral, Key::ReviewAutomatic),
            Self::Unnamed => (BadgeTone::Attention, Key::MeetingVoiceUnnamed),
            Self::Suggested => {
                let name = row
                    .proposal
                    .as_ref()
                    .expect("suggested speaker")
                    .name_in(locale);
                return (
                    BadgeTone::Suggested,
                    format!("{} · {name}", i18n::t_in(locale, Key::ReviewSuggested)),
                );
            }
        };
        (tone, i18n::t_in(locale, label).to_owned())
    }

    fn primary_control(self) -> SpeakerControl {
        match self {
            Self::Suggested | Self::Automatic => SpeakerControl::Accept,
            Self::Unnamed | Self::Confirmed => SpeakerControl::Name,
            Self::Dismissed => SpeakerControl::Review,
        }
    }

    fn more_dismiss(self) -> bool {
        matches!(self, Self::Suggested | Self::Automatic)
    }
}

fn speech_time_in(locale: Locale, seconds: f64, spoken: bool) -> String {
    let duration = crate::ui::format::review_duration_in(locale, seconds, spoken);
    i18n::fmt_in(locale, Key::ReviewSpeech, &[("duration", &duration)])
}

fn metadata_in(locale: Locale, row: &SpeakerRow, spoken: bool) -> String {
    let mut parts = vec![speech_time_in(locale, row.talk_s, spoken)];
    if let Some(lines) = row.live_lines {
        parts.push(i18n::plural_in(
            locale,
            i18n::PluralKey::ReviewNamedLive,
            lines as u64,
        ));
    }
    let voice_score = |score| {
        i18n::fmt_in(
            locale,
            Key::ReviewVoiceScore,
            &[("score", &voice_score_number_in(locale, score))],
        )
    };
    if let Some(score) = row.proposal.as_ref().and_then(|proposal| proposal.score) {
        parts.push(voice_score(score));
    }
    if let Some(group) = &row.merged {
        let members = group
            .members
            .iter()
            .map(|id| voice_label_in(locale, *id))
            .collect::<Vec<_>>()
            .join(", ");
        match group.origin {
            GroupOrigin::Auto { score } => {
                parts.push(i18n::fmt_in(
                    locale,
                    Key::MeetingVoiceIncludes,
                    &[("members", &members)],
                ));
                parts.push(i18n::t_in(locale, Key::MeetingVoiceMergedAutomatically).into());
                parts.push(voice_score(score));
            }
            GroupOrigin::User => parts.push(i18n::fmt_in(
                locale,
                Key::MeetingVoiceMergedByYou,
                &[("members", &members)],
            )),
        }
    }
    parts.join(if spoken { ", " } else { " · " })
}

fn unavailable_audio(audio: &AudioSource, cx: &App) -> Option<&'static str> {
    Some(i18n::t(
        match audio {
            AudioSource::NoRecording => Key::MeetingVoiceNoRecording,
            AudioSource::Deleted => Key::MeetingVoiceDeleted,
            AudioSource::Missing { .. } => Key::MeetingVoiceMissing,
            AudioSource::Available { .. } => return None,
        },
        cx,
    ))
}

fn speaker_count(data: &MeetingData, cx: &App) -> String {
    use i18n::PluralKey;
    let count = data.speakers.len();
    let mut words = i18n::plural(PluralKey::PeopleStateSpeakers, count as u64, cx);
    let Ok(review) = &data.voice_review else {
        return words;
    };
    let status = match review.needs_names.len() {
        0 if data
            .speakers
            .iter()
            .all(|row| matches!(row.assignment, Assignment::Auto | Assignment::Confirmed)) =>
        {
            i18n::t(Key::MeetingVoiceAllNamed, cx).into()
        }
        0 => i18n::t(Key::MeetingVoiceNonePending, cx).into(),
        decisions => i18n::plural(PluralKey::MeetingVoicePending, decisions as u64, cx),
    };
    words.push_str(&format!(" · {status}"));
    if !review.too_short.is_empty() {
        words.push_str(" · ");
        words.push_str(&i18n::plural(
            PluralKey::MeetingVoiceShortCount,
            review.too_short.len() as u64,
            cx,
        ));
    }
    words
}

fn shortcut(
    button: Button,
    selected: bool,
    action: &dyn gpui::Action,
    tooltip: &str,
    focus: &FocusHandle,
    window: &Window,
) -> Button {
    button
        .tooltip_with_action(tooltip.to_owned(), action, Some("SpeakerList"))
        .children(
            selected
                .then(|| Kbd::binding_for_action_in(action, focus, window))
                .flatten(),
        )
}

impl MeetingView {
    fn recheck_panel(&self, cx: &Context<Self>) -> Option<impl IntoElement> {
        use crate::i18n::{self, Key};
        let locale = i18n::locale(cx);
        let state = self.state.read(cx);
        let recheck = state.recheck();
        let request = state
            .recheck_request()
            .filter(|request| request.source_meeting.as_ref() == Some(&self.meeting_id));
        let current = recheck.status.as_ref().filter(|status| {
            request.map_or_else(
                || status.requested_source.as_ref() == Some(&self.meeting_id),
                |request| status.job_id == request.job_id,
            )
        });
        let since = request
            .map(|request| request.generation)
            .or_else(|| current.map(|status| status.requested))?;
        let job = request
            .map(|request| &request.job_id)
            .or_else(|| current.map(|status| &status.job_id))?;
        let revision = (
            job.clone(),
            current.map_or(since, |status| status.requested.max(since)),
            current.map_or(0, |status| status.processed),
            current.map(|status| status.state),
        );
        if self.speaker_recheck_dismissed.as_ref() == Some(&revision) {
            return None;
        }
        let error = state.recheck_error_in(locale);
        let text = match current {
            Some(status) => RecheckText {
                // Only for the generation requested here, never for a
                // later one requested elsewhere on the same job.
                outcome: request.and_then(|request| recheck_outcome(status, request)),
                lines: recheck_lines_in(
                    locale,
                    status,
                    Some(Focus {
                        meeting: &self.meeting_id,
                        label: i18n::t(Key::PeopleRecheckFocus, cx),
                    }),
                    Some(since),
                    state.recheck_progress(),
                ),
                links: affected_links_in(locale, recheck, Some(since))
                    .into_iter()
                    .filter(|(id, _)| *id != self.meeting_id)
                    .collect(),
            },
            None if error.is_some() => RecheckText::default(),
            None => RecheckText {
                lines: vec![format!("{}…", i18n::t(Key::PeopleRecheckCheckingFirst, cx))],
                ..RecheckText::default()
            },
        };
        // A failed newer read is reported even when an older status is
        // shown; that status stays, marked as the last known state.
        let error = error
            .as_deref()
            .map(|cause| recheck_failure_in(locale, cause, current.is_some()));
        Some(render_recheck(
            "speaker-recheck",
            text,
            error,
            recheck_phase(current, Some(since)),
            &self.state,
            move |this: &mut Self, window, cx| {
                this.speaker_recheck_dismissed = Some(revision.clone());
                this.speaker_list_focus.focus(window, cx);
                cx.notify();
            },
            cx,
        ))
    }

    /// "Play sample" / "Stop" for the speaker shown as `sid` (`label` names
    /// it for assistive technology).
    fn sample_button(
        &self,
        id: impl Into<ElementId>,
        sid: SpeakerId,
        label: &str,
        cx: &Context<Self>,
    ) -> Button {
        let playing = self.sample_playing(sid);
        let playable = playing || self.speaker_sample(sid).is_some();
        button(
            id,
            if playing {
                i18n::t(Key::ReviewStop, cx).to_owned()
            } else {
                i18n::fmt(Key::MeetingVoicePlayNamed, &[("voice", label)], cx)
            },
            playable,
            cx,
            move |this, _, cx| this.toggle_sample(sid, cx),
        )
        .ghost()
        .small()
        .tooltip(i18n::fmt(
            if playing {
                Key::ReviewStopHelp
            } else {
                Key::ReviewPlayHelp
            },
            &[("speaker", label)],
            cx,
        ))
    }

    /// Possible duplicates are pairs that may be one voice, each with Play
    /// (both), Merge and "Not the same person".
    fn duplicates_list(&self, data: &MeetingData, cx: &Context<Self>) -> Option<impl IntoElement> {
        let visible = |id| data.speakers.iter().any(|row| row.id == id);
        let mut duplicates = data
            .grouping
            .duplicates
            .iter()
            .filter(|d| visible(d.a) && visible(d.b))
            .peekable();
        let playable = matches!(data.audio, AudioSource::Available { .. });
        duplicates.peek()?;
        let theme = cx.theme();
        let locale = i18n::locale(cx);
        let label = |id: SpeakerId| speaker_label_in(locale, &data.meeting, id, &data.people);
        let rows = duplicates.enumerate().map(|(ix, d)| {
            let (a, b) = (d.a, d.b);
            let (a_label, b_label) = (label(a), label(b));
            let description = d.text_in(locale, &b_label, &a_label);
            let merge = button(
                ("duplicate-merge", ix),
                i18n::fmt(Key::MeetingVoiceMergeTarget, &[("target", &a_label)], cx),
                true,
                cx,
                move |this, window, cx| {
                    this.change_grouping(
                        GroupingChange::Merge {
                            kept: a,
                            members: vec![b],
                        },
                        window,
                        cx,
                    )
                },
            )
            .small()
            .accessibility_label(i18n::fmt(
                Key::MeetingVoiceMergePair,
                &[("target", &a_label), ("source", &b_label)],
                cx,
            ));
            let not_same = button(
                ("duplicate-not-same", ix),
                i18n::t(Key::MeetingVoiceNotSameButton, cx),
                true,
                cx,
                move |this, window, cx| {
                    this.change_grouping(GroupingChange::NotSame { a, b }, window, cx)
                },
            )
            .ghost()
            .small()
            .accessibility_label(i18n::fmt(
                Key::MeetingVoiceNotSamePair,
                &[("first", &b_label), ("second", &a_label)],
                cx,
            ))
            .tooltip(i18n::fmt(
                Key::MeetingVoiceNotSameHint,
                &[("first", &b_label), ("second", &a_label)],
                cx,
            ));
            div()
                .id(("duplicate", ix))
                .role(Role::ListItem)
                .aria_label(description.clone())
                .flex()
                .flex_col()
                .gap_1()
                .py_1()
                .child(div().text_role(TextRole::Reading).child(description))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .when(playable, |actions| {
                            actions
                                .child(self.sample_button(
                                    ("duplicate-play-b", ix),
                                    b,
                                    &b_label,
                                    cx,
                                ))
                                .child(self.sample_button(
                                    ("duplicate-play-a", ix),
                                    a,
                                    &a_label,
                                    cx,
                                ))
                        })
                        .child(merge)
                        .child(not_same),
                )
        });
        // The heading sits beside the list it names, not in it, so no node
        // nests another with its text (INS-01).
        Some(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_3()
                .rounded(theme.radius_lg)
                .border_1()
                .border_color(theme.warning)
                .child(crate::ui::heading(
                    "duplicates-heading",
                    i18n::t(Key::ReviewDuplicates, cx),
                ))
                .child(
                    text_line(
                        "duplicates-explanation",
                        Role::Label,
                        i18n::t(Key::MeetingVoiceMergeHelp, cx),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(theme.muted_foreground),
                )
                .child(
                    div()
                        .id("possible-duplicates")
                        .role(Role::List)
                        .aria_label(i18n::t(Key::MeetingVoicePairs, cx))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(rows),
                ),
        )
    }

    fn select_speaker(&mut self, speaker: SpeakerId, cx: &mut Context<Self>) {
        if self.selected_speaker != Some(speaker) {
            self.selected_speaker = Some(speaker);
            cx.notify();
        }
    }

    fn reveal_speaker(&self, index: usize) {
        if let Some(bounds) = self.speaker_rows_bounds.bounds_for_item(index) {
            let viewport = self.rail_scroll.bounds();
            let mut delta = gpui::Pixels::ZERO;
            if bounds.top() < viewport.top() {
                delta = viewport.top() - bounds.top();
            } else if bounds.bottom() > viewport.bottom() {
                delta = -((bounds.bottom() - viewport.bottom()).min(bounds.top() - viewport.top()));
            }
            let mut offset = self.rail_scroll.offset();
            offset.y += delta;
            self.rail_scroll.set_offset(offset);
        }
    }

    fn page_speaker(&self, index: usize, last: usize, down: bool) -> usize {
        let Some(current) = self.speaker_rows_bounds.bounds_for_item(index) else {
            return step(index, last + 1, down);
        };
        let page = self.rail_scroll.bounds().size.height.max(px(1.));
        let distance = |other| {
            self.speaker_rows_bounds
                .bounds_for_item(other)
                .map_or(Pixels::ZERO, |bounds| (bounds.top() - current.top()).abs())
        };
        if down {
            ((index + 1)..=last)
                .find(|&other| distance(other) >= page)
                .unwrap_or(last)
        } else {
            (0..index)
                .rev()
                .find(|&other| distance(other) >= page)
                .unwrap_or(0)
        }
    }

    fn speaker_key(&mut self, key: ReviewKey, window: &mut Window, cx: &mut Context<Self>) {
        if self.naming.is_some() || self.speaker_menu.is_some() {
            return;
        }
        let Some(data) = &self.data else { return };
        let Some(index) = data
            .speakers
            .iter()
            .position(|row| Some(row.id) == self.selected_speaker)
        else {
            return;
        };
        let row = &data.speakers[index];
        let speaker = row.id;
        let decision = Decision::of(row);
        match key {
            ReviewKey::Up | ReviewKey::Down => {
                let next = step(index, data.speakers.len(), key == ReviewKey::Down);
                self.select_speaker(data.speakers[next].id, cx);
                self.reveal_speaker(next);
                self.speaker_list_focus.focus(window, cx);
            }
            ReviewKey::Accept if decision == Decision::Dismissed => {
                self.set_dismissed(speaker, false, window, cx);
            }
            ReviewKey::Accept
                if decision == Decision::Unnamed || decision == Decision::Confirmed =>
            {
                self.start_naming(speaker, window, cx);
            }
            ReviewKey::Reject if decision == Decision::Confirmed => {
                if let Some(person) = row.confirmed_person.clone() {
                    self.unconfirm_speaker(speaker, person, window, cx);
                }
            }
            ReviewKey::Accept | ReviewKey::Reject if decision != Decision::Dismissed => {
                if let Some(person) = row.proposal.as_ref().map(|p| p.person_id.clone()) {
                    if key == ReviewKey::Accept {
                        self.accept_proposal(speaker, person, window, cx);
                    } else {
                        self.reject_proposal(speaker, person, window, cx);
                    }
                }
            }
            ReviewKey::Name if decision != Decision::Dismissed => {
                self.start_naming(speaker, window, cx)
            }
            ReviewKey::Dismiss if decision.needs_decision() || decision == Decision::Automatic => {
                self.set_dismissed(speaker, true, window, cx);
            }
            ReviewKey::Play => self.toggle_sample(speaker, cx),
            ReviewKey::Previous | ReviewKey::Next => {
                self.step_sample(speaker, key == ReviewKey::Next, cx)
            }
            _ => {}
        }
    }

    fn on_speaker_key(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.naming.is_some() || self.speaker_menu.is_some() {
            return;
        }
        if !ev.keystroke.modifiers.modified()
            && matches!(
                ev.keystroke.key.as_str(),
                "home" | "end" | "pageup" | "pagedown"
            )
            && let Some(data) = &self.data
            && let Some(index) = data
                .speakers
                .iter()
                .position(|row| Some(row.id) == self.selected_speaker)
        {
            let last = data.speakers.len() - 1;
            let next = match ev.keystroke.key.as_str() {
                "home" => 0,
                "end" => last,
                key => self.page_speaker(index, last, key == "pagedown"),
            };
            self.select_speaker(data.speakers[next].id, cx);
            self.reveal_speaker(next);
            self.speaker_list_focus.focus(window, cx);
            cx.stop_propagation();
            return;
        }
        let Some(key) = review_key(&ev.keystroke) else {
            return;
        };
        if matches!(
            key,
            ReviewKey::First | ReviewKey::Last | ReviewKey::PageUp | ReviewKey::PageDown
        ) {
            return;
        }
        if matches!(key, ReviewKey::Accept | ReviewKey::Play)
            && !self.speaker_list_focus.is_focused(window)
        {
            return;
        }
        cx.stop_propagation();
        self.speaker_key(key, window, cx);
    }

    pub(super) fn speaker_has_menu(&self, row: &SpeakerRow, data: &MeetingData) -> bool {
        Decision::of(row).more_dismiss()
            || (Decision::of(row) == Decision::Confirmed && row.confirmed_person.is_some())
            || row.merged.is_some()
            || data
                .grouping
                .merge_targets
                .get(&row.id)
                .is_some_and(|targets| data.speakers.iter().any(|row| targets.contains(&row.id)))
    }

    pub(super) fn close_speaker_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(open) = self.speaker_menu.take() {
            open.popup.restore_focus(window, cx);
            cx.notify();
        }
    }

    fn open_speaker_menu(
        &mut self,
        speaker: SpeakerId,
        position: Option<Point<Pixels>>,
        from_button: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(data) = &self.data else { return };
        let Some(index) = data.speakers.iter().position(|row| row.id == speaker) else {
            return;
        };
        let row = &data.speakers[index];
        if !self.speaker_has_menu(row, data) {
            return;
        }
        let opener = if from_button {
            self.speaker_focus[&(speaker, SpeakerControl::More)].clone()
        } else {
            self.speaker_list_focus.clone()
        };
        let viewport = self.rail_scroll.bounds();
        let position = position.unwrap_or_else(|| {
            self.speaker_rows_bounds
                .bounds_for_item(index)
                .map_or(viewport.origin, |bounds| {
                    point(
                        bounds.left() + px(12.),
                        bounds.bottom().clamp(viewport.top(), viewport.bottom()),
                    )
                })
        });
        let fence = SpeakerFence::of(&data.meeting);
        let dismiss_speaker = Decision::of(row).more_dismiss();
        let unconfirm_person = (Decision::of(row) == Decision::Confirmed)
            .then(|| row.confirmed_person.clone())
            .flatten();
        let locale = i18n::locale(cx);
        let source_name = row.label_in(locale);
        let group = row.merged.as_ref().map(|group| group.group_id.clone());
        let targets = data
            .grouping
            .merge_targets
            .get(&speaker)
            .into_iter()
            .flatten()
            .filter_map(|target| data.speakers.iter().find(|row| row.id == *target))
            .map(|row| (row.id, row.label_in(i18n::locale(cx)), row.talk_s))
            .collect::<Vec<_>>();
        self.end_naming(cx);
        self.select_speaker(speaker, cx);
        let view = cx.weak_entity();
        let command = {
            let fence = fence.clone();
            let opener = opener.clone();
            move |command: MenuCommand| {
                let view = view.clone();
                let fence = fence.clone();
                let opener = opener.clone();
                move |window: &mut Window, cx: &mut App| {
                    let _ = view.update(cx, |this, cx| {
                        if this.speakers_visible() && this.shown_fence() == Some(fence.clone()) {
                            opener.focus(window, cx);
                            this.close_speaker_menu(window, cx);
                            match &command {
                                MenuCommand::Dismiss => {
                                    this.set_dismissed(speaker, true, window, cx)
                                }
                                MenuCommand::Unconfirm(person) => {
                                    this.unconfirm_speaker(speaker, person.clone(), window, cx)
                                }
                                MenuCommand::Group(change) => {
                                    this.change_grouping(change.clone(), window, cx)
                                }
                            }
                        }
                    });
                }
            }
        };
        let name = i18n::fmt_in(locale, Key::MeetingVoiceMore, &[("voice", &source_name)]);
        let popup = kit::RowPopup::open(
            position,
            &opener,
            name,
            window,
            cx,
            |menu| {
                menu.when(dismiss_speaker, |menu| {
                    menu.item(
                        kit::MenuItem::new(i18n::t_in(locale, Key::ReviewCantTell))
                            .on_click(command(MenuCommand::Dismiss)),
                    )
                })
                .when_some(unconfirm_person, |menu, person| {
                    menu.item(
                        kit::MenuItem::new(i18n::t_in(locale, Key::ReviewNotThis))
                            .on_click(command(MenuCommand::Unconfirm(person))),
                    )
                })
                .when(!targets.is_empty(), |menu| {
                    let command = command.clone();
                    menu.submenu(
                        i18n::t_in(locale, Key::MeetingVoiceMergeInto),
                        move |menu| {
                            targets.iter().fold(menu, |menu, (target, name, time)| {
                                let label =
                                    format!("{name} · {}", speech_time_in(locale, *time, false));
                                let kept = *target;
                                menu.item(
                                    kit::MenuItem::new(label)
                                        .id(("speaker-merge-target-label", kept.number() as usize))
                                        .accessible_name(i18n::fmt_in(
                                            locale,
                                            Key::MeetingVoiceMergeAction,
                                            &[("source", &source_name), ("target", name)],
                                        ))
                                        .on_click(command(MenuCommand::Group(
                                            GroupingChange::Merge {
                                                kept,
                                                members: vec![speaker],
                                            },
                                        ))),
                                )
                            })
                        },
                    )
                })
                .when_some(group, |menu, group| {
                    menu.item(
                        kit::MenuItem::new(i18n::t_in(locale, Key::MeetingVoiceUnmerge)).on_click(
                            command(MenuCommand::Group(GroupingChange::Unmerge { group })),
                        ),
                    )
                })
            },
            Self::close_speaker_menu,
        );
        self.speaker_menu = Some(OpenSpeakerMenu {
            speaker,
            fence,
            popup,
        });
        cx.notify();
    }

    pub(super) fn toggle_speaker_details(
        &mut self,
        speaker: SpeakerId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(opener) = self
            .speaker_focus
            .get(&(speaker, SpeakerControl::Details))
            .cloned()
        else {
            return;
        };
        self.set_tab(MeetingTab::Speakers, cx);
        self.select_speaker(speaker, cx);
        if let Some((id, popover)) = self.speaker_details.as_ref()
            && *id == speaker
        {
            popover.toggle(window, cx);
            cx.notify();
            return;
        }
        if let Some((_, popover)) = self.speaker_details.take() {
            popover.dismiss(window, cx);
        }
        let popover = kit::KitPopover::new(opener, cx);
        popover.toggle(window, cx);
        self.speaker_details = Some((speaker, popover));
        cx.notify();
    }

    pub(super) fn speaker_naming_trigger(
        &self,
        speaker: SpeakerId,
        anchor: Option<ElementId>,
        trigger: impl IntoElement,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        if let Some(session) = self.naming.as_ref().filter(|session| {
            session.target == NamingTarget::Speaker(speaker) && session.speaker_anchor == anchor
        }) && let Some(popover) = &session.popover
        {
            let id = speaker.number() as usize;
            let voice = voice_label_in(i18n::locale(cx), speaker);
            popover.render(
                ("speaker-naming", id),
                trigger,
                voice.clone(),
                kit::stack()
                    .child(crate::ui::heading(
                        ("speaker-naming-voice", id),
                        voice.clone(),
                    ))
                    .child(crate::ui::naming_popover::scope_note(
                        ("speaker-naming-scope", id),
                        i18n::fmt(Key::ReviewAllLines, &[("voice", &voice)], cx),
                    ))
                    .child(session.picker.clone()),
                window,
                cx,
            )
        } else {
            trigger.into_any_element()
        }
    }

    fn speaker_row(
        &self,
        row: &SpeakerRow,
        index: usize,
        data: &MeetingData,
        total_speech: f64,
        window: &Window,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let speaker = row.id;
        let key = sample_key(speaker);
        let id = speaker.number() as usize;
        let selected = self.selected_speaker == Some(speaker);
        let focused = self.speaker_list_focus.is_focused(window);
        let selection_focused = self.speaker_list_focus.contains_focused(window, cx);
        let focus = |control| &self.speaker_focus[&(speaker, control)];
        let decision = Decision::of(row);
        let (tone, state) = if data
            .voice_review
            .as_ref()
            .is_ok_and(|review| review.too_short.contains(&speaker))
        {
            (BadgeTone::Outline, i18n::t(Key::ReviewTooShort, cx).into())
        } else {
            decision.badge(row, i18n::locale(cx))
        };
        let primary = |button: Button, control| {
            button.when(
                selected && decision.primary_control() == control,
                |button| kit::primary(button, false, cx),
            )
        };
        let label = &row.label_in(i18n::locale(cx));
        let aria = format!(
            "{label}, {state}, {}",
            metadata_in(i18n::locale(cx), row, true)
        );
        let caption = kit::row_metadata_colour(selected, cx);
        let playable = matches!(data.audio, AudioSource::Available { .. });
        let samples = SampleControls {
            key: &key,
            speaker: label,
            clips: &row.samples,
            playable,
            tab_stop: selected,
            keyboard: Some(crate::views::speaker_review::SampleKeyboard {
                actions: [&PlaySample, &PreviousSample, &NextSample],
                context: "SpeakerList",
            }),
        };
        let hint = |button, action: &dyn gpui::Action, tooltip: &str| {
            shortcut(
                button,
                selected,
                action,
                tooltip,
                &self.speaker_list_focus,
                window,
            )
        };
        let mut actions = div()
            .flex()
            .flex_wrap()
            .min_w_0()
            .gap(kit::SPACE_2)
            .items_center();
        let sample_controls = (playable && !row.samples.is_empty()).then(|| {
            samples.buttons(
                ("speaker-samples", id),
                &self.sample_cursor,
                &self.samples,
                cx,
                move |this: &mut Self, _, cx| {
                    this.select_speaker(speaker, cx);
                    this.toggle_sample(speaker, cx);
                },
                move |this: &mut Self, forward, _, cx| {
                    this.select_speaker(speaker, cx);
                    this.step_sample(speaker, forward, cx);
                },
            )
        });
        let reference_origin = ReferenceVoiceOrigin::Speaker(speaker);
        let proposal = row
            .proposal
            .as_ref()
            .filter(|_| decision != Decision::Dismissed);
        if let Some(proposal) = proposal {
            let accept = proposal.person_id.clone();
            let reject = accept.clone();
            let name = proposal.name_in(i18n::locale(cx));
            let accept_name = if decision == Decision::Automatic {
                i18n::fmt(Key::MeetingVoiceAcceptAuto, &[("name", name)], cx)
            } else {
                i18n::fmt(
                    Key::MeetingVoiceAccept,
                    &[
                        ("name", name),
                        ("voice", &voice_label_in(i18n::locale(cx), speaker)),
                    ],
                    cx,
                )
            };
            let reject_tip = i18n::fmt(Key::MeetingVoiceRejectTip, &[("name", name)], cx);
            actions = actions
                .child(hint(
                    primary(
                        button(
                            ("speaker-accept", id),
                            i18n::t(Key::ReviewAccept, cx),
                            true,
                            cx,
                            move |this, window, cx| {
                                this.select_speaker(speaker, cx);
                                this.accept_proposal(speaker, accept.clone(), window, cx);
                            },
                        )
                        .small()
                        .icon(gpui::assets::IconName::Check)
                        .tab_stop(selected)
                        .track_focus(focus(SpeakerControl::Accept))
                        .accessibility_label(accept_name)
                        .when(decision == Decision::Automatic, |button| button.ghost()),
                        SpeakerControl::Accept,
                    ),
                    &Decide,
                    i18n::t(Key::MeetingVoiceLearnTip, cx),
                ))
                .child(hint(
                    button(
                        ("speaker-reject", id),
                        i18n::t(Key::ReviewReject, cx),
                        true,
                        cx,
                        move |this, window, cx| {
                            this.select_speaker(speaker, cx);
                            this.reject_proposal(speaker, reject.clone(), window, cx);
                        },
                    )
                    .small()
                    .ghost()
                    .tab_stop(selected)
                    .track_focus(focus(SpeakerControl::Reject))
                    .accessibility_label(i18n::fmt(
                        Key::MeetingVoiceReject,
                        &[
                            ("name", name),
                            ("voice", &voice_label_in(i18n::locale(cx), speaker)),
                        ],
                        cx,
                    )),
                    &Reject,
                    &reject_tip,
                ))
                .children(
                    self.reference_voice_button(
                        ("speaker-reference-voice", id),
                        data,
                        &proposal.person_id,
                        name,
                        reference_origin,
                        cx,
                    )
                    .map(|button| button.tab_stop(selected)),
                );
        }
        if decision != Decision::Dismissed {
            let named = matches!(decision, Decision::Confirmed | Decision::Automatic);
            let (visible, name) = if named {
                (
                    i18n::t(Key::MeetingVoiceChange, cx),
                    i18n::fmt(Key::MeetingVoiceChangeFor, &[("voice", label)], cx),
                )
            } else {
                (
                    i18n::t(Key::ReviewName, cx),
                    i18n::fmt(Key::MeetingVoiceNameFor, &[("voice", label)], cx),
                )
            };
            let name_button = button(
                ("speaker-name", id),
                visible,
                true,
                cx,
                move |this, window, cx| {
                    this.select_speaker(speaker, cx);
                    this.start_naming(speaker, window, cx);
                },
            )
            .small()
            .accessibility_label(name)
            .tab_stop(selected)
            .track_focus(focus(SpeakerControl::Name))
            .when(decision != Decision::Unnamed, |button| button.ghost());
            let trigger = primary(name_button, SpeakerControl::Name).children(
                selected
                    .then(|| Kbd::binding_for_action_in(&Name, &self.speaker_list_focus, window))
                    .flatten(),
            );
            actions =
                actions.child(self.speaker_naming_trigger(speaker, None, trigger, window, cx));
            if decision == Decision::Confirmed
                && let Some(person) = row.confirmed_person.clone()
            {
                let tip = i18n::fmt(Key::MeetingVoiceRemoveTip, &[("name", label)], cx);
                actions = actions.child(hint(
                    button(
                        ("speaker-unconfirm", id),
                        i18n::t(Key::ReviewNotThis, cx),
                        true,
                        cx,
                        move |this, window, cx| {
                            this.select_speaker(speaker, cx);
                            this.unconfirm_speaker(speaker, person.clone(), window, cx);
                        },
                    )
                    .small()
                    .ghost()
                    .tab_stop(selected)
                    .track_focus(focus(SpeakerControl::Unconfirm))
                    .accessibility_label(i18n::fmt(
                        Key::MeetingVoiceUnconfirm,
                        &[
                            ("name", label),
                            ("voice", &voice_label_in(i18n::locale(cx), speaker)),
                        ],
                        cx,
                    )),
                    &Reject,
                    &tip,
                ));
            }
        }
        if matches!(decision, Decision::Dismissed | Decision::Unnamed) {
            let restore = decision == Decision::Dismissed;
            let (visible, name) = if restore {
                (
                    i18n::t(Key::ReviewRestore, cx),
                    i18n::fmt(Key::ReviewRestoreHelp, &[("label", label)], cx),
                )
            } else {
                (
                    i18n::t(Key::ReviewCantTell, cx),
                    i18n::fmt(Key::MeetingVoiceDismiss, &[("voice", label)], cx),
                )
            };
            let review_button = button(
                (
                    if restore {
                        "speaker-restore"
                    } else {
                        "speaker-dismiss"
                    },
                    id,
                ),
                visible,
                true,
                cx,
                move |this, window, cx| {
                    this.select_speaker(speaker, cx);
                    this.set_dismissed(speaker, !restore, window, cx);
                },
            )
            .small()
            .ghost()
            .tab_stop(selected)
            .track_focus(focus(SpeakerControl::Review))
            .accessibility_label(name.clone());
            actions = actions.child(hint(
                primary(review_button, SpeakerControl::Review),
                if restore {
                    &Decide as &dyn gpui::Action
                } else {
                    &Dismiss
                },
                &name,
            ));
        }
        let has_menu = self.speaker_has_menu(row, data);
        if has_menu {
            let name = i18n::fmt(Key::MeetingVoiceMore, &[("voice", label)], cx);
            let more = Button::new(("speaker-more", id))
                .icon(gpui::assets::IconName::Ellipsis)
                .small()
                .ghost()
                .tab_stop(selected)
                .track_focus(focus(SpeakerControl::More))
                .accessibility_label(name.clone())
                .aria_expanded(
                    self.speaker_menu
                        .as_ref()
                        .is_some_and(|menu| menu.speaker == speaker),
                )
                .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                    this.open_speaker_menu(speaker, Some(ev.position()), true, window, cx);
                    cx.stop_propagation();
                }));
            actions = actions.child(hint(more, &OpenRowMenu, &name));
        }
        if let Some(segment) = row
            .transcript_segment
            .filter(|_| !playable || row.samples.is_empty())
        {
            actions = actions.child(
                button(
                    ("speaker-transcript", id),
                    i18n::t(Key::MeetingVoiceTranscript, cx),
                    true,
                    cx,
                    move |this: &mut Self, window, cx| {
                        this.set_tab(MeetingTab::Transcript, cx);
                        this.reveal_transcript_segment(segment, true, window, cx);
                        cx.stop_propagation();
                    },
                )
                .ghost()
                .small()
                .tab_stop(selected)
                .accessibility_label(i18n::fmt(
                    Key::MeetingVoiceTranscriptFor,
                    &[("voice", label)],
                    cx,
                )),
            );
        }
        let detail_popover = self
            .speaker_details
            .as_ref()
            .filter(|(id, popover)| *id == speaker && popover.is_open(cx))
            .map(|(_, popover)| popover);
        let details = kit::text_action(
            ("speaker-details", id),
            label.clone(),
            cx,
            move |this, window, cx| this.toggle_speaker_details(speaker, window, cx),
        )
        .accessibility_label(if detail_popover.is_some() {
            i18n::fmt(Key::MeetingVoiceControlsClose, &[("voice", label)], cx)
        } else {
            i18n::fmt(Key::MeetingVoiceControlsOpen, &[("voice", label)], cx)
        })
        .track_focus(focus(SpeakerControl::Details))
        .tab_stop(selected);
        let controls = kit::stack()
            .id(("speaker-controls", id))
            .key_context("SpeakerActions")
            .w_full()
            .min_w_0()
            .items_stretch()
            .gap(kit::SPACE_1)
            .children(sample_controls)
            .child(actions);
        let (heading, controls) = if let Some(popover) = detail_popover {
            let heading = popover.render(
                ("speaker-details-popover", id),
                details,
                i18n::fmt(Key::MeetingVoiceControls, &[("voice", label)], cx),
                || {
                    kit::stack()
                        .child(crate::ui::heading(
                            ("speaker-details-title", id),
                            label.clone(),
                        ))
                        .child(controls)
                        .children(samples.status(
                            ("speaker-details-sample-status", id),
                            &self.samples,
                            cx,
                        ))
                        .children(samples.line(
                            ("speaker-details-sample-line", id),
                            &self.sample_cursor,
                            cx,
                        ))
                        .into_any_element()
                },
                window,
                cx,
            );
            (heading.into_any_element(), None)
        } else {
            (details.into_any_element(), Some(controls))
        };
        let conflict = visible_conflict(&data.meeting, speaker);
        let base = div()
            .id(("speaker", id))
            .role(Role::ListItem)
            .aria_label(aria)
            .in_set(index, data.speakers.len())
            .when(selected && focused, |row| row.aria_active_descendant())
            .flex()
            .flex_col()
            .gap_1()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.select_speaker(speaker, cx);
                this.speaker_list_focus.focus(window, cx);
            }))
            .when(has_menu, |row| {
                row.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                        this.open_speaker_menu(speaker, Some(ev.position), false, window, cx);
                        cx.stop_propagation();
                        window.prevent_default();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, ev: &gpui::MouseDownEvent, window, cx| {
                        if ev.modifiers.control
                            && NativePlatform::host_platform()
                                == broscribe_platform::HostPlatform::MacOs
                        {
                            this.open_speaker_menu(speaker, Some(ev.position), false, window, cx);
                            cx.stop_propagation();
                            window.prevent_default();
                        }
                    }),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(heading)
                    .child(kit::badge(tone, state, cx)),
            )
            .child(
                div()
                    .id(("speaker-talk", id))
                    .spoken(Role::Label, metadata_in(i18n::locale(cx), row, true))
                    .whitespace_normal()
                    .text_role(TextRole::Caption)
                    .text_color(caption)
                    .child(metadata_in(i18n::locale(cx), row, false))
                    .test_support(),
            )
            .when(total_speech > 0., |item| {
                let share = crate::ui::format::percent_in(
                    i18n::locale(cx),
                    (row.talk_s.max(0.) * 100. / total_speech).round() as u8,
                );
                item.child(
                    text_line(
                        ("speaker-share", id),
                        Role::Label,
                        i18n::fmt(Key::ReviewSpeech, &[("duration", &share)], cx),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(caption),
                )
            })
            .children(conflict.map(|conflict| {
                let names = identity_conflict_names(i18n::locale(cx), conflict, &data.people);
                let note = crate::views::review::conflict_message(
                    speaker,
                    conflict,
                    |id| names[id].clone(),
                    cx,
                );
                text_line(("speaker-identity-conflict", id), Role::Label, note)
                    .text_role(TextRole::Caption)
                    .text_color(caption)
            }))
            .children(conflict.and_then(|conflict| {
                let names = identity_conflict_names(i18n::locale(cx), conflict, &data.people);
                let mut buttons = conflict
                    .people()
                    .enumerate()
                    .filter_map(|(ix, person)| {
                        self.reference_voice_button(
                            ("speaker-conflict-reference", ix),
                            data,
                            person,
                            &names[person],
                            reference_origin,
                            cx,
                        )
                        .map(|button| button.tab_stop(selected))
                    })
                    .peekable();
                buttons
                    .peek()
                    .is_some()
                    .then(|| div().flex().flex_wrap().gap(kit::SPACE_2).children(buttons))
            }))
            .children(controls)
            .children(
                self.reference_voice_status(
                    ("speaker-reference-status", id),
                    reference_origin,
                    conflict
                        .into_iter()
                        .flat_map(|conflict| conflict.people())
                        .chain(proposal.map(|proposal| &proposal.person_id)),
                    cx,
                ),
            )
            .when(playable && row.samples.is_empty(), |row| {
                row.child(
                    text_line(
                        ("speaker-no-sample", id),
                        Role::Label,
                        i18n::t(Key::ReviewNoSample, cx),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(caption),
                )
            })
            .children(samples.status(("speaker-sample-status", id), &self.samples, cx))
            .children(samples.line(("speaker-sample-line", id), &self.sample_cursor, cx))
            .children(data.activity.get(&speaker).map(|evidence| {
                use crate::views::activity_evidence::{self, Action};
                let interval = self
                    .activity_cursor
                    .filter(|(s, _)| *s == speaker)
                    .map_or(0, |(_, i)| i);
                activity_evidence::line(
                    id,
                    evidence,
                    interval,
                    selected,
                    label,
                    cx,
                    move |this, action, window, cx| {
                        this.select_speaker(speaker, cx);
                        match action {
                            Action::Select(i) => {
                                this.activity_cursor = Some((speaker, i));
                                cx.notify();
                            }
                            Action::Open(at) => {
                                this.open_transcript_time(at, Some(speaker), window, cx);
                            }
                        }
                    },
                )
            }))
            .when(!self.voice_review_owns_status(speaker), |row| {
                row.children(self.naming_edit_line(
                    EditTarget::Speaker(speaker),
                    ("speaker-status", id),
                    cx,
                ))
                .children(
                    self.undo
                        .as_ref()
                        .filter(|undo| undo.speaker == speaker)
                        .map(|undo| {
                            button(
                                ("undo-dismiss", id),
                                i18n::t(Key::MenuEditUndo, cx),
                                true,
                                cx,
                                |this, window, cx| this.undo_dismiss(window, cx),
                            )
                            .ghost()
                            .small()
                            .tab_stop(selected)
                            .accessibility_label(i18n::fmt(
                                Key::ReviewUndoReturn,
                                &[("voice", &self.speaker_label(undo.speaker, cx))],
                                cx,
                            ))
                        }),
                )
            });
        kit::selected_row(base, selected, selection_focused, cx)
    }

    fn speakers_without_evidence(
        &self,
        data: &MeetingData,
        cx: &Context<Self>,
    ) -> Option<Stateful<Div>> {
        let rows = &data.speakers_without_evidence;
        if rows.is_empty() {
            return None;
        }
        let title = i18n::t(Key::ReviewWithout, cx);
        let heading = format!(
            "{title} ({})",
            crate::ui::format::count_in(i18n::locale(cx), rows.len() as u64)
        );
        Some(
            div()
                .id("speakers-without-evidence")
                .role(Role::Group)
                .aria_label(title)
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    kit::disclosure(
                        "speakers-without-evidence-toggle",
                        heading,
                        self.show_speakers_without_evidence,
                        cx,
                        |this, _, cx| {
                            this.show_speakers_without_evidence =
                                !this.show_speakers_without_evidence;
                            cx.notify();
                        },
                    )
                    .track_focus(&self.speaker_disclosure_focus),
                )
                .when(self.show_speakers_without_evidence, |section| {
                    section
                        .child(
                            text_line(
                                "speakers-without-evidence-hint",
                                Role::Label,
                                i18n::t(Key::MeetingVoiceNoSamples, cx),
                            )
                            .text_role(TextRole::Caption)
                            .text_color(cx.theme().muted_foreground),
                        )
                        .child(
                            div()
                                .id("speakers-without-evidence-list")
                                .role(Role::List)
                                .aria_label(title)
                                .children(rows.iter().map(|row| {
                                    text_line(
                                        ("speaker-without-evidence", row.id.number() as usize),
                                        Role::ListItem,
                                        format!(
                                            "{} · {}",
                                            row.label_in(i18n::locale(cx)),
                                            speech_time_in(i18n::locale(cx), row.talk_s, false)
                                        ),
                                    )
                                    .aria_label(format!(
                                        "{}, {}",
                                        row.label_in(i18n::locale(cx)),
                                        speech_time_in(i18n::locale(cx), row.talk_s, true)
                                    ))
                                    .px_3()
                                    .py_2()
                                })),
                        )
                }),
        )
    }

    pub(super) fn speakers(
        &self,
        data: &MeetingData,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let empty = data.speakers.is_empty() && data.speakers_without_evidence.is_empty();
        let caption = |id, role, words: String| {
            text_line(id, role, words)
                .text_role(TextRole::Caption)
                .text_color(cx.theme().muted_foreground)
        };
        if !data.meeting.import_kind.is_meeting() {
            return caption(
                "speakers-empty",
                Role::Status,
                i18n::t(Key::MeetingVoiceOff, cx).into(),
            )
            .into_any_element();
        }
        let total_speech = data
            .speakers
            .iter()
            .chain(&data.speakers_without_evidence)
            .map(|speaker| speaker.talk_s.max(0.))
            .sum();
        let list = div()
            .id("speaker-list")
            .role(Role::List)
            .aria_label(i18n::t(Key::MeetingVoiceList, cx))
            .set_size(data.speakers.len())
            .aria_keyshortcuts("Enter R N D ArrowUp ArrowDown ArrowLeft ArrowRight Space")
            .track_focus(&self.speaker_list_focus.clone().tab_index(0).tab_stop(true))
            .track_scroll(&self.speaker_rows_bounds)
            .key_context("SpeakerList")
            .flex()
            .flex_col()
            .capture_key_down(cx.listener(Self::on_speaker_key))
            .on_action(cx.listener(|this, _: &Decide, window, cx| {
                if this.speaker_list_focus.is_focused(window) {
                    this.speaker_key(ReviewKey::Accept, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &PlaySample, window, cx| {
                if this.speaker_list_focus.is_focused(window) {
                    this.speaker_key(ReviewKey::Play, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &Reject, window, cx| {
                this.speaker_key(ReviewKey::Reject, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Name, window, cx| {
                this.speaker_key(ReviewKey::Name, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                this.speaker_key(ReviewKey::Dismiss, window, cx)
            }))
            .on_action(cx.listener(|this, _: &PreviousSample, window, cx| {
                this.speaker_key(ReviewKey::Previous, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextSample, window, cx| {
                this.speaker_key(ReviewKey::Next, window, cx)
            }))
            .on_action(cx.listener(|this, _: &OpenRowMenu, window, cx| {
                if this.naming.is_none()
                    && let Some(speaker) = this.selected_speaker
                {
                    this.open_speaker_menu(speaker, None, false, window, cx);
                }
            }))
            .when(empty, |list| {
                list.child(
                    caption(
                        "speakers-empty",
                        Role::Status,
                        if data.meeting.processing.status == ProcessingStatus::Done {
                            i18n::t(Key::MeetingVoiceEmpty, cx).into()
                        } else {
                            i18n::t(Key::MeetingVoiceWait, cx).into()
                        },
                    )
                    .p_2(),
                )
            })
            .children(data.speakers.iter().enumerate().map(|(index, row)| {
                kit::focus_target(
                    self.speaker_row(row, index, data, total_speech, window, cx)
                        .test_support(),
                )
            }));
        div()
            .id("speakers")
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .child(
                div()
                    .id("speakers-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .gap_2()
                    .px_4()
                    .py_2()
                    .when_some(
                        unavailable_audio(&data.audio, cx).filter(|_| !data.speakers.is_empty()),
                        |view, reason| {
                            view.child(caption("speakers-no-audio", Role::Status, reason.into()))
                        },
                    )
                    .when(!data.speakers.is_empty(), |view| {
                        let can_identify = data
                            .voice_review
                            .as_ref()
                            .is_ok_and(|review| review.needs_names.len() > 1);
                        view.child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap(kit::SPACE_2)
                                .child(
                                    caption(
                                        "speakers-count",
                                        Role::Status,
                                        speaker_count(data, cx),
                                    )
                                    .min_w_0()
                                    .max_w_full(),
                                )
                                .when(can_identify, |row| {
                                    let meeting = self.meeting_id.clone();
                                    row.child(
                                        button(
                                            "speakers-identify",
                                            i18n::t(Key::NavIdentifyVoices, cx),
                                            true,
                                            cx,
                                            move |this, _, cx| {
                                                let meeting = meeting.clone();
                                                this.state.update(cx, |state, cx| {
                                                    state.open_identify(Some(meeting), cx)
                                                });
                                            },
                                        )
                                        .small()
                                        .outline()
                                        .tooltip(i18n::t(Key::MeetingVoiceIdentifyTip, cx)),
                                    )
                                }),
                        )
                    })
                    .children(self.recheck_panel(cx))
                    .children(self.edit_line(&EditTarget::Speakers, "speakers-edit-status", cx))
                    .children(self.last_edit.iter().filter_map(|target| {
                        let EditTarget::Speaker(id) = target else {
                            return None;
                        };
                        (!data.speakers.iter().any(|row| row.id == *id)
                            && !self.voice_review_owns_status(*id))
                        .then(|| {
                            self.edit_line(
                                target,
                                ("removed-speaker-status", id.number() as usize),
                                cx,
                            )
                        })
                        .flatten()
                    }))
                    .children(self.duplicates_list(data, cx))
                    .when(empty || !data.speakers.is_empty(), |view| {
                        view.child(list.test_support())
                    })
                    .children(self.speakers_without_evidence(data, cx))
                    .test_support(),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        click_meeting_control, meeting_control_bounds, menu_item, open_edited, speakers_tab,
        spoken_nodes, with_recording,
    };
    use super::*;
    use crate::ui::{a11y_tree::draw_and_read, spoken_log::node};
    use crate::views::person_picker::fixtures::{self, sid};
    use broscribe_core::schema::{Segment, SpeakerGroup};
    use broscribe_platform::{HostPlatform, fakes::FakeAudioPlayer};
    use gpui::{TestAppContext, VisualTestContext};

    #[gpui::test]
    fn unavailable_audio_gets_one_status_and_no_sample_controls(cx: &mut TestAppContext) {
        let (handle, app, _, _, _dir) = open_edited(cx, |meeting, _| {
            fixtures::set_voice(meeting, 1, &fixtures::voice(1.0));
            fixtures::set_voice(meeting, 3, &fixtures::voice(0.86));
        });
        app.update(cx, |state, cx| {
            let mut config = state.config().clone();
            config.identity.insert(
                fixtures::voice_model(),
                Thresholds {
                    merge: Some(0.5),
                    auto_merge: Some(0.95),
                    ..Default::default()
                },
            );
            state.set_config(config, cx);
        });
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        for (audio, reason) in [
            (
                AudioSource::NoRecording,
                "Voice samples can't be played: this meeting has no recording.",
            ),
            (
                AudioSource::Deleted,
                "Voice samples can't be played: the audio was deleted. Names and the transcript stay.",
            ),
            (
                AudioSource::Missing { path: None },
                "Voice samples can't be played until the recording file is back.",
            ),
        ] {
            handle
                .update(&mut visual, |view, _, cx| {
                    let data = view.data.as_mut().unwrap();
                    assert_eq!(data.grouping.duplicates.len(), 1);
                    data.audio = audio;
                    cx.notify();
                })
                .unwrap();
            let tree = visual.update(draw_and_read);
            assert_eq!(
                tree.read(tree.find("speakers-no-audio")),
                ("Status", reason)
            );
            assert!(
                tree.nodes
                    .iter()
                    .all(|node| !node
                        .element_id
                        .as_deref()
                        .is_some_and(|id| id.starts_with("sample-play-")
                            || id.starts_with("duplicate-play-")))
            );
            assert!(tree.all("speakers-no-audio").len() == 1);
        }
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("duplicates-heading")),
            ("Heading", "Possible duplicates")
        );
        assert_eq!(
            tree.read(tree.find("possible-duplicates")),
            ("List", "Possible duplicate pairs")
        );
        assert_eq!(
            tree.read(tree.find("duplicate-0")).1,
            "Voice 3 may be the same person as Voice 1 · voice 0.86"
        );
        assert_eq!(
            tree.read(tree.find("duplicate-merge-0")),
            ("Button", "Merge into Voice 1: Voice 3")
        );
        let distinct = tree.assert_button_label("duplicate-not-same-0", "Not the same person");
        assert_eq!(
            distinct.description,
            "Voice 3 and Voice 1 are not the same person"
        );
        assert!(
            tree.read(tree.find("duplicates-explanation"))
                .1
                .contains("Unmerge undoes it")
        );
        assert!(
            meeting_control_bounds(&mut visual, "duplicate-merge-0").top()
                < meeting_control_bounds(&mut visual, "speaker-list").top()
        );
    }

    #[gpui::test]
    fn decision_badges_and_actions_follow_assignment(cx: &mut TestAppContext) {
        use broscribe_core::schema::Speaker;
        let (handle, _, _, _, _dir) = open_edited(cx, |meeting, people| {
            meeting.speakers[0].assignment = Assignment::Confirmed;
            meeting.speakers[0].person_id = Some(people.ana.clone());
            meeting.speakers[2].assignment = Assignment::Auto;
            meeting.speakers[2].person_id = Some(people.ana_other.clone());
            meeting.speakers[2].score = Some(0.90);
            for (n, talk) in [(4, 9.), (5, 8.)] {
                let mut speaker = Speaker::new(sid(n), "t0");
                speaker.talk_s = talk;
                if n == 5 {
                    speaker.review_dismissed_at = Some(meeting.started_at);
                }
                meeting.speakers.push(speaker);
            }
            meeting.segments.push(Segment {
                original_text: None,
                speech_overlap: Vec::new(),
                id: 100,
                track: "t0".into(),
                speaker: Some(sid(4)),
                start: 18.0,
                end: 19.0,
                text: "Yes".into(),
                words: Vec::new(),
            });
        });
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(950.)));
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("speakers-count")),
            ("Status", "5 speakers · 2 need a decision")
        );
        handle
            .update(&mut visual, |view, _, _| {
                let data = view.data.as_ref().unwrap();
                for (row, (tone, words, primary)) in data.speakers.iter().zip([
                    // Named by you is teal with a check; a suggestion is
                    // dashed, like every unconfirmed mark.
                    (BadgeTone::Strong, "Named by you", SpeakerControl::Name),
                    (
                        BadgeTone::Suggested,
                        "Suggested · José Pereira",
                        SpeakerControl::Accept,
                    ),
                    (
                        BadgeTone::Neutral,
                        "Named automatically",
                        SpeakerControl::Accept,
                    ),
                    (BadgeTone::Attention, "Needs a name", SpeakerControl::Name),
                    (
                        BadgeTone::Outline,
                        "Dismissed from review",
                        SpeakerControl::Review,
                    ),
                ]) {
                    let state = Decision::of(row);
                    assert_eq!(state.badge(row, Locale::EnUs), (tone, words.into()));
                    assert_eq!(state.primary_control(), primary);
                    assert!(
                        tree.read(tree.find(&format!("speaker-{}", row.id.number())))
                            .1
                            .contains(words)
                    );
                }
            })
            .unwrap();
        for n in [1, 3] {
            let change = tree.assert_button_label(&format!("speaker-name-{n}"), "Change person…");
            assert!(change.description.is_empty());
        }
        let name = tree.assert_button_label("speaker-name-4", "Name…");
        assert_eq!(name.name, "Name… Voice 4");
        assert!(name.description.is_empty());
        assert_eq!(
            tree.read(tree.find("speaker-accept-2")),
            ("Button", "Accept José Pereira for Voice 2")
        );
        assert_eq!(
            tree.read(tree.find("speaker-accept-3")),
            ("Button", "Accept Ana Silva, named automatically")
        );
        assert_eq!(
            tree.read(tree.find("speaker-restore-5")),
            ("Button", "Restore Voice 5 to the review queue")
        );
        assert!(
            tree.all("speaker-dismiss-2").is_empty() && tree.all("speaker-dismiss-3").is_empty()
        );
        assert!(tree.all("speaker-name-5").is_empty());
    }

    #[gpui::test]
    fn selected_unnamed_speaker_has_a_primary_name_action(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |_, _| {});
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(1280.), px(1100.)));
        handle
            .update(&mut visual, |view, _, cx| view.select_speaker(sid(1), cx))
            .unwrap();
        let primary = visual.update(kit::painted_primary_actions);
        assert!(
            primary.iter().any(|id| id == "speaker-name-1"),
            "{primary:?}"
        );
        assert!(
            !primary.iter().any(|id| id == "speaker-name-3"),
            "{primary:?}"
        );
    }

    #[gpui::test]
    fn speaker_details_open_voice_controls_and_escape_returns_to_the_row(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |_, _| {});
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(1280.), px(1100.)));
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_speaker(sid(1), cx);
                view.focus_about(super::super::about::Section::Speakers, window, cx);
            })
            .unwrap();
        crate::ui::kit::dialog_gate::click(&mut visual, "speaker-details-1", Role::Button);
        let tree = visual.update(draw_and_read);
        let dialog = tree
            .nodes
            .iter()
            .position(|node| node.role == "Dialog" && node.name == "Voice controls for Voice 1")
            .unwrap();
        assert!(tree.subtree(dialog).contains(&tree.find("speaker-name-1")));
        visual.simulate_keystrokes("escape");
        let tree = visual.update(draw_and_read);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|node| node.role == "Dialog" && node.name == "Voice controls for Voice 1")
        );
        handle
            .update(&mut visual, |view, window, _| {
                assert!(view.speaker_focus[&(sid(1), SpeakerControl::Details)].is_focused(window));
            })
            .unwrap();
    }

    #[gpui::test]
    fn metadata_wraps_and_rows_align_in_talk_order(cx: &mut TestAppContext) {
        use broscribe_core::config::ReadingSize;
        let (handle, app, _, _, _dir) = open_edited(cx, |meeting, _| {
            meeting.speakers[1].talk_s = 42.0;
            meeting.speaker_groups.push(SpeakerGroup::new(
                sid(2),
                [sid(3)],
                GroupOrigin::Auto { score: 0.93 },
            ));
        });
        speakers_tab(&handle, cx);
        handle.update(cx, |view, _, _| {
            let rows = &view.data.as_ref().unwrap().speakers;
            assert_eq!(rows.iter().map(|row| row.id).collect::<Vec<_>>(), [sid(2), sid(1)]);
            assert_eq!(metadata_in(Locale::EnUs, &rows[0], false), "52 s of speech · voice 0.70 · includes Voice 3 · merged automatically · voice 0.93");
            let mut row = rows[0].clone();
            row.merged.as_mut().unwrap().origin = GroupOrigin::User;
            assert_eq!(metadata_in(Locale::EnUs, &row, false), "52 s of speech · voice 0.70 · includes Voice 3, merged by you");
        }).unwrap();
        let named = spoken_nodes(&handle, cx);
        assert_eq!(
            node(&named, "speaker-talk-2"),
            (
                Role::Label,
                "52 seconds of speech, voice 0.70, includes Voice 3, merged automatically, voice 0.93"
            )
        );
        assert_eq!(
            node(&named, "speaker-talk-1"),
            (Role::Label, "30 seconds of speech")
        );
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(950.)));
        for size in [ReadingSize::Standard, ReadingSize::Largest] {
            app.update(&mut visual, |app, cx| {
                let mut config = app.config().clone();
                config.appearance.reading_size = size;
                app.set_config(config, cx);
            });
            visual.update(draw_and_read);
            let a = meeting_control_bounds(&mut visual, "speaker-2");
            let b = meeting_control_bounds(&mut visual, "speaker-1");
            let panel = meeting_control_bounds(&mut visual, "speakers-scroll");
            assert_eq!((a.left(), a.right()), (b.left(), b.right()));
            assert!(a.left() >= panel.left() && a.right() <= panel.right());
            let talk = meeting_control_bounds(&mut visual, "speaker-talk-2");
            assert!(talk.right() <= a.right() && talk.bottom() <= a.bottom());
            assert!(a.top() < b.top());
        }
    }

    #[gpui::test]
    fn empty_tab_names_processing_and_final_empty_states(cx: &mut TestAppContext) {
        for (phase, words) in [
            (
                ProcessingStatus::Queued,
                "Speakers appear when the final transcript is ready.",
            ),
            (
                ProcessingStatus::Done,
                "No speakers were found in this recording.",
            ),
        ] {
            let (handle, _, _, _, _dir) = open_edited(cx, |meeting, _| {
                meeting.speakers.clear();
                meeting.segments.clear();
                meeting.processing.status = phase;
            });
            speakers_tab(&handle, cx);
            assert_eq!(
                node(&spoken_nodes(&handle, cx), "speakers-empty"),
                (Role::Status, words)
            );
        }
    }

    #[gpui::test]
    fn speakers_keep_playable_short_voices_and_disclose_only_missing_evidence(
        cx: &mut TestAppContext,
    ) {
        let (handle, _, lib, fixture, _dir) = open_edited(cx, |meeting, _| {
            meeting.speakers[0].talk_s = 0.5;
            meeting.segments[0].end = meeting.segments[0].start + 0.5;
            meeting
                .segments
                .retain(|segment| segment.speaker == Some(sid(1)));
            fixtures::set_voice(meeting, 3, &fixtures::voice(0.8));
            meeting.speakers[2].centroid.as_mut().unwrap().ranges = vec![[18., 18.5]];
        });
        let recording = lib.meeting_dir(&fixture.meeting).unwrap().join("audio.m4a");
        std::fs::write(&recording, b"synthetic").unwrap();
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&fixture.meeting)?;
            with_recording(&mut meeting, &fixture);
            tx.save_meeting(&meeting)
        })
        .unwrap();
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(900.), px(950.)));
        handle
            .update(&mut visual, |view, window, cx| {
                view.focus_about(super::super::about::Section::Speakers, window, cx);
            })
            .unwrap();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("speakers-count")).1,
            "2 speakers · 1 needs a decision · 1 too short to tell"
        );
        assert_eq!(
            tree.read(tree.find("speaker-talk-1")).1,
            "less than 1 second of speech"
        );
        for id in ["S1", "S3"] {
            assert!(
                tree.read(tree.find(&format!("sample-play-speaker-{id}")))
                    .1
                    .starts_with("Play")
            );
        }
        assert!(tree.all("speaker-2").is_empty());
        assert!(tree.all("speaker-without-evidence-2").is_empty());
        click_meeting_control(&mut visual, "speakers-without-evidence-toggle");
        let expanded = visual.update(draw_and_read);
        assert_eq!(
            expanded.read(expanded.find("speaker-without-evidence-2")).0,
            "ListItem"
        );

        handle
            .update(&mut visual, |view, _, cx| {
                view.data.as_mut().unwrap().audio = AudioSource::Deleted;
                cx.notify();
            })
            .unwrap();
        visual.update(draw_and_read);
        click_meeting_control(&mut visual, "speaker-transcript-1");
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(view.tab, MeetingTab::Transcript);
                assert_eq!(view.transcript_cursor, view.transcript_row(0));
            })
            .unwrap();
    }

    #[gpui::test]
    fn sample_controls_have_stable_ids_and_row_local_status(cx: &mut TestAppContext) {
        let (handle, app, lib, fixture, _dir) = open_edited(cx, |meeting, people| {
            with_recording(meeting, people);
            meeting
                .segments
                .extend([(1, 24.), (2, 30.)].map(|(n, start)| Segment {
                    original_text: None,
                    speech_overlap: Vec::new(),
                    id: n + 3,
                    track: "t0".into(),
                    speaker: Some(sid(n)),
                    start,
                    end: start + 2.0,
                    text: format!("sample {n}"),
                    words: Vec::new(),
                }));
            meeting
                .segments
                .retain(|segment| segment.speaker != Some(sid(3)));
        });
        let recording = lib.meeting_dir(&fixture.meeting).unwrap().join("audio.m4a");
        std::fs::write(&recording, b"synthetic").unwrap();
        lib.write(|tx| {
            let mut meeting = tx.library().load_meeting(&fixture.meeting)?;
            with_recording(&mut meeting, &fixture);
            tx.save_meeting(&meeting)
        })
        .unwrap();
        app.update(cx, |state, _| {
            let mut player = FakeAudioPlayer::new(60.0);
            player.native_extensions.clear();
            state.set_player(Box::new(player));
        });
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        let tree = visual.update(draw_and_read);
        let mut ids = std::collections::BTreeSet::new();
        for n in [1, 2] {
            for action in ["play", "previous", "next"] {
                let suffix = format!("-S{n}");
                let children = tree
                    .nodes
                    .iter()
                    .filter_map(|node| node.element_id.as_deref())
                    .filter(|id| {
                        id.starts_with(&format!("sample-{action}-")) && id.ends_with(&suffix)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    children.len(),
                    1,
                    "sample {action}, speaker {n}: {:?}",
                    tree.nodes
                        .iter()
                        .filter_map(|node| node.element_id.as_deref())
                        .filter(|id| id.contains("sample"))
                        .collect::<Vec<_>>()
                );
                assert!(ids.insert(children[0]));
            }
        }
        assert_eq!(ids.len(), 6);
        assert!(tree.all("sample-play-speaker-S3").is_empty());
        assert!(tree.all("speaker-3").is_empty());
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| node.role == "Status" && node.name == "1 of 2")
                .count(),
            2
        );
        // Render immediately after start, while path resolution is still queued.
        handle
            .update(&mut visual, |view, window, cx| {
                view.toggle_sample(sid(2), cx);
                let named = crate::ui::spoken_log::while_building(|| {
                    view.speakers(view.data.as_ref().unwrap(), window, cx)
                })
                .1;
                assert_eq!(
                    node(&named, "speaker-sample-status-2"),
                    (Role::Status, "Loading…")
                );
                assert!(
                    named
                        .iter()
                        .all(|(id, _, _)| id != "speaker-sample-status-1")
                );
            })
            .unwrap();
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        // The player needs a cache. Its queued preparation is still pending.
        assert_eq!(
            tree.read(tree.find("speaker-sample-status-2")),
            ("Status", "Preparing the recording for playback…")
        );
        assert!(tree.all("speaker-sample-status-1").is_empty());
        for id in ids {
            assert_eq!(tree.all(id).len(), 1);
        }
        app.update(&mut visual, |state, _| {
            state.set_player(Box::new(FakeAudioPlayer::new(60.0)))
        });
        bind_and_focus(handle, &mut visual);
        for (key, position) in [("space", "1 of 2"), ("right", "2 of 2"), ("left", "1 of 2")] {
            visual.simulate_keystrokes(key);
            visual.run_until_parked();
            let tree = visual.update(draw_and_read);
            assert_eq!(
                tree.read(tree.find("sample-position-speaker-S1")),
                ("Status", position)
            );
            handle
                .update(&mut visual, |view, _, _| {
                    assert!(view.sample_playing(sid(1)))
                })
                .unwrap();
        }
        visual.simulate_keystrokes("space");
        handle
            .update(&mut visual, |view, _, _| {
                assert!(!view.sample_playing(sid(1)));
                assert!(!view.playback.playing);
            })
            .unwrap();
    }

    fn bind_and_focus(handle: gpui::WindowHandle<MeetingView>, visual: &mut VisualTestContext) {
        handle
            .update(visual, |view, window, cx| {
                let keys = crate::ui::keymap::key_bindings_for(HostPlatform::Windows, cx);
                cx.bind_keys(keys);
                view.speaker_list_focus.focus(window, cx);
            })
            .unwrap();
        visual.update(draw_and_read);
    }

    #[gpui::test]
    fn keyboard_selection_rejects_only_the_speaker_shown_and_persists(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) = open_edited(cx, |_, _| {});
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        bind_and_focus(handle, &mut visual);
        visual.simulate_keystrokes("down");
        handle
            .update(&mut visual, |view, window, _| {
                assert_eq!(view.selected_speaker, Some(sid(2)));
                assert!(view.speaker_list_focus.is_focused(window));
            })
            .unwrap();
        visual.update(draw_and_read);
        handle
            .update(&mut visual, |view, window, cx| {
                window.focus_next(cx);
                assert!(view.speaker_focus[&(sid(2), SpeakerControl::Details)].is_focused(window));
                window.focus_next(cx);
                assert!(view.speaker_focus[&(sid(2), SpeakerControl::Accept)].is_focused(window));
                view.speaker_list_focus.focus(window, cx);
            })
            .unwrap();
        visual.simulate_keystrokes("r");
        visual.run_until_parked();
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("speaker-status-2")),
            (
                "Status",
                "Voice 2: José Pereira rejected. BroScribe won't suggest them for this speaker again."
            )
        );
        let saved = lib.load_meeting(&fixture.meeting).unwrap();
        assert_eq!(
            saved.speaker(sid(2)).unwrap().rejected_person_ids,
            [fixture.jose]
        );
        assert!(
            saved
                .speaker(sid(1))
                .unwrap()
                .rejected_person_ids
                .is_empty()
        );
        assert!(tree.all("speaker-accept-2").is_empty());
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(view.selected_speaker, Some(sid(2)))
            })
            .unwrap();
        visual.simulate_keystrokes("d");
        visual.run_until_parked();
        assert!(ops::review_dismissed(
            &lib.load_meeting(&fixture.meeting).unwrap(),
            sid(2)
        ));
        visual.update(draw_and_read);
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(!ops::review_dismissed(
            &lib.load_meeting(&fixture.meeting).unwrap(),
            sid(2)
        ));
        visual.update(draw_and_read);
        visual.simulate_keystrokes("n");
        handle
            .update(&mut visual, |view, _, _| {
                assert_eq!(
                    view.naming.as_ref().and_then(NamingSession::speaker),
                    Some(sid(2))
                );
            })
            .unwrap();
        visual.update(draw_and_read);
        visual.simulate_keystrokes("escape");
        handle
            .update(&mut visual, |view, window, _| {
                assert!(view.naming.is_none());
                assert!(view.speaker_list_focus.is_focused(window));
            })
            .unwrap();
    }

    #[gpui::test]
    fn more_right_click_and_keyboard_share_one_merge_submenu(cx: &mut TestAppContext) {
        let (handle, _, _, _, _dir) = open_edited(cx, |_, _| {});
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        bind_and_focus(handle, &mut visual);
        visual.simulate_keystrokes("down");
        let commands = |visual: &mut VisualTestContext| {
            visual
                .update(draw_and_read)
                .nodes
                .into_iter()
                .filter(|node| node.role == "MenuItem" && !node.name.is_empty())
                .map(|node| node.name)
                .collect::<Vec<_>>()
        };
        for opener in ["shift-f10", "right-click", "more"] {
            match opener {
                "right-click" => {
                    let row = meeting_control_bounds(&mut visual, "speaker-2");
                    visual.simulate_mouse_down(
                        gpui::point(row.right() - px(6.), row.top() + px(3.)),
                        MouseButton::Right,
                        Default::default(),
                    );
                }
                "more" => click_meeting_control(&mut visual, "speaker-more-2"),
                chord => visual.simulate_keystrokes(chord),
            }
            assert_eq!(
                commands(&mut visual),
                ["Can't tell", "Merge into"],
                "{opener}"
            );
            for key in ["down", "down", "enter"] {
                visual.simulate_keystrokes(key);
                visual.update(draw_and_read);
            }
            let submenu = commands(&mut visual);
            assert!(
                submenu
                    .iter()
                    .any(|label| label == "Merge Voice 2 into Voice 1"),
                "{submenu:?}"
            );
            visual.simulate_keystrokes("escape");
            handle
                .update(&mut visual, |view, window, _| {
                    let expected = if opener == "more" {
                        &view.speaker_focus[&(sid(2), SpeakerControl::More)]
                    } else {
                        &view.speaker_list_focus
                    };
                    assert!(expected.is_focused(window), "{opener}");
                    assert!(view.speaker_menu.is_none());
                })
                .unwrap();
        }
    }

    #[gpui::test]
    fn recheck_dismisses_one_generation_and_reads_the_next_from_disk(cx: &mut TestAppContext) {
        use broscribe_core::learning;
        let (handle, app, lib, fixture, _dir) = open_edited(cx, |_, _| {});
        speakers_tab(&handle, cx);
        let model = fixtures::voice_model();
        let next = || {
            lib.write(|tx| learning::request(tx, &model, Some(&fixture.meeting)))
                .unwrap()
        };
        next();
        app.update(cx, |state, cx| state.refresh_recheck(cx));
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        let tree = visual.update(draw_and_read);
        assert_eq!(
            tree.read(tree.find("speaker-recheck")),
            ("Group", "Speaker recheck")
        );
        assert_eq!(tree.read(tree.find("speaker-recheck-line-0")).0, "Label");
        assert_eq!(
            tree.read(tree.find("speaker-recheck-hide")),
            ("Button", "Dismiss the speaker recheck's result")
        );
        click_meeting_control(&mut visual, "speaker-recheck-hide");
        assert!(
            visual
                .update(draw_and_read)
                .all("speaker-recheck")
                .is_empty()
        );
        next();
        app.update(&mut visual, |state, cx| state.refresh_recheck(cx));
        visual.run_until_parked();
        assert_eq!(visual.update(draw_and_read).all("speaker-recheck").len(), 1);
    }

    #[gpui::test]
    fn confirmed_speaker_offers_not_this_person_and_supports_undo_redo(cx: &mut TestAppContext) {
        let (handle, _, lib, fixture, _dir) = open_edited(cx, |m, s| {
            let sp = m.speaker_mut(sid(1)).unwrap();
            sp.assignment = Assignment::Confirmed;
            sp.person_id = Some(s.ana.clone());
        });
        speakers_tab(&handle, cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        visual.simulate_resize(gpui::size(px(1280.), px(1100.)));
        handle
            .update(&mut visual, |view, _, cx| view.select_speaker(sid(1), cx))
            .unwrap();
        let tree = visual.update(draw_and_read);
        tree.assert_button_label("speaker-unconfirm-1", "Not this person");

        click_meeting_control(&mut visual, "speaker-unconfirm-1");
        visual.run_until_parked();
        let after = lib.load_meeting(&fixture.meeting).unwrap();
        let sp = after.speaker(sid(1)).unwrap();
        assert_ne!(sp.assignment, Assignment::Confirmed);
        assert!(sp.rejected_person_ids.contains(&fixture.ana));

        handle
            .update(&mut visual, |view, window, cx| {
                view.replay_edit(false, window, cx)
            })
            .unwrap();
        visual.run_until_parked();
        let undone = lib.load_meeting(&fixture.meeting).unwrap();
        let sp_undone = undone.speaker(sid(1)).unwrap();
        assert_eq!(sp_undone.assignment, Assignment::Confirmed);
        assert_eq!(sp_undone.person_id.as_ref(), Some(&fixture.ana));

        handle
            .update(&mut visual, |view, window, cx| {
                view.replay_edit(true, window, cx)
            })
            .unwrap();
        visual.run_until_parked();
        let redone = lib.load_meeting(&fixture.meeting).unwrap();
        let sp_redone = redone.speaker(sid(1)).unwrap();
        assert_ne!(sp_redone.assignment, Assignment::Confirmed);
        assert!(sp_redone.rejected_person_ids.contains(&fixture.ana));

        // Undo back to Confirmed, then verify R shortcut (`Reject`) unconfirms it.
        handle
            .update(&mut visual, |view, window, cx| {
                view.replay_edit(false, window, cx)
            })
            .unwrap();
        visual.run_until_parked();
        handle
            .update(&mut visual, |view, window, cx| {
                view.select_speaker(sid(1), cx);
                view.speaker_key(ReviewKey::Reject, window, cx);
            })
            .unwrap();
        visual.run_until_parked();
        let after_key = lib.load_meeting(&fixture.meeting).unwrap();
        assert_ne!(
            after_key.speaker(sid(1)).unwrap().assignment,
            Assignment::Confirmed
        );

        // Undo back to Confirmed and verify the speaker More menu includes "Not this person".
        handle
            .update(&mut visual, |view, window, cx| {
                view.replay_edit(false, window, cx)
            })
            .unwrap();
        visual.run_until_parked();
        handle
            .update(&mut visual, |view, window, cx| {
                view.open_speaker_menu(sid(1), None, false, window, cx);
            })
            .unwrap();
        let menu_tree = visual.update(draw_and_read);
        let menu_items = menu_tree.assert_menu("More actions for Ana Silva");
        assert!(
            menu_items.iter().any(|item| item == "Not this person"),
            "confirmed speaker menu must contain 'Not this person', got {menu_items:?}"
        );
    }

    #[gpui::test]
    fn wide_rail_speaker_menu_acts_beside_the_transcript(cx: &mut TestAppContext) {
        let (view, visual, _, lib, fixture, _dir) =
            super::super::tests::open_edited_rooted(cx, |_, _| {});
        click_meeting_control(visual, "speaker-more-2");
        view.read_with(visual, |view, _| {
            assert!(!view.stacked && view.speaker_menu.is_some());
            assert_eq!(view.tab, MeetingTab::Transcript);
        });
        let item = menu_item(visual, "Can't tell").center();
        visual.simulate_click(item, gpui::Modifiers::none());
        visual.run_until_parked();
        assert!(view.read_with(visual, |view, _| view.speaker_menu.is_none()));
        let saved = lib.load_meeting(&fixture.meeting).unwrap();
        assert!(saved.speaker(sid(2)).unwrap().review_dismissed_at.is_some());
    }

    #[gpui::test]
    fn speaker_keys_scroll_the_rail_that_holds_the_list(cx: &mut TestAppContext) {
        let (view, visual, _, _, _, _dir) =
            super::super::tests::open_edited_rooted(cx, |meeting, _| {
                for n in 4..=24 {
                    let mut speaker = meeting.speakers[1].clone();
                    speaker.id = sid(n);
                    speaker.talk_s = 1.0 / f64::from(n);
                    meeting.speakers.push(speaker);
                    let mut segment = meeting.segments[0].clone();
                    segment.id = n;
                    segment.speaker = Some(sid(n));
                    segment.start = f64::from(n) * 5.0;
                    segment.end = segment.start + 3.0;
                    meeting.segments.push(segment);
                }
            });
        visual.update(|_, cx| {
            let keys = crate::ui::keymap::key_bindings_for(HostPlatform::Windows, cx);
            cx.bind_keys(keys);
        });
        for (width, stacked) in [(1440., false), (800., true)] {
            crate::ui::kit::resize(visual, width, 900.);
            visual.update(draw_and_read);
            view.update_in(visual, |view, window, cx| {
                assert_eq!(view.stacked, stacked);
                view.focus_about(about::Section::Speakers, window, cx);
                view.speaker_list_focus.focus(window, cx);
            });
            visual.update(draw_and_read);
            let selected_is_shown = |visual: &mut VisualTestContext, key: &str| {
                visual.simulate_keystrokes(key);
                visual.update(draw_and_read);
                view.read_with(visual, |view, _| {
                    let rows = &view.data.as_ref().unwrap().speakers;
                    let index = rows
                        .iter()
                        .position(|row| Some(row.id) == view.selected_speaker)
                        .unwrap();
                    let row = view.speaker_rows_bounds.bounds_for_item(index).unwrap();
                    let rail = view.rail_scroll.bounds();
                    assert!(
                        row.top() >= rail.top() - px(1.) && row.bottom() <= rail.bottom() + px(1.),
                        "{width} {key}: {row:?} outside {rail:?}"
                    );
                    (index, rows.len() - 1)
                })
            };
            let (index, last) = selected_is_shown(visual, "end");
            assert_eq!(index, last);
            assert_eq!(selected_is_shown(visual, "home").0, 0);
            let (index, last) = selected_is_shown(visual, "pagedown");
            assert!(index > 1 && index < last, "{width}: {index}");
            selected_is_shown(visual, "end");
            visual.simulate_keystrokes("shift-f10");
            let menu = menu_item(visual, "Can't tell");
            let rail = view.read_with(visual, |view, _| view.rail_scroll.bounds());
            assert!(rail.contains(&menu.origin), "{width}: {menu:?} {rail:?}");
            visual.simulate_keystrokes("escape");
        }
    }
}
