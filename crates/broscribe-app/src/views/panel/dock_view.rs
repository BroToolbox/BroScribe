//! The "Speaking now" dock under the live transcript ([`super::dock`] holds
//! its tested model): who is speaking and the people of the call.
//! A tap or **1–4** names the turn the dock shows; *Add
//! someone…* records attendance through the shared picker. *Who's this?* on an older
//! turn retargets the dock until *Back to speaking now*.

use super::dock::{self, Chip, ChipState, DockInputs, DockTarget, KnownPerson};
use super::*;
use crate::ui::kit::OpensMenu as _;
use crate::ui::type_scale::{TextRole, TextRoleExt as _};

/// What the dock shows in one frame.
pub(super) struct DockView {
    pub target: Option<LiveTurn>,
    pub retargeted: bool,
    pub chips: Vec<Chip>,
}

/// Cache key covering every input to [`RecordingPanel::dock_view`] so 1 Hz
/// elapsed ticks and note/tag keystrokes skip rebuilding dock people & chips.
#[derive(Clone, PartialEq)]
pub(super) struct DockViewKey {
    session_id: String,
    dock_revision: u64,
    matched: bool,
    dock_known_generation: u64,
    confirmed: Vec<(String, String)>,
    dock_target: DockTarget,
}

pub(super) struct SpeakingDock {
    pub now: AnyElement,
    pub people: AnyElement,
    pub keys: DockKeys,
}

/// The action of a displayed person chip, whether activated by click or number.
#[derive(Clone)]
pub(super) struct DockPick {
    pub library_revision: u64,
    pub person: String,
    pub shown: ShownTurn,
    pub decision: (LiveAction, String),
}

#[derive(Clone, Default)]
pub(super) struct DockKeys {
    people: [Option<DockPick>; dock::DOCK_KEYS],
    confirm: Option<(u64, ShownTurn)>,
}

impl RecordingPanel {
    /// Reads the registered people (and who has stored voice samples) for
    /// the dock once per people revision, on the background executor.
    pub(super) fn sync_dock_people(&mut self, cx: &mut Context<Self>) {
        if !self.visible || self.model(cx).recording.is_none() {
            return;
        }
        let Some(library_revision) = self.library_link_revision(cx) else {
            return;
        };
        let revision = self.state.read(cx).people_revision();
        if self.dock_known_revision == Some(revision) {
            return;
        }
        self.dock_known_revision = Some(revision);
        let library = self.state.read(cx).library().clone();
        let samples = self.state.update(cx, |state, cx| state.people_samples(cx));
        let known = cx.background_executor().spawn(async move {
            let root = library.root();
            let people = match broscribe_core::index::Index::open_readonly(root) {
                Ok(index) => index.list_person_profiles().unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            // Without samples nobody shows "known voice"; naming still works.
            let voices: BTreeSet<String> = samples
                .await
                .map(|samples| {
                    samples
                        .all()
                        .iter()
                        .filter(|p| !p.confirmed.is_empty() || !p.weak.is_empty())
                        .map(|p| p.person_id.as_str().to_owned())
                        .collect()
                })
                .unwrap_or_default();
            let known: Vec<KnownPerson> = people
                .into_iter()
                .map(|p| KnownPerson {
                    has_voice: voices.contains(p.id.as_str()),
                    id: p.id.as_str().to_owned(),
                    folded: broscribe_core::names::folded_name(&p.name),
                    name: p.name,
                    emails: p.emails,
                    is_self: p.is_self,
                    hue: p.hue,
                })
                .collect();
            dock::KnownPeople::new(known)
        });
        cx.spawn(async move |this, cx| {
            let known = known.await;
            this.update(cx, |this, cx| {
                if this.library_link_is_current(Some(library_revision), cx)
                    && this.dock_known_revision == Some(revision)
                    && this.dock_known.all() != known.all()
                {
                    this.dock_known = Rc::new(known);
                    this.dock_known_generation = this.dock_known_generation.wrapping_add(1);
                    this.dock_view_cache = None;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// The dock's target and chips now; `None` without an active recording.
    pub(super) fn dock_view(&mut self, cx: &App) -> Option<Rc<DockView>> {
        let model = self.model(cx);
        let recording = model.recording.as_ref()?;
        let session = &recording.session_id;
        if self.dock_order.0.as_ref() != Some(session) {
            self.dock_order = (Some(session.clone()), Vec::new());
            self.dock_view_cache = None;
        }
        let matched = self.library_link_revision(cx).is_some();
        let confirmed: Vec<(String, String)> = self
            .confirmed
            .iter()
            .filter(|_| matched)
            .map(|(id, person)| (id.clone(), person.name.clone()))
            .collect();
        let key = DockViewKey {
            session_id: session.clone(),
            dock_revision: model.dock_revision(),
            matched,
            dock_known_generation: self.dock_known_generation,
            confirmed,
            dock_target: self.dock_target.clone(),
        };
        if let Some((cached_key, cached)) = &self.dock_view_cache
            && *cached_key == key
        {
            return Some(Rc::clone(cached));
        }
        let people = dock::people(DockInputs {
            observed: &recording.observed_roster,
            expected: &recording.expected_roster,
            confirmed: &key.confirmed,
            turns: &model.turns,
            known: matched.then_some(&self.dock_known),
        });
        let people = dock::stable_order(&mut self.dock_order.1, people);
        let (mut target, retargeted) = dock::target_turn(&self.dock_target, &model.turns);
        // Nothing is being said while paused; an older turn can still be named.
        if recording.status == RecordingStatus::Paused && !retargeted {
            target = None;
        }
        let chips = dock::chips(people, &model.turns, target);
        let view = Rc::new(DockView {
            target: target.cloned(),
            retargeted,
            chips,
        });
        self.dock_view_cache = Some((key, Rc::clone(&view)));
        Some(view)
    }

    fn dock_paused(&self, cx: &App) -> bool {
        self.model(cx)
            .recording
            .as_ref()
            .is_some_and(|r| r.status == RecordingStatus::Paused)
    }

    /// Names (or confirms) the dock's turn as the picked person.
    pub(super) fn dock_pick(
        &mut self,
        pick: DockPick,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.library_link_is_current(Some(pick.library_revision), cx) || self.live_pending() {
            return;
        }
        let connected = self.daemon.read(cx).connected;
        let paused = self.dock_paused(cx);
        let Some(view) = self.dock_view(cx) else {
            return;
        };
        let Some(turn) = view.target.as_ref() else {
            return;
        };
        // An open picker names the dock's turn too; a chip answers it.
        let picker_open = self.live_naming.is_some();
        if self
            .live_naming
            .as_ref()
            .is_some_and(|naming| naming.shown != ShownTurn::of(turn))
        {
            return;
        }
        if dock::blocked_key(Some(turn), paused, connected).is_some() {
            return;
        }
        let DockPick {
            person,
            shown,
            decision,
            ..
        } = pick;
        let intended = view
            .chips
            .iter()
            .find(|c| c.person.identity() == person)
            .and_then(|c| dock::tap(&c.person, turn));
        if shown != ShownTurn::of(turn) || intended.as_ref() != Some(&decision) {
            if shown.session_id == turn.session_id {
                self.set_live_status(
                    &shown.session_id,
                    &shown.turn_id,
                    ControlStatus::Failed(Key::PanelDockChanged.into()),
                );
                cx.notify();
            }
            return;
        }
        let (action, person_ref) = decision;
        self.live_decision(shown, action, Some(person_ref), window, cx);
        if picker_open {
            self.transcript_focus.focus(window, cx);
        }
    }

    /// *Back to speaking now*: the dock follows the speaker again.
    pub(super) fn dock_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.live_naming.is_some() {
            self.cancel_live_naming(window, cx);
        } else {
            self.dock_target = DockTarget::SpeakingNow;
            cx.notify();
        }
    }

    /// **1–4** name the dock's turn. `true` when the key was one of them.
    pub(super) fn dock_key(
        &mut self,
        keys: &DockKeys,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.live_naming.is_some() {
            return false;
        }
        if event.keystroke.key == "enter"
            && !event.keystroke.modifiers.modified()
            && self.dock_focus.is_focused(window)
            && let Some((revision, shown)) = &keys.confirm
        {
            if self.library_link_is_current(Some(*revision), cx)
                && self
                    .dock_view(cx)
                    .and_then(|view| view.target.as_ref().map(ShownTurn::of))
                    .is_some_and(|turn| turn == *shown)
            {
                self.run_shown_live_action(shown, Some(*revision), LiveAction::Confirm, window, cx);
            }
            return true;
        }
        let Some(ix) = dock::key_index(&event.keystroke.key, event.keystroke.modifiers.modified())
        else {
            return false;
        };
        if let Some(pick) = &keys.people[ix] {
            self.dock_pick(pick.clone(), window, cx);
        }
        true
    }

    fn person_actions(
        &self,
        chip: &Chip,
        naming: Result<DockPick, Key>,
        library_revision: Option<u64>,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        library_revision?;
        let session = self.model(cx).active_session()?;
        let target = self.attendance_target(session, cx);
        let person = chip.person.clone();
        let panel = cx.weak_entity();
        let locale = i18n::locale(cx);
        let actions = i18n::fmt_in(
            locale,
            Key::PeopleStateActionsFor,
            &[("name", &person.name)],
        );
        let sources = person
            .sources
            .iter()
            .map(|source| source.words_in(locale))
            .collect::<Vec<_>>()
            .join(" · ");
        let status = chip.state.words_in(locale);
        let detail = if sources.is_empty() {
            status
        } else {
            format!("{status} · {sources}")
        };
        let live_block = if self.dock_paused(cx) {
            Some(Key::PanelDockPaused)
        } else if self.live_pending() {
            Some(Key::PanelDockBusy)
        } else if self.live_naming.is_some() {
            Some(Key::PanelDockChoosing)
        } else {
            None
        };
        let name_block = naming.as_ref().err().copied();
        let attendance_busy = self.roster_open
            || self.pending(Control::Participant, Some(session))
            || self.pending(Control::Roster, Some(session));
        Some(
            Button::new(SharedString::from(format!(
                "dock-actions-{}",
                person.identity()
            )))
            .child(
                div()
                    .min_w_0()
                    .whitespace_normal()
                    .text_role(TextRole::Caption)
                    .child(detail.clone()),
            )
            .accessibility_label(format!("{detail} · {}", person.name))
            .tooltip(actions.clone())
            .dropdown_caret(true)
            .ghost()
            .w_full()
            .h_auto()
            .min_h(kit::CONTROL_XS)
            .px_2()
            .py(kit::SPACE_HALF)
            .justify_between()
            .text_color(cx.theme().muted_foreground)
            .disabled(!self.daemon.read(cx).connected || person.ambiguous)
            .opens_menu(actions, move |menu, _, cx| {
                use gpui::assets::IconName;
                let pick = naming.as_ref().ok().cloned();
                let pick_panel = panel.clone();
                let mut menu = menu.item(
                    kit::MenuItem::new(i18n::t(Key::PanelDockNameActive, cx))
                        .icon(IconName::User)
                        .disabled(name_block.is_some())
                        .when_some(name_block, |item, key| item.detail(i18n::t(key, cx)))
                        .on_click(move |window, cx| {
                            if let Some(pick) = pick.clone() {
                                let _ = pick_panel
                                    .update(cx, |this, cx| this.dock_pick(pick, window, cx));
                            }
                        }),
                );
                // Compute the suggested-turn batch lazily only when the user
                // actually opens the chip's menu (never per chip per render frame).
                let batch: VecDeque<_> = panel
                    .read_with(cx, |this, cx| {
                        this.model(cx)
                            .turns
                            .iter()
                            .filter_map(|turn| {
                                let suggested = dock::suggested_person(turn)?;
                                person
                                    .is(suggested)
                                    .then(|| (ShownTurn::of(turn), suggested.person_id.clone()))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !batch.is_empty() {
                    let panel = panel.clone();
                    menu = menu.item(
                        kit::MenuItem::new(i18n::plural(
                            i18n::PluralKey::PanelDockAcceptSuggested,
                            batch.len() as u64,
                            cx,
                        ))
                        .icon(IconName::Check)
                        .disabled(live_block.is_some())
                        .when_some(live_block, |item, key| item.detail(i18n::t(key, cx)))
                        .on_click(move |window, cx| {
                            let _ = panel.update(cx, |this, cx| {
                                this.accept_live_batch(batch.clone(), library_revision, window, cx)
                            });
                        }),
                    );
                }
                let panel = panel.clone();
                let target = target.clone();
                let person = person.clone();
                let attended = person.sources.contains(&dock::ChipSource::Attended);
                menu.separator().item(
                    kit::MenuItem::new(i18n::t(
                        if attended {
                            Key::PanelDockRemoveAttendance
                        } else {
                            Key::PanelDockConfirmAttendance
                        },
                        cx,
                    ))
                    .icon(if attended {
                        IconName::Minus
                    } else {
                        IconName::Check
                    })
                    .disabled(attendance_busy)
                    .detail(i18n::t(
                        if attendance_busy {
                            Key::PanelDockAttendanceBusy
                        } else if attended {
                            Key::PanelDockRemoveDetail
                        } else {
                            Key::PanelDockConfirmDetail
                        },
                        cx,
                    ))
                    .on_click(move |window, cx| {
                        let _ = panel.update(cx, |this, cx| {
                            if !this.attendance_is_current(&target, cx) {
                                return;
                            }
                            let Some(current) = this.dock_view(cx).and_then(|view| {
                                view.chips
                                    .iter()
                                    .find(|chip| chip.person.identity() == person.identity())
                                    .cloned()
                            }) else {
                                return;
                            };
                            if current.person.person_ref() != person.person_ref()
                                || current.person.name != person.name
                                || current.person.sources.contains(&dock::ChipSource::Attended)
                                    != attended
                            {
                                return;
                            }
                            if attended {
                                if let Some(id) = &person.person_id {
                                    this.remove_participant(&target, id, window, cx);
                                }
                            } else if let Some(person_ref) = person.person_ref() {
                                this.submit_attendance(
                                    &target,
                                    (person_ref, person.name.clone()),
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        });
                    }),
                )
            })
            .full_width()
            .into_any_element(),
        )
    }

    fn add_someone(
        &self,
        target: AttendanceTarget,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let disabled = target.library_revision.is_none() || self.live_naming.is_some();
        let title = i18n::t(Key::PanelDockAddTitle, cx);
        let trigger = kit::text_action(
            "dock-someone-new",
            i18n::t(Key::PanelDockAdd, cx),
            cx,
            move |this, window, cx| {
                this.open_dock_attendance(&target, window, cx);
            },
        )
        .tooltip(title)
        .track_focus(&self.dock_add_focus)
        .disabled(disabled);
        let (Some(popover), Some((picker, _))) = (&self.dock_attendance, &self.picker) else {
            return trigger.into_any_element();
        };
        let body = kit::stack()
            .child(crate::ui::subheading("dock-add-heading", title))
            .child(picker.clone())
            .child(
                text_line(
                    "dock-add-scope",
                    Role::Label,
                    i18n::t(Key::PanelDockAddScope, cx),
                )
                .text_role(TextRole::Caption),
            )
            .children(self.dock_attendance_status(cx));
        popover.render("dock-add-popover", trigger, title, body, window, cx)
    }

    /// The current line at the foot of the transcript and its people controls.
    /// `narrow` stacks the person cards (a narrow panel, or the Live rail);
    /// `hide_blocked` leaves out why they can't be used (a narrow panel only,
    /// unless the line was retargeted).
    pub(super) fn speaking_dock(
        &mut self,
        narrow: bool,
        hide_blocked: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<SpeakingDock> {
        let connected = self.daemon.read(cx).connected;
        let paused = self.dock_paused(cx);
        let view = self.dock_view(cx)?;
        let busy = self.live_pending();
        let target = view.target.as_ref();
        let attendance = self.attendance_target(self.model(cx).active_session()?, cx);
        let library_revision = attendance.library_revision;
        let locale = i18n::locale(cx);
        let blocked = dock::blocked_key(target, paused, connected);
        let library_unavailable = library_revision.is_none();
        let muted = cx.theme().muted_foreground;
        let (title, spoken_title) = dock::target_titles_in(locale, target, view.retargeted);
        let people_title = i18n::t_in(locale, Key::PanelDockPeople);
        let keyboard_available = !busy && self.live_naming.is_none();
        let mut shortcuts = DockKeys {
            confirm: target
                .filter(|turn| {
                    keyboard_available
                        && dock::suggested_person(turn).is_some()
                        && blocked.is_none()
                })
                .and_then(|turn| Some((library_revision?, ShownTurn::of(turn)))),
            ..DockKeys::default()
        };
        let chips: Vec<_> = view
            .chips
            .iter()
            .enumerate()
            .map(|(ix, chip)| {
                let disc = match chip.state {
                    ChipState::TapToConfirm | ChipState::Suggested(_) => kit::Disc::Suggested,
                    _ => chip
                        .person
                        .hue
                        .map_or(kit::Disc::Voice(None), kit::Disc::Person),
                };
                let person = chip.person.identity();
                let reason = blocked.or({
                    if library_unavailable {
                        Some(Key::PanelLibraryUnavailable)
                    } else if busy {
                        Some(Key::PanelDockWaiting)
                    } else if chip.person.ambiguous {
                        Some(Key::PanelDockAmbiguous)
                    } else {
                        None
                    }
                });
                let naming = if let Some(reason) = reason {
                    Err(reason)
                } else {
                    target
                        .zip(library_revision)
                        .and_then(|(turn, library_revision)| {
                            Some(DockPick {
                                library_revision,
                                person: person.clone(),
                                shown: ShownTurn::of(turn),
                                decision: dock::tap(&chip.person, turn)?,
                            })
                        })
                        .ok_or(Key::PanelDockAlreadyNamed)
                };
                let pick = naming.as_ref().ok().cloned();
                let active_key = chip.key.filter(|_| keyboard_available && pick.is_some());
                if let Some(key) = active_key {
                    shortcuts.people[key] = pick.clone();
                }
                // A press names the person and turn it started on: when either
                // changes before the release, the button is a new element and
                // the click is dropped.
                let id = pick.as_ref().map_or_else(
                    || format!("dock-person-{person}"),
                    |pick| {
                        use std::hash::{Hash as _, Hasher as _};

                        let mut hash = std::hash::DefaultHasher::new();
                        (
                            pick.shown.element_version(),
                            pick.library_revision,
                            pick.decision.0 as u8,
                            &pick.decision.1,
                        )
                            .hash(&mut hash);
                        format!("dock-person-{person}-{}", hash.finish())
                    },
                );
                let button = Button::new(SharedString::from(id))
                    .debug_selector(move || format!("dock-person-{ix}"))
                    .ghost()
                    .w_full()
                    .h_auto()
                    .min_h(gpui::rems(1.75))
                    .px_2()
                    .py(kit::SPACE_HALF)
                    .accessibility_label(chip.spoken_in(
                        locale,
                        target.filter(|_| pick.is_some()),
                        active_key,
                    ))
                    .child(
                        div()
                            .flex()
                            .w_full()
                            .min_w_0()
                            .items_center()
                            .gap(kit::SPACE_2)
                            .when_some(chip.key, |row, key| {
                                let stroke = gpui::Keystroke::parse(["1", "2", "3", "4"][key])
                                    .expect("a digit is a keystroke");
                                row.child(
                                    div()
                                        .flex_none()
                                        .debug_selector(move || format!("dock-person-key-{ix}"))
                                        .child(gpui::component::kbd::Kbd::new(stroke)),
                                )
                            })
                            .child(kit::person_avatar(
                                ("dock-avatar", ix),
                                match disc {
                                    kit::Disc::Person(hue) => kit::AvatarIdentity::Person {
                                        name: &chip.person.name,
                                        hue,
                                    },
                                    _ => kit::AvatarIdentity::Suggested {
                                        name: &chip.person.name,
                                    },
                                },
                                kit::AvatarSize::Sm,
                                cx,
                            ))
                            .child(
                                div()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .text_role(TextRole::Label)
                                    .child(chip.person.first_name().to_owned()),
                            ),
                    )
                    .when_some(naming.as_ref().err().copied(), |button, reason| {
                        kit::disable_with_reason(button, true, i18n::t_in(locale, reason), cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(pick) = pick.clone() {
                            this.dock_pick(pick, window, cx);
                        }
                    }));
                let detail = self
                    .person_actions(chip, naming, library_revision, cx)
                    .unwrap_or_else(|| {
                        div()
                            .px_2()
                            .py(kit::SPACE_HALF)
                            .text_role(TextRole::Caption)
                            .text_color(muted)
                            .child(chip.state.words_in(locale))
                            .into_any_element()
                    });
                kit::focus_context(
                    div()
                        .debug_selector(move || format!("dock-person-card-{ix}"))
                        .flex()
                        .flex_col()
                        .when_else(
                            narrow,
                            |card| card.w_full().min_w_0().flex_none(),
                            |card| card.flex_1().min_w(gpui::rems(6.5)).max_w(gpui::rems(12.)),
                        )
                        .rounded(kit::RADIUS_CONTROL)
                        .border_1()
                        .border_color(cx.theme().input)
                        .bg(crate::ui::brand::brand(cx).surface_inset)
                        .when(chip.state == ChipState::TapToConfirm, |card| {
                            let colours = crate::ui::brand::brand(cx);
                            card.bg(colours.selected).border_color(colours.selected)
                        })
                        .child(button)
                        .child(
                            div()
                                .border_t_1()
                                .border_color(cx.theme().border)
                                .child(detail),
                        ),
                )
            })
            .collect();
        let dock_keys = shortcuts.clone();
        let speaker = |turn: &LiveTurn| {
            if turn.track == Track::Mic {
                track_label_in(locale, turn.track).to_owned()
            } else {
                turn_badge_in(locale, turn)
            }
        };
        let now = div()
            .debug_selector(|| "live-speaking-now".into())
            .flex()
            .flex_col()
            .flex_none()
            .gap(kit::SPACE_1)
            .border_t_1()
            .border_color(cx.theme().border)
            .p(kit::SPACE_2)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(kit::SPACE_2)
                    .gap_y(kit::SPACE_HALF)
                    .child(
                        crate::ui::subheading("dock-title", title)
                            .aria_label(spoken_title.clone())
                            .text_role(TextRole::Caption)
                            .font_weight(gpui::FontWeight::SEMIBOLD),
                    )
                    .when_some(target, |row, turn| {
                        row.child(Self::transcript_time(format_clock(turn.start_s), false, cx))
                            .child(
                                kit::badge(kit::BadgeTone::Outline, speaker(turn), cx).max_w_full(),
                            )
                    })
                    .when_some(blocked.filter(|_| target.is_none()), |row, reason| {
                        row.child(
                            text_line("dock-turn", Role::Label, i18n::t_in(locale, reason))
                                .min_w_0()
                                .text_role(TextRole::Caption)
                                .text_color(muted),
                        )
                    })
                    .when(view.retargeted, |el| {
                        el.child(kit::text_action(
                            "dock-back",
                            i18n::t_in(locale, Key::PanelDockBack),
                            cx,
                            |this, window, cx| {
                                this.dock_back(window, cx);
                            },
                        ))
                    }),
            )
            .when_some(target, |row, turn| {
                let time = crate::ui::format::spoken_position_in(locale, turn.start_s);
                row.child(
                    text_line("dock-turn", Role::Label, turn.text.clone())
                        .aria_label(i18n::fmt_in(
                            locale,
                            Key::LibraryRowSnippet,
                            &[
                                ("speaker", &speaker(turn)),
                                ("time", &time),
                                ("text", &turn.text),
                            ],
                        ))
                        .text_role(TextRole::Reading)
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .line_clamp(if narrow { 2 } else { 3 }),
                )
            })
            .into_any_element();
        let keys: Vec<_> = shortcuts
            .people
            .iter()
            .enumerate()
            .filter_map(|(index, pick)| pick.as_ref().map(|_| index + 1))
            .collect();
        let hint = if view.chips.is_empty() && !library_unavailable {
            Some(i18n::t_in(locale, Key::PanelDockNobodyListed).to_owned())
        } else {
            dock::key_hint_in(locale, &keys)
        };
        let spoken_keys = keys
            .iter()
            .map(usize::to_string)
            .chain(shortcuts.confirm.is_some().then(|| "Enter".to_owned()))
            .collect::<Vec<_>>()
            .join(" ");
        let people = div()
            .id(SharedString::from(format!(
                "speaking-dock-{}-{}",
                attendance.session,
                library_revision.unwrap_or_default()
            )))
            .debug_selector(|| "speaking-dock".into())
            .role(Role::Group)
            .aria_label(spoken_title)
            .when(!spoken_keys.is_empty(), |dock| {
                dock.aria_keyshortcuts(spoken_keys)
            })
            .track_focus(&self.dock_focus.clone().tab_index(0).tab_stop(true))
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if this.dock_key(&dock_keys, event, window, cx) {
                        cx.stop_propagation();
                    }
                }),
            )
            .flex()
            .flex_col()
            .gap(kit::SPACE_1)
            .flex_none()
            .mx(kit::SPACE_2)
            .when(library_unavailable, |el| {
                el.child(
                    text_line(
                        "dock-library",
                        Role::Label,
                        i18n::t_in(locale, Key::PanelLibraryUnavailable),
                    )
                    .text_role(TextRole::Caption)
                    .text_color(muted),
                )
            })
            .when(!hide_blocked || view.retargeted, |el| {
                el.when_some(blocked.filter(|_| target.is_some()), |el, why| {
                    el.child(
                        text_line("dock-blocked", Role::Label, i18n::t_in(locale, why))
                            .text_role(TextRole::Caption)
                            .text_color(muted),
                    )
                })
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_baseline()
                    .gap_x(kit::SPACE_2)
                    .child(
                        crate::ui::subheading("dock-people-title", people_title)
                            .text_role(TextRole::Caption)
                            .font_weight(gpui::FontWeight::SEMIBOLD),
                    )
                    .when_some(hint, |el, hint| {
                        el.child(
                            text_line("dock-hint", Role::Label, hint)
                                .text_role(TextRole::Caption)
                                .text_color(muted),
                        )
                    })
                    .child(
                        div()
                            .ml_auto()
                            .child(kit::focus_target(self.add_someone(attendance, window, cx))),
                    ),
            )
            .child(
                div()
                    .id("dock-people")
                    .debug_selector(|| "dock-people".into())
                    .role(Role::List)
                    .aria_label(people_title)
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap(kit::SPACE_2)
                    .flex_none()
                    .children(chips),
            )
            .child(
                text_line(
                    "live-explanation",
                    Role::Label,
                    i18n::t_in(locale, Key::PanelLiveExplanation),
                )
                .debug_selector(|| "live-explanation".into())
                .text_role(TextRole::Caption)
                .text_color(muted),
            )
            .when(self.dock_attendance.is_none(), |dock| {
                dock.children(self.dock_attendance_status(cx))
            });
        // The dock takes focus for its keys: a ring shows it has it.
        let people = kit::focus_ring(&self.dock_focus, people)
            .rounded(kit::RADIUS_CONTROL)
            .into_any_element();
        Some(SpeakingDock {
            now,
            people,
            keys: shortcuts,
        })
    }
}
