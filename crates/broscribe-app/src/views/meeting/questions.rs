//! On-demand local answers. Closing the dialog drops question, task and quotes.
use super::*;
use broscribe_core::questions::{Answer, ask};
use gpui::component::dialog::DialogId;

pub(super) struct Panel {
    dialog: DialogId,
    pub(super) root: PathBuf,
    fields: [Entity<InputState>; 3],
    _subscriptions: Vec<Subscription>,
    pending: Option<Task<()>>,
    result: Option<Result<Answer>>,
}

impl Panel {
    pub(super) fn invalidate(&mut self) {
        self.pending = None;
        self.result = None;
    }
}

impl MeetingView {
    pub(super) fn present_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_open()
            || window.has_active_dialog(cx)
            || self.translation.active()
            || self.data.is_none()
        {
            return;
        }
        let fields = [
            String::new(),
            "0:00".into(),
            format_clock(self.duration().ceil()),
        ]
        .map(|value| cx.new(|cx| InputState::new(window, cx).default_value(value)));
        let subscriptions = fields
            .iter()
            .map(|field| {
                cx.subscribe(field, |view, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => {
                        if let Some(panel) = &mut view.question {
                            panel.invalidate();
                            cx.notify();
                        }
                    }
                    InputEvent::PressEnter { .. } => view.submit_question(cx),
                    _ => {}
                })
            })
            .collect();
        let view = cx.weak_entity();
        let dialog = window.open_dialog(cx, move |dialog, window, cx| {
            let body = view
                .update(cx, |v, cx| v.question_body(cx))
                .unwrap_or_else(|_| div());
            let closed = view.clone();
            dialog
                .bg(cx.theme().popover)
                .width(window.rem_size() * 38.)
                .p_6()
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .close_button(false)
                .on_ok(|_, _, _| false)
                .on_close(move |_, _, cx| {
                    let _ = closed.update(cx, |v, cx| {
                        v.question = None;
                        cx.notify();
                    });
                })
                .title(kit::dialog_title_with_close(kit::dialog_heading(
                    "question-heading",
                    i18n::t(Key::MeetingAskTitle, cx),
                )))
                .scroll_body("question-body", body)
        });
        self.question = Some(Panel {
            dialog,
            root: self.state.read(cx).library().root().to_owned(),
            fields,
            _subscriptions: subscriptions,
            pending: None,
            result: None,
        });
        cx.notify();
    }

    pub(super) fn close_question(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(panel) = self.question.take() {
            window.close_dialog_by_id(panel.dialog, cx);
        }
    }

    fn submit_question(&mut self, cx: &mut Context<Self>) {
        let (Some(panel), Some(data)) = (&mut self.question, &self.data) else {
            return;
        };
        if panel.pending.is_some() {
            return;
        }
        let [question, from, to] = panel
            .fields
            .each_ref()
            .map(|f| f.read(cx).value().to_string());
        let shown = data.meeting.clone();
        let job = cx.background_spawn(async move { ask(&shown, &from, &to, &question) });
        panel.result = None;
        panel.pending = Some(cx.spawn(async move |view, cx| {
            let answer = job.await;
            let _ = view.update(cx, |view, cx| {
                if let Some(panel) = &mut view.question {
                    panel.result = Some(answer);
                    panel.pending = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn question_body(&self, cx: &Context<Self>) -> Div {
        let (Some(panel), Some(data)) = (&self.question, &self.data) else {
            return div();
        };
        let field = |id: &'static str, key, ix: usize| {
            kit::field(
                id,
                i18n::t(key, cx),
                None,
                |label| Input::new(&panel.fields[ix]).aria_label(label),
                cx,
            )
        };
        let mut body = kit::stack()
            .gap(kit::SPACE_3)
            .min_w_0()
            .whitespace_normal()
            .child(text_line(
                "question-help",
                Role::Label,
                i18n::t(Key::MeetingAskHelp, cx),
            ))
            .child(field("question-label", Key::MeetingAskPrompt, 0))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(kit::SPACE_2)
                    .child(div().flex_1().min_w(rems(8.)).child(field(
                        "question-from",
                        Key::MeetingAskFrom,
                        1,
                    )))
                    .child(div().flex_1().min_w(rems(8.)).child(field(
                        "question-to",
                        Key::MeetingAskTo,
                        2,
                    ))),
            )
            .child(kit::focus_target(button(
                "question-submit",
                i18n::t(Key::MeetingAskSubmit, cx),
                panel.pending.is_none(),
                cx,
                |view, _, cx| view.submit_question(cx),
            )));
        let Some(result) = &panel.result else {
            return body;
        };
        let Ok(answer) = result else {
            return body.child(text_line(
                "question-error",
                Role::Label,
                i18n::t(Key::MeetingAskError, cx),
            ));
        };
        body = body.child(text_line(
            "question-count",
            Role::Label,
            i18n::fmt(
                Key::MeetingAskCount,
                &[
                    ("included", &answer.included.to_string()),
                    ("excluded", &answer.excluded.to_string()),
                    ("matches", &answer.matches.to_string()),
                ],
                cx,
            ),
        ));
        if answer.quotes.is_empty() {
            return body.child(text_line(
                "question-empty",
                Role::Label,
                i18n::t(Key::MeetingAskEmpty, cx),
            ));
        }
        for q in &answer.quotes {
            let id = q.segment_id;
            let Some(line) = data
                .lines
                .iter()
                .find(|line| line.segment_ids.contains(&id))
            else {
                continue;
            };
            let segment = &data.meeting.segments[data.segment_indices[&id]];
            let locale = i18n::locale(cx);
            let name = passages::review_label(
                data,
                locale,
                line.person_id.as_ref(),
                saved_transcript::qualified_label_in(locale, data, line),
            );
            let name = if q.context {
                format!("{} · {name}", i18n::t(Key::MeetingAskContext, cx))
            } else {
                name
            };
            let track = passages::track(&data.meeting, &segment.track, cx);
            let link = self.source_link(
                data,
                SharedString::from(format!("question-link-{id}")),
                id,
                cx,
            );
            body = body.child(
                kit::stack()
                    .gap(kit::SPACE_1)
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .child(kit::focus_target(link))
                            .child(
                                text_line(
                                    SharedString::from(format!("question-speaker-{id}")),
                                    Role::Label,
                                    format!("{name} · {track}"),
                                )
                                .min_w_0(),
                            ),
                    )
                    .child(
                        text_line(
                            SharedString::from(format!("question-text-{id}")),
                            Role::Label,
                            segment.text.clone(),
                        )
                        .min_w_0()
                        .whitespace_normal(),
                    ),
            );
        }
        body
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{click_meeting_control, open_edited_rooted, press_key};
    use super::*;

    #[gpui::test]
    fn question_quotes_expire_on_input_and_link_to_the_exact_reply(cx: &mut gpui::TestAppContext) {
        let (view, visual, _, _, _, _dir) = open_edited_rooted(cx, |m, _| {
            m.segments[0].text = "Ship Friday?".into();
            m.segments[0].start = 10.;
            m.segments[0].end = 14.;
            m.segments[1].text = "No, Monday.".into();
            m.segments[1].start = 15.;
            m.segments[1].end = 18.;
        });
        click_meeting_control(visual, "ask-interval");
        let fields = view.read_with(visual, |v, _| v.question.as_ref().unwrap().fields.clone());
        let set = |visual: &mut gpui::VisualTestContext, i: usize, value: &str| {
            fields[i].update_in(visual, |f, window, cx| {
                f.set_value("", window, cx);
                f.focus(window, cx);
            });
            visual.run_until_parked();
            visual.simulate_input(value);
            visual.run_until_parked();
        };
        set(visual, 0, "When will we ship?");
        set(visual, 2, "0:14");
        assert!(kit::tab_to(visual, "Find quotes"));
        press_key(visual, "enter");
        visual.run_until_parked();
        view.read_with(visual, |v, _| {
            assert_eq!(
                v.question
                    .as_ref()
                    .unwrap()
                    .result
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .quotes
                    .len(),
                1
            )
        });
        set(visual, 2, "0:18");
        view.read_with(visual, |v, _| {
            assert!(v.question.as_ref().unwrap().result.is_none())
        });
        click_meeting_control(visual, "question-submit");
        let id = view.read_with(visual, |v, _| {
            v.data.as_ref().unwrap().meeting.segments[1].id
        });
        kit::assert_tab_region(
            visual,
            "Question",
            "question-body",
            &["Find quotes", "Show the original transcript"],
        );
        kit::dialog_gate::click(visual, &format!("question-link-{id}"), Role::Link);
        view.read_with(visual, |v, _| {
            assert!(v.question.is_none());
            assert_eq!(v.overview.focused_source.as_ref().map(|s| s.0), Some(id));
        });
    }
}
