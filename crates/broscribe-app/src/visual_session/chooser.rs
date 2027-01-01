//! One view per picker request. Checking a row may query metadata only.
//! A completed choice still needs fresh host evidence and separate consent.

use std::rc::Rc;

use super::{
    Area, VisualSelection, WindowList, picker::BoundWindow, purpose_label, single_activation,
};
use crate::i18n::{self, Key};
use crate::ui::type_scale::{TextRole, TextRoleExt as _};
use crate::ui::{kit, text_line};
use broscribe_platform::visual_context::{DocumentProbe, Purpose, Region, SessionId};
use gpui::component::input::{InputEvent, InputState};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, Styled as _, Subscription, Task,
    WeakFocusHandle, Window, WindowId, div, rems,
};

pub enum ChooserEvent {
    Cancelled,
    /// Pass to VisualSession::offer only after independently rechecking the
    /// exact document, crop, permissions and session. This is not a grant.
    /// Keep a clone on the owner loop while the worker checks the scope.
    Review(Rc<VisualSelection>),
}

enum Step {
    Windows(Box<WindowList>),
    Checking { _task: Task<()> },
    Edit(Box<Form>),
    Failed,
    Closed,
}

pub struct VisualChooser {
    owner: WindowId,
    ocr_available: bool,
    session: Option<SessionId>,
    purpose: Purpose,
    opener: Option<WeakFocusHandle>,
    root: FocusHandle,
    safe: FocusHandle,
    step: Step,
    // Preserve the unavailable message when a failed check consumes the
    // list. Closing the chooser still releases this request.
    lease: Option<Rc<Subscription>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ChooserEvent> for VisualChooser {}

impl VisualChooser {
    pub(super) fn accessibility_only(mut self) -> Self {
        self.ocr_available = false;
        self
    }

    /// Inspect only the selected row, off the UI loop, from selection through
    /// Review and subsequent read attempts. Use the same platform source
    /// that listed the windows.
    pub fn new(list: WindowList, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut chooser = Self::empty(list.picker.purpose, window, cx);
        chooser.present(list, window, cx);
        chooser
    }

    /// Keep Cancel and Escape available while the agent, settings and
    /// window list are checked. Dropping this chooser cancels the handoff.
    pub(super) fn loading(
        purpose: Purpose,
        picker: Task<Option<super::VisualPicker>>,
        inspector: Box<dyn broscribe_platform::WindowInspector>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut chooser = Self::empty(purpose, window, cx);
        let task = cx.spawn_in(window, async move |this, cx| {
            let list = async {
                let picker = picker.await?;
                let work = cx.update(|_, cx| picker.windows(inspector, cx)).ok()?;
                work.await.ok()
            }
            .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if matches!(this.step, Step::Checking { .. }) {
                    this.step = Step::Failed;
                    if let Some(list) = list {
                        this.present(list, window, cx);
                    }
                    cx.notify();
                }
            });
        });
        chooser.step = Step::Checking { _task: task };
        chooser
    }

    fn empty(purpose: Purpose, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let owner = window.window_handle().window_id();
        let weak = cx.weak_entity();
        let subscriptions = vec![
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.cancel(window, cx);
                }
            }),
            cx.observe_window_visibility(window, |this, visibility, window, cx| {
                if !visibility.is_visible() {
                    this.cancel(window, cx);
                }
            }),
            cx.on_window_closed(move |cx, id| {
                if id == owner {
                    let _ = weak.update(cx, |this, cx| this.close(ChooserEvent::Cancelled, cx));
                }
            }),
        ];
        let opener = window.focused(cx).map(|handle| handle.downgrade());
        let safe = cx.focus_handle().tab_stop(true);
        if window.is_window_active() && window.is_visible() {
            safe.focus(window, cx);
        }
        Self {
            owner,
            ocr_available: purpose == Purpose::Meeting,
            session: None,
            purpose,
            opener,
            root: cx.focus_handle(),
            safe,
            step: Step::Failed,
            lease: None,
            _subscriptions: subscriptions,
        }
    }

    fn present(&mut self, list: WindowList, window: &Window, cx: &mut Context<Self>) {
        if let [Some(capture), Some(policy)] =
            list.picker.ends.each_ref().map(gpui::WeakEntity::upgrade)
            && list.picker.active()
            && self.purpose == list.picker.purpose
            && window.is_window_active()
            && window.is_visible()
        {
            self._subscriptions.extend([capture, policy].map(|end| {
                cx.observe_release_in(&end, window, |this, _, window, cx| this.cancel(window, cx))
            }));
            self.session = Some(list.picker.session.clone());
            self.step = Step::Windows(Box::new(list));
        }
    }

    fn current(&self, window: &Window) -> bool {
        window.window_handle().window_id() == self.owner
            && window.is_window_active()
            && window.is_visible()
            && self.root.is_rendered(window)
            && self.session.as_ref().is_some_and(SessionId::active)
    }

    pub fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.finish(ChooserEvent::Cancelled, window, cx);
    }

    fn finish(&mut self, event: ChooserEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.step, Step::Closed)
            && window.window_handle().window_id() == self.owner
            // Cancel receives focus before the first frame has a dispatch tree.
            && (self.safe.is_focused(window) || self.root.contains_focused(window, cx))
            && let Some(opener) = self.opener.as_ref().and_then(WeakFocusHandle::upgrade)
            && opener.is_rendered(window)
        {
            opener.focus(window, cx);
        }
        self.close(event, cx);
    }

    fn close(&mut self, event: ChooserEvent, cx: &mut Context<Self>) {
        if !matches!(self.step, Step::Closed) {
            self.step = Step::Closed;
            self.lease = None;
            cx.emit(event);
            cx.notify();
        }
    }

    fn choose(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.current(window) {
            return self.cancel(window, cx);
        }
        let step = std::mem::replace(&mut self.step, Step::Failed);
        let Step::Windows(list) = step else {
            self.step = step;
            return;
        };
        self.safe.focus(window, cx);
        let Some(row) = list.entries().get(index).cloned() else {
            return self.cancel(window, cx);
        };
        self.lease = Some(list.picker.lease.clone());
        let inspector = list.inspector.clone();
        let purpose = self.purpose;
        let interrupt = list.picker.interrupt.clone();
        let work = list.picker.probe(cx, move |current| {
            let check = inspector.document_inspector(purpose, &row, interrupt, current)?;
            let probe = DocumentProbe::new(row, inspector, check.inspect, check.watch_document);
            let target = probe.observe(None, current)?;
            Some((probe, target, check.attach))
        });
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = work.await.flatten();
            let _ = this.update_in(cx, |this, window, cx| {
                if !matches!(this.step, Step::Checking { .. }) {
                    return;
                }
                if !this.current(window) {
                    return this.cancel(window, cx);
                }
                let ready = result.and_then(|(probe, target, attach)| {
                    let bound = list.bind(index, target, probe)?;
                    // The policy outlives the chooser and releases the watch
                    // even if a stale selection or a stalled read survives.
                    let [_, policy] = &bound.picker.ends;
                    let policy = policy.upgrade()?;
                    let watch = attach()?;
                    policy.update(cx, |_, cx| cx.on_release(move |_, _| drop(watch)).detach());
                    Some(bound)
                });
                if !this.current(window) {
                    return this.cancel(window, cx);
                }
                this.step = match ready {
                    Some(bound) => Step::Edit(Box::new(Form::new(bound, window, cx))),
                    None => Step::Failed,
                };
                cx.notify();
            });
        });
        self.step = Step::Checking { _task: task };
        cx.notify();
    }

    fn review(&mut self, shown: (Area, bool), window: &mut Window, cx: &mut Context<Self>) {
        let Step::Edit(form) = &self.step else { return };
        if !self.current(window) {
            return self.cancel(window, cx);
        }
        // Never submit an edit or a recognition setting that wasn't shown.
        if form.choice(cx) != Some(shown) {
            return;
        }
        let Step::Edit(form) = std::mem::replace(&mut self.step, Step::Failed) else {
            unreachable!()
        };
        self.safe.focus(window, cx);
        let Form { bound, .. } = *form;
        let Some(area) = bound.scope(shown.0, shown.1).target.area() else {
            return self.cancel(window, cx);
        };
        let probe = bound.probe.clone();
        let work = bound
            .picker
            .probe(cx, move |current| probe.observe(Some(area), current));
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = work.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !matches!(this.step, Step::Checking { .. }) {
                    return;
                }
                if !this.current(window) {
                    return this.cancel(window, cx);
                }
                // Compare the entire original target before applying the
                // displayed crop. Never adapt coordinates to a new document.
                if !result
                    .flatten()
                    .is_some_and(|current| current == bound.target)
                {
                    this.step = Step::Failed;
                    cx.notify();
                    return;
                }
                let Some(choice) = bound.select(shown.0, shown.1) else {
                    return this.cancel(window, cx);
                };
                this.finish(ChooserEvent::Review(Rc::new(choice)), window, cx);
            });
        });
        self.step = Step::Checking { _task: task };
        cx.notify();
    }
}

struct Form {
    bound: BoundWindow,
    whole: bool,
    ocr: bool,
    fields: [Entity<InputState>; 4],
    _changes: [Subscription; 4],
}

impl Form {
    fn new(bound: BoundWindow, window: &mut Window, cx: &mut Context<VisualChooser>) -> Self {
        let fields = ["0", "0", "", ""].map(|initial| {
            cx.new(|cx| {
                let mut field = InputState::new(window, cx).default_value(initial);
                field.select_all(window, cx);
                field
            })
        });
        let changes = fields.each_ref().map(|field| {
            cx.subscribe(field, |_, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
        });
        Self {
            bound,
            whole: false,
            ocr: false,
            fields,
            _changes: changes,
        }
    }

    fn choice(&self, cx: &App) -> Option<(Area, bool)> {
        let area = if self.whole {
            Area::WholeWindow
        } else {
            let [x, y, width, height] = self.fields.each_ref().map(|field| {
                let value = field.read(cx).value();
                let value = value.trim();
                if value.bytes().all(|b| b.is_ascii_digit()) {
                    value.parse::<u32>().ok()
                } else {
                    None
                }
            });
            Area::Region(Region {
                x: x?,
                y: y?,
                width: width?,
                height: height?,
            })
        };
        self.bound
            .scope(area, self.ocr)
            .valid()
            .then_some((area, self.ocr))
    }

    fn render(&self, ocr_available: bool, cx: &Context<VisualChooser>) -> impl IntoElement {
        let t = |key| i18n::t(key, cx);
        let target = &self.bound.target;
        let source = i18n::fmt(
            Key::VisualDimensions,
            &[
                ("window", &target.window_id.to_string()),
                ("app", &target.app_id),
                ("width", &target.width.to_string()),
                ("height", &target.height.to_string()),
            ],
            cx,
        );
        let mut modes =
            kit::ChoiceGroup::new(kit::choice_row(), "visual-modes", t(Key::VisualChooseArea));
        for (whole, id, key) in [
            (false, "visual-crop", Key::VisualCrop),
            (true, "visual-whole", Key::VisualWholeWindow),
        ] {
            modes = modes.option(kit::radio_option(
                id,
                t(key),
                self.whole == whole,
                true,
                cx,
                move |this, _, cx| {
                    if let Step::Edit(form) = &mut this.step {
                        form.whole = whole;
                        cx.notify();
                    }
                },
            ));
        }
        let mut body = kit::stack()
            .w_full()
            .min_w_0()
            .child(text_line("visual-dimensions", Role::Label, source).text_role(TextRole::Label))
            .child(single_press(modes));
        if !self.whole {
            let mut fields = div().flex().flex_wrap().w_full().gap(kit::SPACE_2);
            for (index, key) in [
                Key::VisualLeft,
                Key::VisualTop,
                Key::VisualWidth,
                Key::VisualHeight,
            ]
            .into_iter()
            .enumerate()
            {
                fields = fields.child(
                    kit::stack()
                        .flex_1()
                        .min_w(rems(7.))
                        .child(
                            text_line(("visual-axis", index), Role::Label, t(key))
                                .text_role(TextRole::Caption),
                        )
                        .child(
                            kit::Input::new(&self.fields[index])
                                .aria_label(t(key))
                                .w_full(),
                        ),
                );
            }
            body = body.child(fields).child(
                text_line(
                    "visual-bounds",
                    Role::Status,
                    t(if self.choice(cx).is_none() {
                        Key::VisualInvalidArea
                    } else {
                        Key::VisualOrigin
                    }),
                )
                .text_role(TextRole::Caption),
            );
        }
        if ocr_available {
            body = body.child(single_press(
                kit::Checkbox::new("visual-ocr")
                    .label(t(Key::VisualUseOcr))
                    .checked(self.ocr)
                    .on_change(cx.listener(|this, checked, _, cx| {
                        if let Step::Edit(form) = &mut this.step {
                            form.ocr = *checked;
                            cx.notify();
                        }
                    })),
            ));
        }
        body.child(
            text_line(
                "visual-route",
                Role::Label,
                t(if self.ocr {
                    Key::VisualOcr
                } else {
                    Key::VisualAccessibility
                }),
            )
            .text_role(TextRole::Body),
        )
    }
}

// A double-click can land on a new control when a row opens the form
// or Review gives way to Cancel or Close. Keep text selection in fields.
fn single_press(control: impl IntoElement) -> impl IntoElement {
    div()
        .w_full()
        .capture_any_mouse_down(|event, _, cx| {
            if event.click_count != 1 {
                cx.stop_propagation();
            }
        })
        .child(control)
}

impl Render for VisualChooser {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if matches!(self.step, Step::Closed) || self.owner != window.window_handle().window_id() {
            return div().into_any_element();
        }
        let t = |key| i18n::t(key, cx);
        let dismiss = match &self.step {
            Step::Failed => Key::CommonClose,
            Step::Windows(list) if list.entries().is_empty() => Key::CommonClose,
            _ => Key::CommonCancel,
        };
        let cancel =
            kit::button("visual-back", t(dismiss), true, cx, Self::cancel).track_focus(&self.safe);
        let mut action = None;
        let mut body = kit::stack().w_full().min_w_0();
        let status = match &self.step {
            Step::Windows(list) if !list.entries().is_empty() => {
                for (index, row) in list.entries().iter().enumerate() {
                    let name = i18n::fmt(
                        Key::VisualCandidate,
                        &[("window", &row.window_id.to_string()), ("app", &row.app_id)],
                        cx,
                    );
                    body = body.child(
                        kit::button(
                            ("visual-window", index),
                            name.clone(),
                            true,
                            cx,
                            move |this, window, cx| this.choose(index, window, cx),
                        )
                        .max_w_full()
                        .tooltip(name),
                    );
                }
                Key::VisualChooseWindow
            }
            Step::Windows(..) => Key::VisualNoWindows,
            Step::Checking { .. } => Key::VisualChecking,
            Step::Failed => Key::VisualUnavailable,
            Step::Edit(form) => {
                body = body.child(form.render(self.ocr_available, cx));
                let shown = form.choice(cx);
                let review = kit::Button::new("visual-review")
                    .label(t(Key::VisualReview))
                    .on_click(cx.listener(move |this, event, window, cx| {
                        if let Some(choice) = shown
                            && single_activation(event)
                        {
                            this.review(choice, window, cx);
                        }
                        cx.stop_propagation();
                    }));
                let review = kit::disable_action(review, shown.is_none(), cx);
                action = Some(kit::primary(review, shown.is_none(), cx));
                Key::VisualChooseArea
            }
            Step::Closed => unreachable!(),
        };
        let footer = match action {
            Some(review) => kit::confirm_actions(cancel, review, cx),
            None => div().flex().justify_end().child(cancel),
        };
        kit::card(&self.root, cx)
            .key_context("VisualChooser")
            .track_focus(&self.root)
            .size_full()
            .min_w_0()
            .min_h_0()
            .capture_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
                    this.cancel(window, cx);
                    cx.stop_propagation();
                }
            }))
            .capture_action(
                cx.listener(|this, _: &gpui::base::actions::Cancel, window, cx| {
                    this.cancel(window, cx);
                    cx.stop_propagation();
                }),
            )
            .child(
                kit::scroll_y("visual-choices")
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .child(
                        kit::stack()
                            .w_full()
                            .min_w_0()
                            .p(kit::SPACE_2)
                            .child(
                                text_line("visual-step", Role::Status, t(status))
                                    .text_role(TextRole::Label),
                            )
                            .child(
                                text_line(
                                    "visual-reason",
                                    Role::Label,
                                    purpose_label(self.purpose, cx),
                                )
                                .text_role(TextRole::Body),
                            )
                            .child(body),
                    ),
            )
            .child(single_press(footer))
            .into_any_element()
    }
}
