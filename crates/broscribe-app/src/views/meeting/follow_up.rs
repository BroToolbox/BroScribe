//! Explicit handoffs to local apps. Nothing opens until the user chooses it.
use super::*;
use crate::ui::format::local_date_time_in;
use broscribe_core::follow_up::{FollowUp, format_task_list_with};
use broscribe_platform::FollowUpLauncher;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Handoff {
    Copy,
    Mail,
    Invite,
    Reminders,
}

struct Preview {
    launcher: Arc<dyn FollowUpLauncher>,
    library: Library,
    meeting_id: MeetingId,
    locale: Locale,
    draft: FollowUp,
    completed: usize,
    busy: bool,
    feedback: Option<(StatusKind, Key)>,
}

impl Preview {
    fn task_list(&self) -> String {
        let locale = self.locale;
        format_task_list_with(&self.draft.tasks[self.completed..], |due| {
            let date = due
                .parse()
                .map(|day| crate::ui::format::month_day_year(locale, day))
                .unwrap_or_else(|_| due.to_owned());
            i18n::fmt_in(locale, Key::FormatDueOn, &[("date", &date)])
        })
    }

    fn draft(
        meeting: &Meeting,
        people: &PeopleLookup,
        locale: Locale,
        now: chrono::DateTime<chrono::Utc>,
    ) -> FollowUp {
        let title = shown_title_in(locale, meeting.title.as_deref());
        FollowUp::localized(
            meeting,
            &title,
            now,
            |e, text| summary_line_in(locale, meeting, people, e, text),
            |e, a| {
                ResultNames {
                    locale,
                    meeting,
                    people,
                    line_people: &e.line_people,
                }
                .who(a.owner_speaker, a.owner_name.as_deref())
            },
        )
    }

    fn new(
        data: &MeetingData,
        locale: Locale,
        library: Library,
        launcher: Arc<dyn FollowUpLauncher>,
        completed: &[broscribe_core::follow_up::TaskDraft],
    ) -> Self {
        let mut preview = Self {
            launcher,
            library,
            locale,
            meeting_id: data.meeting.id.clone(),
            draft: Self::draft(&data.meeting, &data.people, locale, chrono::Utc::now()),
            completed: 0,
            busy: false,
            feedback: None,
        };
        // Only skip tasks known to have been created in this meeting view.
        if !completed.is_empty() && preview.draft.tasks.starts_with(completed) {
            preview.complete_tasks(completed.len());
        }
        preview
    }

    fn complete_tasks(&mut self, created: usize) {
        self.completed += created.min(self.draft.tasks.len() - self.completed);
        self.feedback = Some(if self.completed == self.draft.tasks.len() {
            (StatusKind::Done, Key::MeetingFollowCreated)
        } else if created == 0 {
            (StatusKind::Failed, Key::MeetingFollowReminderError)
        } else {
            (StatusKind::Attention, Key::MeetingFollowPartial)
        });
    }

    fn hand_off(&mut self, kind: Handoff, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let launcher = self.launcher.clone();
        let draft = self.draft.clone();
        let library = self.library.clone();
        let id = self.meeting_id.clone();
        let locale = self.locale;
        let completed = self.completed;
        self.busy = true;
        self.feedback = Some((StatusKind::Pending, Key::MeetingFollowPending));
        cx.notify();
        let work = cx.background_executor().spawn(async move {
            // The preview may have stayed open across a CLI edit or a refresh.
            // Compare exactly what the user saw, including owner labels.
            let meeting = library
                .load_meeting_without_words(&id)
                .map_err(|_| Key::MeetingFollowChanged)?;
            let people = library
                .people_lookup_for_meeting(&meeting)
                .map_err(|_| Key::MeetingFollowChanged)?;
            if !meeting.import_kind.is_meeting()
                || Self::draft(&meeting, &people, locale, draft.invite.dtstamp) != draft
            {
                return Err(Key::MeetingFollowChanged);
            }
            match kind {
                Handoff::Copy => Ok(None),
                Handoff::Mail => launcher.open_mail_draft(&draft.mail).map(|_| None),
                Handoff::Invite => launcher.open_calendar_invite(&draft.invite).map(|_| None),
                Handoff::Reminders => launcher
                    .create_reminders(&draft.tasks[completed..])
                    .map(Some),
            }
            .map_err(|err| match (kind, err) {
                (Handoff::Reminders, broscribe_core::Error::Unsupported(_)) => {
                    Key::MeetingFollowPermission
                }
                (Handoff::Reminders, broscribe_core::Error::InvalidInput(_)) => {
                    Key::MeetingFollowInvalidTasks
                }
                (Handoff::Reminders, _) => Key::MeetingFollowReminderError,
                _ => Key::MeetingFollowFailed,
            })
        });
        cx.spawn(async move |preview, cx| {
            let result = work.await;
            let _ = preview.update(cx, |preview, cx| {
                preview.busy = false;
                match result {
                    Ok(None) if matches!(kind, Handoff::Copy) => {
                        let tasks = preview.task_list();
                        cx.write_to_clipboard(ClipboardItem::new_string(tasks));
                        preview.feedback = Some((StatusKind::Done, Key::ActivityCopied));
                    }
                    Ok(Some(count)) => preview.complete_tasks(count),
                    Ok(None) => {
                        preview.feedback = Some((StatusKind::Done, Key::MeetingFollowOpened))
                    }
                    Err(key) => preview.feedback = Some((StatusKind::Failed, key)),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for Preview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let local = local_date_time_in(self.locale, &self.draft.invite.start.fixed_offset());
        let tasks = self.task_list();
        let body = kit::stack()
            .child(text_line(
                "follow-explanation",
                Role::Note,
                i18n::t(Key::MeetingFollowPreview, cx),
            ))
            .child(text_line(
                "follow-subject",
                Role::Label,
                self.draft.mail.subject.clone(),
            ))
            .when(self.draft.summary_stale, |el| {
                el.child(kit::status_line(
                    "follow-stale",
                    StatusKind::Attention,
                    i18n::t(Key::MeetingFollowStale, cx),
                    cx,
                ))
            })
            .when(!self.draft.mail.body.is_empty(), |el| {
                el.child(
                    text_line("follow-body", Role::Label, self.draft.mail.body.clone())
                        .whitespace_normal(),
                )
            })
            .child(button(
                "follow-mail",
                i18n::t(Key::MeetingFollowMail, cx),
                !self.busy,
                cx,
                |this, _, cx| this.hand_off(Handoff::Mail, cx),
            ))
            .child(text_line(
                "follow-time",
                Role::Note,
                i18n::fmt(Key::MeetingFollowTime, &[("time", &local)], cx),
            ))
            .child(button(
                "follow-invite",
                i18n::t(Key::MeetingFollowInvite, cx),
                !self.busy,
                cx,
                |this, _, cx| this.hand_off(Handoff::Invite, cx),
            ))
            .when(self.completed < self.draft.tasks.len(), |el| {
                el.child(text_line("follow-tasks", Role::Label, tasks).whitespace_normal())
                    .child(button(
                        "follow-copy",
                        i18n::t(Key::MeetingFollowCopy, cx),
                        !self.busy,
                        cx,
                        |this, _, cx| this.hand_off(Handoff::Copy, cx),
                    ))
                    .when(self.launcher.supports_native_reminders(), |el| {
                        el.child(button(
                            "follow-reminders",
                            i18n::t(Key::MeetingFollowReminders, cx),
                            !self.busy,
                            cx,
                            |this, _, cx| this.hand_off(Handoff::Reminders, cx),
                        ))
                    })
            });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(kit::SPACE_2)
            .child(
                kit::scroll_y("follow-up-body")
                    .flex_1()
                    .min_h_0()
                    .child(body),
            )
            .children(
                self.feedback.map(|(kind, key)| {
                    kit::status_line("follow-status", kind, i18n::t(key, cx), cx)
                }),
            )
    }
}

impl MeetingView {
    pub(super) fn present_follow_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dialog_open() || window.has_active_dialog(cx) {
            return;
        }
        let Some(data) = self
            .data
            .as_ref()
            .filter(|data| data.meeting.import_kind.is_meeting())
        else {
            return;
        };
        let launcher = NativePlatform::follow_up(&self.state.read(cx).paths().cache_dir);
        let library = self.state.read(cx).library().clone();
        let preview = cx.new(|cx| {
            Preview::new(
                data,
                i18n::locale(cx),
                library,
                launcher.into(),
                &self.completed_reminders,
            )
        });
        let view = cx.weak_entity();
        let opener = self.follow_up_focus.clone();
        self.follow_up_open = true;
        window.open_dialog(cx, move |dialog, window, cx| {
            let view = view.clone();
            let opener = opener.clone();
            let cancel = preview.clone();
            let progress = preview.clone();
            let title = i18n::t(Key::MeetingFollowTitle, cx);
            dialog
                .bg(cx.theme().popover)
                .width(window.rem_size() * 32.)
                .p_6()
                .entrance(gpui::component::dialog::DialogEntrance::None)
                .overlay_closable(false)
                .close_button(false)
                .on_ok(|_, _, _| false)
                .on_cancel(move |_, _, cx| !cancel.read(cx).busy)
                .on_close(move |_, window, cx| {
                    let _ = view.update(cx, |view, cx| {
                        let progress = progress.read(cx);
                        if progress.completed > 0 {
                            view.completed_reminders =
                                progress.draft.tasks[..progress.completed].to_vec();
                        }
                        view.follow_up_open = false;
                        cx.notify();
                    });
                    opener.focus(window, cx);
                })
                .title(kit::dialog_title_with_close(kit::dialog_heading(
                    "follow-heading",
                    title,
                )))
                .content({
                    let preview = preview.clone();
                    move |content, _, _| content.min_h_0().child(preview.clone())
                })
        });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[gpui::test]
    fn follow_up_opens_only_on_request_and_excludes_private_notes(cx: &mut gpui::TestAppContext) {
        let (meeting, visual, _app, lib, synthetic, _dir) = super::super::tests::open_edited_rooted(
            cx,
            |m, _| {
                m.title = Some("Synthetic\tmeeting".into());
                m.notes_body = Some("Private synthetic note".into());
                m.enrichment=Some(serde_json::from_value(json!({
                    "provider":"synthetic","created_at":"2026-11-14T00:00:00Z",
                    "summary":"Synthetic handoff","attribution_revision":ops::attribution_revision(m),
                    "actions":[{"id":"a1","text":"First"},{"id":"a2","text":"Second"}]
                })).unwrap());
            },
        );
        let launcher =
            Arc::new(broscribe_platform::fakes::FakeFollowUpLauncher::with_native_reminders());
        let preview = meeting.read_with(visual, |v, _| {
            Preview::new(
                v.data.as_ref().unwrap(),
                Locale::EnUs,
                lib.clone(),
                launcher.clone(),
                &[],
            )
        });
        let preview = visual.new(|_| preview);
        assert!(launcher.mail.lock().unwrap().is_empty());
        preview.update(visual, |p, cx| p.hand_off(Handoff::Mail, cx));
        visual.run_until_parked();
        {
            let drafts = launcher.mail.lock().unwrap();
            assert_eq!(drafts.len(), 1);
            assert_eq!(drafts[0].subject, "Synthetic meeting");
            assert!(drafts[0].render_eml().is_ok());
            assert!(drafts[0].to.is_empty() && !drafts[0].body.contains("Private synthetic note"));
        }
        preview.update(visual, |p, cx| p.hand_off(Handoff::Invite, cx));
        visual.run_until_parked();
        assert_eq!(launcher.invites.lock().unwrap().len(), 1);
        let completed = preview.update(visual, |p, _| {
            p.complete_tasks(1);
            p.draft.tasks[..p.completed].to_vec()
        });
        let reopened = meeting.read_with(visual, |v, _| {
            Preview::new(
                v.data.as_ref().unwrap(),
                Locale::EnUs,
                lib.clone(),
                launcher.clone(),
                &completed,
            )
        });
        let preview = visual.new(|_| reopened);
        preview.update(visual, |p, cx| p.hand_off(Handoff::Reminders, cx));
        visual.run_until_parked();
        let tasks = launcher.reminders.lock().unwrap();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].title, "Second");
        drop(tasks);
        lib.write(|tx| {
            tx.update_meeting(&synthetic.meeting, |m| {
                m.enrichment.as_mut().unwrap().stale = true;
                Ok(())
            })
        })
        .unwrap();
        preview.update(visual, |p, cx| p.hand_off(Handoff::Mail, cx));
        visual.run_until_parked();
        assert_eq!(launcher.mail.lock().unwrap().len(), 1);
        assert!(preview.read_with(visual, |p, _| matches!(
            p.feedback,
            Some((_, Key::MeetingFollowChanged))
        )));

        preview.update(visual, |p, cx| p.hand_off(Handoff::Copy, cx));
        visual.run_until_parked();
        assert!(preview.read_with(visual, |p, _| matches!(
            p.feedback,
            Some((_, Key::MeetingFollowChanged))
        )));

        meeting.update_in(visual, |v, w, cx| v.present_follow_up(w, cx));
        kit::assert_tab_region(
            visual,
            "Follow-up preview",
            "follow-up-body",
            &["Open email draft", "Open calendar invitation"],
        );
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(visual.update(|window, cx| meeting.read(cx).follow_up_focus.is_focused(window)));
    }
}
