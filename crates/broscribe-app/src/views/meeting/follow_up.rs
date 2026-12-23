//! Explicit handoffs to local apps. Nothing opens until the user chooses it.
use super::*;
use crate::ui::format::local_date_time_in;
use broscribe_core::follow_up::{FollowUp, TaskDraft, format_task_list_with};
use broscribe_platform::FollowUpLauncher;
use gpui::component::Disableable as _;
use std::sync::Arc;

#[derive(Clone, Copy)]
enum Handoff {
    Copy,
    CopyMail,
    Mail,
    Invite,
    Reminders,
}

/// A reminder already added, with the action it came from.
pub(super) type CreatedReminder = (String, TaskDraft);

struct Preview {
    launcher: Arc<dyn FollowUpLauncher>,
    library: Library,
    meeting_id: MeetingId,
    locale: Locale,
    /// What is left to hand off: without the `created` reminders.
    draft: FollowUp,
    created: Vec<CreatedReminder>,
    /// Offered, never filled in unasked.
    participants: Vec<String>,
    busy: bool,
    feedback: Option<(StatusKind, Key)>,
}

impl Preview {
    fn task_list(&self) -> String {
        let locale = self.locale;
        format_task_list_with(&self.draft.tasks, |due| {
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

    /// What is left of `draft` to add to Reminders.
    fn without(mut draft: FollowUp, created: &[CreatedReminder]) -> FollowUp {
        let ids = draft.task_ids.into_iter();
        (draft.task_ids, draft.tasks) = ids
            .zip(draft.tasks)
            .filter(|task| !created.contains(task))
            .unzip();
        draft
    }

    fn new(
        data: &MeetingData,
        locale: Locale,
        library: Library,
        launcher: Arc<dyn FollowUpLauncher>,
        created: &[CreatedReminder],
    ) -> Self {
        let draft = Self::draft(&data.meeting, &data.people, locale, chrono::Utc::now());
        let shown = draft.tasks.len();
        let mut preview = Self {
            launcher,
            library,
            locale,
            meeting_id: data.meeting.id.clone(),
            draft: Self::without(draft, created),
            created: created.to_vec(),
            participants: Vec::new(),
            busy: false,
            feedback: None,
        };
        // Reminders of tasks that are gone say nothing about these.
        if preview.draft.tasks.len() < shown {
            preview.show_progress();
        }
        preview
    }

    fn find_participants(&self, cx: &mut Context<Self>) {
        let (library, id) = (self.library.clone(), self.meeting_id.clone());
        let work = cx.background_executor().spawn(async move {
            let meeting = library.load_meeting_without_words(&id)?;
            FollowUp::participant_addresses(&library, &meeting)
        });
        cx.spawn(async move |preview, cx| {
            if let Ok(found) = work.await {
                let _ = preview.update(cx, |preview, cx| {
                    preview.participants = found;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn show_progress(&mut self) {
        self.feedback = Some(if self.draft.tasks.is_empty() {
            (StatusKind::Done, Key::MeetingFollowCreated)
        } else {
            (StatusKind::Attention, Key::MeetingFollowPartial)
        });
    }

    fn complete_tasks(&mut self, count: usize) {
        let count = count.min(self.draft.tasks.len());
        let ids = self.draft.task_ids.drain(..count);
        self.created
            .extend(ids.zip(self.draft.tasks.drain(..count)));
        if count == 0 {
            self.feedback = Some((StatusKind::Failed, Key::MeetingFollowReminderError));
        } else {
            self.show_progress();
        }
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
        let created = self.created.clone();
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
            let current = Self::draft(&meeting, &people, locale, draft.invite.dtstamp);
            let mut current = Self::without(current, &created);
            if !draft.mail.to.is_empty() {
                let addresses = FollowUp::participant_addresses(&library, &meeting);
                current.address_to(addresses.map_err(|_| Key::MeetingFollowChanged)?);
            }
            if !meeting.import_kind.is_meeting() || current != draft {
                return Err(Key::MeetingFollowChanged);
            }
            match kind {
                Handoff::Copy | Handoff::CopyMail => Ok(None),
                Handoff::Mail => launcher.open_mail_draft(&draft.mail).map(|_| None),
                Handoff::Invite => launcher.open_calendar_invite(&draft.invite).map(|_| None),
                Handoff::Reminders => launcher.create_reminders(&draft.tasks).map(Some),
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
                    Ok(None) if matches!(kind, Handoff::Copy | Handoff::CopyMail) => {
                        let mail = &preview.draft.mail;
                        let text = match kind {
                            Handoff::CopyMail => format!("{}\n\n{}", mail.subject, mail.body)
                                .trim_end()
                                .to_owned(),
                            _ => preview.task_list(),
                        };
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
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
            .when(!self.participants.is_empty(), |el| {
                let count = self.participants.len().to_string();
                let recipients = &self.draft.mail.to;
                el.child(
                    kit::Checkbox::new("follow-participants")
                        .label(i18n::fmt(
                            Key::MeetingFollowParticipants,
                            &[("count", &count)],
                            cx,
                        ))
                        .checked(!recipients.is_empty())
                        .disabled(self.busy)
                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                            this.draft.address_to(if *checked {
                                this.participants.clone()
                            } else {
                                Vec::new()
                            });
                            cx.notify();
                        })),
                )
                .when(!recipients.is_empty(), |el| {
                    el.child(
                        text_line("follow-recipients", Role::Label, recipients.join(", "))
                            .whitespace_normal(),
                    )
                })
            })
            .child(button(
                "follow-copy-mail",
                i18n::t(Key::MeetingFollowCopyMail, cx),
                !self.busy,
                cx,
                |this, _, cx| this.hand_off(Handoff::CopyMail, cx),
            ))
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
            .when(!self.draft.tasks.is_empty(), |el| {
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
            let locale = i18n::locale(cx);
            let created = &self.created_reminders;
            let preview = Preview::new(data, locale, library, launcher.into(), created);
            preview.find_participants(cx);
            preview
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
                        view.created_reminders = progress.read(cx).created.clone();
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
                m.participants = vec![broscribe_core::schema::Participant {
                    name: None,
                    email: Some("ada@example.test".into()),
                    is_self: false,
                    person_id: None,
                    evidence: vec!["calendar".into()],
                }];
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
        preview.update(visual, |p, cx| p.hand_off(Handoff::CopyMail, cx));
        visual.run_until_parked();
        let copied = visual.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            copied.as_deref(),
            Some("Synthetic meeting\n\nSynthetic handoff")
        );
        preview.update(visual, |p, cx| p.find_participants(cx));
        visual.run_until_parked();
        preview.update(visual, |p, cx| {
            p.draft.address_to(p.participants.clone());
            p.hand_off(Handoff::Invite, cx);
        });
        visual.run_until_parked();
        assert_eq!(
            launcher.invites.lock().unwrap()[0].attendees,
            ["ada@example.test"]
        );
        // Forgetting the guest while the dialog is open stops the handoff.
        ops::with_index(&lib, |tx, index| {
            let id = tx.library().new_person_id();
            let mut ada = broscribe_core::schema::Person::new(id.clone(), "Ada Example");
            ada.emails = vec!["ada@example.test".into()];
            tx.save_person(&ada)?;
            index.upsert_person(tx, &ada)?;
            ops::forget_person(tx, index, id.as_str())
        })
        .unwrap();
        for draft in [Handoff::Mail, Handoff::Invite] {
            preview.update(visual, |p, cx| p.hand_off(draft, cx));
            visual.run_until_parked();
            preview.update(visual, |p, _| {
                let refused = Some((StatusKind::Failed, Key::MeetingFollowChanged));
                assert!(p.feedback == refused);
            });
        }
        assert_eq!(launcher.mail.lock().unwrap().len(), 1);
        assert_eq!(launcher.invites.lock().unwrap().len(), 1);
        preview.update(visual, |p, _| p.draft.address_to(Vec::new()));
        let created = preview.update(visual, |p, _| {
            p.complete_tasks(1);
            p.created.clone()
        });
        let reopened = meeting.read_with(visual, |v, _| {
            Preview::new(
                v.data.as_ref().unwrap(),
                Locale::EnUs,
                lib.clone(),
                launcher.clone(),
                &created,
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

        lib.write(|tx| {
            tx.update_meeting(&synthetic.meeting, |m| {
                m.participants[0].email = Some("bo@example.test".into());
                Ok(())
            })
        })
        .unwrap();
        meeting.update_in(visual, |v, w, cx| v.present_follow_up(w, cx));
        visual.run_until_parked();
        kit::assert_tab_region(
            visual,
            "Follow-up preview",
            "follow-up-body",
            &[
                "Add participants (1)",
                "Copy email text",
                "Open email draft",
                "Open calendar invitation",
            ],
        );
        visual.simulate_keystrokes("escape");
        visual.run_until_parked();
        assert!(visual.update(|window, cx| meeting.read(cx).follow_up_focus.is_focused(window)));
    }

    #[gpui::test]
    fn a_retry_offers_exactly_the_tasks_that_have_no_reminder(cx: &mut gpui::TestAppContext) {
        let (_meeting, visual, _app, lib, synthetic, dir) = super::super::tests::open_edited_rooted(
            cx,
            |m, _| {
                m.enrichment=Some(serde_json::from_value(json!({
                    "provider":"synthetic","created_at":"2026-11-14T00:00:00Z",
                    "summary":"Synthetic handoff","attribution_revision":ops::attribution_revision(m),
                    "actions":[{"id":"a1","text":"Call the venue"},{"id":"a2","text":"Call the venue"},
                        {"id":"a3","text":"Order lunch"}]
                })).unwrap());
            },
        );
        let launcher =
            Arc::new(broscribe_platform::fakes::FakeFollowUpLauncher::with_native_reminders());
        let preview = |created: &[CreatedReminder]| {
            let data = load_meeting_data(&lib, &synthetic.meeting, dir.path()).unwrap();
            Preview::new(&data, Locale::EnUs, lib.clone(), launcher.clone(), created)
        };
        // The first of three reminders was added.
        let mut first = preview(&[]);
        first.complete_tasks(1);
        let partial = Some((StatusKind::Attention, Key::MeetingFollowPartial));
        assert!(preview(&first.created).feedback == partial);
        let edit = |change: fn(&mut Vec<broscribe_core::schema::Action>)| {
            lib.write(|tx| {
                tx.update_meeting(&synthetic.meeting, |m| {
                    change(&mut m.enrichment.as_mut().unwrap().actions);
                    Ok(())
                })
            })
            .unwrap();
            preview(&first.created).draft.task_ids
        };
        assert_eq!(edit(|actions| actions.rotate_right(1)), ["a3", "a2"]);
        let done = edit(|actions| {
            actions.rotate_left(1);
            actions[0].status = broscribe_core::schema::ActionStatus::Done;
        });
        assert_eq!(done, ["a2", "a3"]);
        // The finished one is no longer shown, so nothing here was added. An
        // old summary shows no tasks, and none of them was added either.
        assert!(preview(&first.created).feedback.is_none());
        let mut old = load_meeting_data(&lib, &synthetic.meeting, dir.path()).unwrap();
        let meeting = Arc::make_mut(&mut old.meeting);
        meeting.enrichment.as_mut().unwrap().stale = true;
        let (library, launch) = (lib.clone(), launcher.clone());
        let old = Preview::new(&old, Locale::EnUs, library, launch, &first.created);
        assert!(old.draft.summary_stale && old.feedback.is_none());
        let retry = visual.new(|_| preview(&first.created));
        retry.update(visual, |p, cx| p.hand_off(Handoff::Reminders, cx));
        visual.run_until_parked();
        let titles: Vec<_> = launcher
            .reminders
            .lock()
            .unwrap()
            .iter()
            .map(|task| task.title.clone())
            .collect();
        assert_eq!(titles, ["Call the venue", "Order lunch"]);
    }
}
