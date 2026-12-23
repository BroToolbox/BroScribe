//! Adversarial probes against the kit's focus reveal, in the reviewers'
//! style: long lists in small windows, nested areas, a dialog opened from
//! scrolled content, Largest text, Shift+Tab from the end, content inserted
//! while a control holds focus, a text size change while focused, a field
//! taller than its area, and Tab in every kind of multi-line field. Round
//! 14 adds popovers drawn by virtual-list rows (the kit's and the
//! toolkit's), text-only dialog bodies alone and inside a scrolling body,
//! and races between a view placing a list and a reveal.

use broscribe_core::config::ReadingSize;
use gpui::component::input::{Textarea as NativeTextarea, TextareaState};
use gpui::{
    AnyElement, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable as _, IntoElement,
    Pixels, Render, TestAppContext, VisualTestContext, Window, div, px, rems,
};

use super::*;

type Build = Box<dyn Fn(&mut Probe, &mut Window, &mut Context<Probe>) -> AnyElement>;

/// A view whose body a probe builds.
struct Probe {
    build: Build,
    inserted: usize,
    focus: Vec<FocusHandle>,
}

impl Probe {
    fn new(
        cx: &mut Context<Self>,
        handles: usize,
        build: impl Fn(&mut Probe, &mut Window, &mut Context<Probe>) -> AnyElement + 'static,
    ) -> Self {
        Self {
            build: Box::new(build),
            inserted: 0,
            focus: (0..handles).map(|_| cx.focus_handle()).collect(),
        }
    }
}

impl Render for Probe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let build = std::mem::replace(
            &mut self.build,
            Box::new(|_, _, _| div().into_any_element()),
        );
        let body = build(self, window, cx);
        self.build = build;
        div().size_full().flex().flex_col().child(body)
    }
}

fn button(id: impl Into<ElementId>, label: impl Into<SharedString>, cx: &Context<Probe>) -> Button {
    design_button(id, label, ActionStyle::default(), cx, |_, _, _| {})
}

/// The bounds of the control whose accessible label is `label`.
fn bounds_of(visual: &mut VisualTestContext, label: &str) -> Bounds<Pixels> {
    visual.update(|window, _| {
        gpui::base::test_support::snapshots(window)
            .into_iter()
            .find(|node| node.label() == Some(label))
            .unwrap_or_else(|| panic!("no control named {label:?}"))
            .bounds()
    })
}

/// A key pressed and released, as buttons activate on release.
fn press(visual: &mut VisualTestContext, key: &'static str) {
    let keystroke = gpui::Keystroke::parse(key).unwrap();
    visual.simulate_event(gpui::KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(gpui::KeyUpEvent { keystroke });
    visual.run_until_parked();
}

fn draw(visual: &mut VisualTestContext) {
    for _ in 0..3 {
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
    }
}

fn assert_shows(visual: &mut VisualTestContext, label: &str, area: &'static str) {
    let control = bounds_of(visual, label).dilate(RING_OUTSET);
    let viewport = visual.debug_bounds(area).expect("the area is drawn");
    assert!(
        control.top() >= viewport.top() - px(0.5)
            && control.bottom() <= viewport.bottom() + px(0.5),
        "{label:?} at {control:?} is outside {area} {viewport:?}"
    );
}

/// Probe 1: rows are inserted above the focused control while it holds
/// focus (a live list growing). The control stays in view without moving
/// focus; the person never lost sight of it.
#[gpui::test]
fn probe_content_inserted_above_a_focused_control_keeps_it_in_view(cx: &mut TestAppContext) {
    let (view, visual) = root_window(cx, 480., 320., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 1, |this, _, cx| {
                scroll_y("probe-inserted")
                    .debug_selector(|| "probe-inserted".into())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .children((0..this.inserted).map(|i| {
                        div()
                            .h(rems(3.))
                            .child(format!("Inserted line {i}"))
                            .into_any_element()
                    }))
                    .children((0..6).map(|i| {
                        div()
                            .h(rems(3.))
                            .child(format!("Line {i}"))
                            .into_any_element()
                    }))
                    .child(button("probe-target", "Target", cx).track_focus(&this.focus[0]))
                    .into_any_element()
            })
        })
    });
    visual.update(|window, cx| view.read(cx).focus[0].clone().focus(window, cx));
    draw(visual);
    assert_shows(visual, "Target", "probe-inserted");
    view.update(visual, |view, cx| {
        view.inserted = 12;
        cx.notify();
    });
    draw(visual);
    assert_shows(visual, "Target", "probe-inserted");
    // Scrolling away by hand is the person's choice: a later insertion
    // above does not pull the view back.
    let area = visual.debug_bounds("probe-inserted").unwrap();
    visual.simulate_event(gpui::ScrollEvent {
        position: area.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(2000.))),
        ..Default::default()
    });
    draw(visual);
    let before = bounds_of(visual, "Target");
    view.update(visual, |view, cx| {
        view.inserted = 14;
        cx.notify();
    });
    draw(visual);
    assert!(
        bounds_of(visual, "Target").top() > before.top(),
        "scrolled away stays away"
    );
}

/// Probe 2: Shift+Tab onto controls taller than their area that lie wholly
/// above the viewport: a card-sized button, and a multi-line field. Before
/// round 13 the reveal stopped with the control's bottom edge at the
/// viewport's top, showing none of it; a field still shows its caret.
#[gpui::test]
fn probe_shift_tab_onto_controls_taller_than_their_area_shows_them(cx: &mut TestAppContext) {
    let (view, visual) = root_window(cx, 480., 260., |window, cx| {
        let field = cx.new(|cx| TextareaState::new(window, cx));
        cx.new(move |cx| {
            let field = field.clone();
            Probe::new(cx, 2, move |this, _, cx| {
                scroll_y("probe-tall")
                    .debug_selector(|| "probe-tall".into())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        Textarea::new(&field)
                            .h(rems(40.))
                            .flex_none()
                            .aria_label("Tall notes"),
                    )
                    .child(div().h(rems(30.)).flex_none())
                    .child(
                        button("probe-tall-card", "Tall card", cx)
                            .h(rems(40.))
                            .flex_none(),
                    )
                    .child(div().h(rems(30.)).flex_none())
                    .child(button("probe-after", "After", cx).track_focus(&this.focus[0]))
                    .into_any_element()
            })
        })
    });
    visual.update(|window, cx| view.read(cx).focus[0].clone().focus(window, cx));
    draw(visual);
    assert_shows(visual, "After", "probe-tall");
    for label in ["Tall card", "Tall notes"] {
        visual.simulate_keystrokes("shift-tab");
        draw(visual);
        let control = bounds_of(visual, label);
        let area = visual.debug_bounds("probe-tall").unwrap();
        // The card shows its end; the field shows the part with its caret.
        assert!(
            control.intersects(&area)
                && (label != "Tall card" || control.bottom() <= area.bottom() + px(0.5)),
            "{label} at {control:?} shows in {area:?}"
        );
    }
}

/// Probe 3: three nested scroll areas. Tab to a control hidden in all
/// three reveals it through every ancestor, both directions, at both
/// sizes, in a small window.
#[gpui::test]
fn probe_three_nested_areas_reveal_through_every_ancestor(cx: &mut TestAppContext) {
    let (_, visual) = root_window(cx, 520., 360., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 0, |_, _, cx| {
                let inner = scroll_y("probe-inner")
                    .max_h(rems(6.))
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .children((0..8).map(|i| {
                        button(("probe-inner-button", i as usize), format!("Inner {i}"), cx)
                    }));
                let middle = scroll_y("probe-middle")
                    .max_h(rems(12.))
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .children((0..4).map(|i| {
                        button(
                            ("probe-middle-button", i as usize),
                            format!("Middle {i}"),
                            cx,
                        )
                    }))
                    .child(inner);
                scroll_y("probe-outer")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .children((0..6).map(|i| {
                        button(("probe-outer-button", i as usize), format!("Outer {i}"), cx)
                    }))
                    .child(middle)
                    .into_any_element()
            })
        })
    });
    assert_tab_region_at_both_sizes(
        visual,
        "Three nested areas",
        "probe-inner",
        &["Inner 0", "Inner 7"],
    );
}

/// Probe 4: a dialog opened from the bottom of a scrolled page. Its long
/// body reveals each control; Escape returns focus to the opener, still in
/// view.
#[gpui::test]
fn probe_dialog_opened_from_scrolled_content(cx: &mut TestAppContext) {
    let (view, visual) = root_window(cx, 520., 360., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 1, |this, _, cx| {
                let opener = this.focus[0].clone();
                scroll_y("probe-page")
                    .debug_selector(|| "probe-page".into())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .children((0..10).map(|i| {
                        button(("probe-page-button", i as usize), format!("Page {i}"), cx)
                    }))
                    .child(
                        design_button(
                            "probe-open",
                            "Open dialog",
                            ActionStyle::default(),
                            cx,
                            move |_, window, cx| {
                                window.open_dialog(cx, |dialog, _, _| {
                                    dialog
                                        .title(super::dialog_heading(
                                            "probe-dialog-title",
                                            "Synthetic dialog",
                                        ))
                                        .scroll_body(
                                            "probe-dialog-body",
                                            div().flex().flex_col().gap(SPACE_2).children(
                                                (0..16).map(|i| {
                                                    Button::new(("probe-dialog-button", i as usize))
                                                        .label(format!("Choice {i}"))
                                                }),
                                            ),
                                        )
                                });
                            },
                        )
                        .track_focus(&opener),
                    )
                    .into_any_element()
            })
        })
    });
    use_text_size(visual, ReadingSize::Largest);
    visual.update(|window, cx| view.read(cx).focus[0].clone().focus(window, cx));
    draw(visual);
    assert_shows(visual, "Open dialog", "probe-page");
    press(visual, "enter");
    draw(visual);
    assert_tab_region(
        visual,
        "Dialog from scrolled content",
        "probe-dialog-body",
        &["Choice 0", "Choice 15"],
    );
    visual.simulate_keystrokes("escape");
    visual.run_until_parked();
    draw(visual);
    visual.update(|window, cx| assert!(view.read(cx).focus[0].is_focused(window)));
    assert_shows(visual, "Open dialog", "probe-page");
}

/// Probe 5: Shift+Tab from the last of a long list of choices in a kit
/// popover, at Largest in a small window, all the way to the first.
#[gpui::test]
fn probe_shift_tab_from_the_end_of_a_long_popover_list(cx: &mut TestAppContext) {
    struct Choices {
        opener: FocusHandle,
        last: FocusHandle,
        popover: KitPopover,
    }
    impl Render for Choices {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let trigger = design_button(
                "probe-popover-opener",
                "Choose",
                ActionStyle::default(),
                cx,
                |this: &mut Choices, window, cx| {
                    this.popover.toggle(window, cx);
                    cx.notify();
                },
            )
            .track_focus(&self.opener);
            let last = self.last.clone();
            div().size_full().p(SPACE_4).child(self.popover.render(
                "probe-long-list",
                trigger,
                "Choices",
                || {
                    stack()
                        .items_stretch()
                        .children((0..30).map(|i| {
                            let item = design_button(
                                ("probe-choice", i as usize),
                                format!("Option {i}"),
                                ActionStyle::default(),
                                cx,
                                |_, _, _| {},
                            );
                            if i == 29 {
                                item.track_focus(&last)
                            } else {
                                item
                            }
                        }))
                        .into_any_element()
                },
                window,
                cx,
            ))
        }
    }
    let (view, visual) = root_window(cx, 420., 300., |_, cx| {
        cx.new(|cx| {
            let opener = cx.focus_handle();
            Choices {
                popover: KitPopover::new(opener.clone(), cx),
                opener,
                last: cx.focus_handle(),
            }
        })
    });
    use_text_size(visual, ReadingSize::Largest);
    view.update_in(visual, |view, window, cx| {
        view.popover.toggle(window, cx);
        cx.notify();
    });
    draw(visual);
    let last = view.read_with(visual, |view, _| view.last.clone());
    visual.update(|window, cx| last.focus(window, cx));
    draw(visual);
    assert_shows(visual, "Option 29", "kit-popover-panel");
    assert_tab_region(
        visual,
        "Long popover list from the end",
        "probe-long-list",
        &["Option 0", "Option 29"],
    );
}

/// Probe 6: the text size grows while a control near the bottom holds
/// focus; the reflow pushes it out of the area, and the area brings it
/// back without moving focus.
#[gpui::test]
fn probe_text_size_change_while_focused_keeps_the_control_in_view(cx: &mut TestAppContext) {
    let (view, visual) = root_window(cx, 480., 320., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 1, |this, _, cx| {
                scroll_y("probe-reflow")
                    .debug_selector(|| "probe-reflow".into())
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(SPACE_2)
                    .children((0..4).map(|i| div().child(format!("A paragraph of synthetic text number {i} that wraps when the text grows."))))
                    .child(button("probe-reflow-target", "Keep me", cx).track_focus(&this.focus[0]))
                    .into_any_element()
            })
        })
    });
    use_text_size(visual, ReadingSize::Standard);
    visual.update(|window, cx| view.read(cx).focus[0].clone().focus(window, cx));
    draw(visual);
    assert_shows(visual, "Keep me", "probe-reflow");
    use_text_size(visual, ReadingSize::Largest);
    draw(visual);
    visual.update(|window, cx| assert!(view.read(cx).focus[0].is_focused(window)));
    assert_shows(visual, "Keep me", "probe-reflow");
}

/// Probe 7: Tab and Shift+Tab leave every kind of multi-line field, the
/// kit's and a bare toolkit one alike, and the block-indent key does not
/// indent: the rule is a key binding, not a wrapper some views forget.
#[gpui::test]
fn probe_tab_leaves_every_multiline_field(cx: &mut TestAppContext) {
    struct Fields(Entity<TextareaState>, Entity<TextareaState>);
    impl Render for Fields {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .flex()
                .flex_col()
                .gap(SPACE_2)
                .child(design_button(
                    "probe-before",
                    "Before",
                    ActionStyle::default(),
                    cx,
                    |_, _, _| {},
                ))
                .child(Textarea::new(&self.0).h(rems(6.)).aria_label("Kit field"))
                .child(focus_target(NativeTextarea::new(&self.1).h(rems(6.))))
                .child(design_button(
                    "probe-after",
                    "After",
                    ActionStyle::default(),
                    cx,
                    |_, _, _| {},
                ))
        }
    }
    let (view, visual) = root_window(cx, 480., 420., |window, cx| {
        let kit_field = cx.new(|cx| TextareaState::new(window, cx));
        let bare_field = cx.new(|cx| TextareaState::new(window, cx));
        cx.new(|_| Fields(kit_field, bare_field))
    });
    let fields = visual.update(|_, cx| {
        let view = view.read(cx);
        [view.0.clone(), view.1.clone()]
    });
    for (index, field) in fields.iter().enumerate() {
        let focus = visual.update(|_, cx| field.focus_handle(cx));
        for (leave, back) in [("tab", "shift-tab"), ("shift-tab", "tab")] {
            visual.update(|window, cx| focus.focus(window, cx));
            draw(visual);
            visual.simulate_keystrokes(leave);
            draw(visual);
            visual.update(|window, _| {
                assert!(!focus.is_focused(window), "field {index}: {leave} stayed")
            });
            visual.simulate_keystrokes(back);
            draw(visual);
            visual.update(|window, _| {
                assert!(
                    focus.is_focused(window),
                    "field {index}: {back} did not return"
                )
            });
        }
        let indent = if cfg!(target_os = "macos") {
            "cmd-]"
        } else {
            "ctrl-]"
        };
        visual.update(|window, cx| focus.focus(window, cx));
        visual.simulate_keystrokes(indent);
        draw(visual);
        visual.update(|_, cx| {
            assert_eq!(
                field.read(cx).value(),
                "",
                "field {index} gained text or indentation"
            );
        });
    }
}

/// The accessible name of the focused element.
fn focused_label(visual: &mut VisualTestContext) -> String {
    visual.update(|window, _| {
        window.activate_a11y_for_tests();
        window.refresh();
    });
    draw(visual);
    visual.update(|window, _| {
        let tree: serde_json::Value =
            serde_json::from_str(&window.debug_a11y_tree_json().unwrap_or_default())
                .unwrap_or_default();
        tree["gpui_focus"]
            .as_str()
            .and_then(|node| tree["nodes"][node]["aria"]["label"].as_str())
            .unwrap_or_default()
            .to_owned()
    })
}

/// Press `key` and say where focus went.
fn press_to(visual: &mut VisualTestContext, key: &str) -> String {
    visual.simulate_keystrokes(key);
    draw(visual);
    focused_label(visual)
}

/// Sixty rows with a button each in a kit virtual list; row 30 hosts an
/// open popover (a kit popover, or the toolkit's with a kit layer).
struct HostedRows {
    list: gpui::ListState,
    opener: FocusHandle,
    popover: KitPopover,
    toolkit: bool,
}

const HOST: usize = 30;

impl HostedRows {
    fn new(toolkit: bool, cx: &mut Context<Self>) -> Self {
        let opener = cx.focus_handle();
        Self {
            list: gpui::ListState::new(60, gpui::ListAlignment::Top, px(200.)),
            popover: KitPopover::new(opener.clone(), cx),
            opener,
            toolkit,
        }
    }

    fn row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let row_button = design_button(
            ("probe-row", ix),
            format!("Row {ix}"),
            ActionStyle::default(),
            cx,
            |_, _, _| {},
        );
        let row = div().flex().gap(SPACE_2).p(SPACE_1);
        if ix != HOST {
            return row.child(row_button).into_any_element();
        }
        let row_button = row_button.track_focus(&self.opener);
        if self.toolkit {
            return row
                .child(
                    gpui::component::popover::Popover::new("probe-toolkit-popover")
                        .open(true)
                        .trigger(row_button)
                        .content(layered("probe-toolkit-layer", "Row popover", |_, _, _| {
                            stack()
                                .child(Button::new("probe-toolkit-a").label("Inside A"))
                                .child(Button::new("probe-toolkit-b").label("Inside B"))
                        })),
                )
                .into_any_element();
        }
        let content = stack()
            .child(probe_button("probe-inside-a", "Inside A", cx))
            .child(probe_button("probe-inside-b", "Inside B", cx))
            .into_any_element();
        row.child(self.popover.render(
            "probe-hosted",
            row_button,
            "Row popover",
            move || content,
            window,
            cx,
        ))
        .into_any_element()
    }
}

fn probe_button<V: 'static>(id: impl Into<ElementId>, label: &str, cx: &Context<V>) -> Button {
    design_button(
        id,
        label.to_owned(),
        ActionStyle::default(),
        cx,
        |_, _, _| {},
    )
}

impl Render for HostedRows {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        div().size_full().flex().flex_col().child(
            virtual_list("probe-rows", &self.list, move |ix, window, cx| {
                view.update(cx, |this, cx| this.row(ix, window, cx))
            })
            .tab_items(|_| true)
            .flex_1()
            .min_h_0(),
        )
    }
}

fn hosted_rows_walk(cx: &mut TestAppContext, toolkit: bool) {
    let (view, visual) = root_window(cx, 420., 300., |_, cx| {
        cx.new(|cx| HostedRows::new(toolkit, cx))
    });
    use_text_size(visual, ReadingSize::Largest);
    view.update_in(visual, |view, window, cx| {
        view.list.scroll_to(gpui::ListOffset {
            item_ix: HOST - 1,
            offset_in_item: px(0.),
        });
        if !view.toolkit {
            view.popover.toggle(window, cx);
        }
        cx.notify();
    });
    draw(visual);
    let context = if toolkit {
        "Toolkit popover in a list row at Largest"
    } else {
        "Kit popover in a list row at Largest"
    };
    assert_tab_region(
        visual,
        context,
        "probe-rows",
        &["Row 0", "Row 59", "Inside A", "Inside B"],
    );
    // The popover sits right after its row, both ways, even after Tab
    // went far past it and the list scrolled its row away.
    assert!(tab_to(visual, "Inside B"), "{context}: reach Inside B");
    assert_eq!(press_to(visual, "tab"), "Row 31", "{context}");
    // A key press per frame, as a held key gives at most.
    for _ in 0..15 {
        press_to(visual, "tab");
    }
    assert_eq!(focused_label(visual), "Row 46", "{context}");
    for _ in 0..15 {
        visual.simulate_keystrokes("shift-tab");
        draw(visual);
    }
    assert_eq!(focused_label(visual), "Row 31", "{context}");
    assert_eq!(press_to(visual, "shift-tab"), "Inside B", "{context}");
    assert_eq!(press_to(visual, "shift-tab"), "Inside A", "{context}");
    assert_eq!(press_to(visual, "shift-tab"), "Row 30", "{context}");
    assert_eq!(press_to(visual, "tab"), "Inside A", "{context}");
}

/// Probe 8: a kit popover drawn by a virtual-list row, at Largest in a
/// small window: Tab passes through it right after its row in both
/// directions, and comes back to it after the list scrolled the row away.
#[gpui::test]
fn probe_kit_popover_in_a_virtual_list_row_keeps_its_place(cx: &mut TestAppContext) {
    hosted_rows_walk(cx, false);
}

/// Probe 9: the same with the toolkit's own popover, whose content is a
/// kit layer.
#[gpui::test]
fn probe_toolkit_popover_in_a_virtual_list_row_keeps_its_place(cx: &mut TestAppContext) {
    hosted_rows_walk(cx, true);
}

/// A dialog whose body holds only `lines` lines of text.
fn open_text_dialog(visual: &mut VisualTestContext, lines: usize) {
    visual.update(|window, cx| {
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(super::dialog_heading(
                    "probe-notes-title",
                    "Synthetic notes",
                ))
                .scroll_text_body(
                    "probe-text-body",
                    "Probe text",
                    None,
                    stack().children((0..lines).map(|i| {
                        div().child(format!(
                            "Synthetic line {i} about the observatory rota and its volunteers."
                        ))
                    })),
                )
        });
    });
    draw(visual);
}

#[gpui::test]
fn localized_dialog_close_keeps_cancel_and_tab_order(cx: &mut TestAppContext) {
    use std::{cell::Cell, rc::Rc};

    use crate::i18n::{Locale, apply_locale};

    let (view, visual) = root_window(cx, 480., 360., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 1, |this, _, cx| {
                probe_button("probe-opener", "Open", cx)
                    .track_focus(&this.focus[0])
                    .into_any_element()
            })
        })
    });
    let opener = view.read_with(visual, |probe, _| probe.focus[0].clone());
    let cancel_calls = Rc::new(Cell::new(0));
    let close_calls = Rc::new(Cell::new(0));
    let (body, footer) = visual.update(|window, cx| {
        let body = cx.focus_handle();
        let footer = cx.focus_handle();
        opener.focus(window, cx);
        apply_locale(Locale::FrFr, cx);
        let (body_focus, footer_focus) = (body.clone(), footer.clone());
        let (cancel_calls, close_calls) = (cancel_calls.clone(), close_calls.clone());
        window.open_dialog(cx, move |dialog, _, _| {
            let (cancel_calls, close_calls) = (cancel_calls.clone(), close_calls.clone());
            dialog
                .close_button(false)
                .entrance(DialogEntrance::None)
                .title(dialog_title_with_close(dialog_heading(
                    "probe-title",
                    "Test dialog",
                )))
                .scroll_body(
                    "probe-body",
                    Button::new("probe-body-action")
                        .label("Body")
                        .track_focus(&body_focus),
                )
                .footer(
                    Button::new("probe-footer")
                        .label("Footer")
                        .track_focus(&footer_focus),
                )
                .on_cancel(move |_, _, _| cancel_calls.replace(cancel_calls.get() + 1) > 0)
                .on_close(move |_, _, _| close_calls.set(close_calls.get() + 1))
        });
        (body, footer)
    });
    draw(visual);
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    let close = tree.find("close");
    assert_eq!(tree.read(close), ("Button", "Fermer"));
    assert!(
        tree.nodes[close]
            .actions
            .iter()
            .any(|action| action == "Click")
    );
    visual.update(|window, cx| {
        apply_locale(Locale::PtBr, cx);
        body.focus(window, cx);
        window.focus_next(cx);
        assert!(footer.is_focused(window));
        window.focus_next(cx);
    });
    draw(visual);
    let tree = visual.update(crate::ui::a11y_tree::draw_and_read);
    assert_eq!(tree.read(tree.find("close")), ("Button", "Fechar"));
    assert!(visual.update(|window, _| {
        gpui::base::test_support::snapshots(window)
            .iter()
            .any(|node| node.label() == Some("Fechar") && node.focused() == Some(true))
    }));

    press(visual, "space");
    assert_eq!(cancel_calls.get(), 1);
    assert_eq!(close_calls.get(), 0);
    visual.update(|window, cx| {
        assert!(window.has_active_dialog(cx));
        body.focus(window, cx);
    });
    dialog_gate::click(visual, "close", Role::Button);
    assert_eq!(cancel_calls.get(), 2);
    assert_eq!(close_calls.get(), 1);
    visual.update(|window, cx| {
        assert!(!window.has_active_dialog(cx));
        assert!(opener.is_focused(window));
    });
}

/// Probe 10: text-only dialog bodies at Largest. A long one is one Tab stop
/// the keys scroll; a short one adds no stop.
#[gpui::test]
fn probe_text_only_dialog_bodies_scroll_from_the_keyboard(cx: &mut TestAppContext) {
    let (_, visual) = root_window(cx, 480., 360., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 0, |_, _, cx| {
                probe_button("probe-behind", "Behind", cx).into_any_element()
            })
        })
    });
    use_text_size(visual, ReadingSize::Largest);
    open_text_dialog(visual, 30);
    assert!(assert_text_region(
        visual,
        "Long text dialog at Largest",
        "probe-text-body",
        "Probe text"
    ));
    visual.simulate_keystrokes("escape");
    draw(visual);
    use_text_size(visual, ReadingSize::Standard);
    resize(visual, 1200., 900.);
    open_text_dialog(visual, 1);
    assert!(!assert_text_region(
        visual,
        "Short text dialog",
        "probe-text-body",
        "Probe text"
    ));
}

/// Probe 11: a text region inside a dialog body that also scrolls, at
/// Largest in a short window: Tab reaches the controls around it and the
/// region; End scrolls the region to its end, then the body so the
/// region's end shows.
#[gpui::test]
fn probe_text_region_inside_a_scrolling_dialog_body(cx: &mut TestAppContext) {
    let (_, visual) = root_window(cx, 480., 320., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 0, |_, _, cx| {
                probe_button("probe-behind", "Behind", cx).into_any_element()
            })
        })
    });
    use_text_size(visual, ReadingSize::Largest);
    visual.update(|window, cx| {
        window.open_dialog(cx, move |dialog, _, _| {
            dialog
                .title(super::dialog_heading(
                    "probe-steps-title",
                    "Synthetic steps",
                ))
                .scroll_body(
                    "probe-dialog-body",
                    stack()
                        .gap(SPACE_2)
                        .child(Button::new("probe-before").label("Before"))
                        .child(
                            scroll_y("probe-steps")
                                .text_region("Probe steps")
                                .max_h(rems(8.))
                                .children(
                                    (0..12).map(|i| div().child(format!("Synthetic step {i}"))),
                                ),
                        )
                        .child(Button::new("probe-after").label("After")),
                )
        });
    });
    draw(visual);
    assert_tab_region(
        visual,
        "Dialog body with a text region",
        "probe-dialog-body",
        &["Before", "Probe steps", "After"],
    );
    assert!(assert_text_region(
        visual,
        "Text region in a dialog body",
        "probe-steps",
        "Probe steps"
    ));
    assert!(tab_to(visual, "Probe steps"));
    let body = |visual: &mut VisualTestContext| {
        draw(visual);
        focus_scroll::trace::position(|name| name == "probe-dialog-body").expect("drawn")
    };
    let before = body(visual);
    visual.simulate_keystrokes("end");
    visual.simulate_keystrokes("end");
    let after = body(visual);
    assert!(
        after.offset < before.offset || before.at_end,
        "End past the region's end scrolls the body: {} then {}",
        before.detail,
        after.detail
    );
}

/// Sixty rows with a button each, every button's handle registered with the
/// list (as the transcript and search register theirs), so a focused row
/// that is out of view is still drawn.
struct FocusRows {
    list: gpui::ListState,
    buttons: Vec<FocusHandle>,
}

impl FocusRows {
    fn new(cx: &mut Context<Self>) -> Self {
        let buttons: Vec<FocusHandle> = (0..60).map(|_| cx.focus_handle()).collect();
        let list = gpui::ListState::new(0, gpui::ListAlignment::Top, px(200.));
        list.splice_focusable(0..0, buttons.iter().cloned().map(Some));
        Self { list, buttons }
    }
}

impl Render for FocusRows {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        div().size_full().flex().flex_col().child(
            virtual_list("probe-focus-rows", &self.list, move |ix, _, cx| {
                view.update(cx, |this, cx| {
                    div()
                        .p(SPACE_1)
                        .child(
                            probe_button(("probe-focus-row", ix), &format!("Row {ix}"), cx)
                                .track_focus(&this.buttons[ix]),
                        )
                        .into_any_element()
                })
            })
            .tab_items(|_| true)
            .flex_1()
            .min_h_0(),
        )
    }
}

/// Probe 12: in one frame the view focuses row 5 (out of view) and puts the
/// list at row 40, as a restore does. The view's place stays (one owner per
/// frame); the next Tab goes on from row 5 and shows row 6.
#[gpui::test]
fn probe_a_place_set_with_a_focus_change_stays(cx: &mut TestAppContext) {
    let (view, visual) = root_window(cx, 420., 300., |_, cx| cx.new(FocusRows::new));
    use_text_size(visual, ReadingSize::Largest);
    view.update_in(visual, |view, window, cx| {
        view.buttons[5].focus(window, cx);
        view.list.scroll_to(gpui::ListOffset {
            item_ix: 40,
            offset_in_item: px(0.),
        });
        cx.notify();
    });
    draw(visual);
    view.read_with(visual, |view, _| {
        assert_eq!(
            view.list.logical_scroll_top().item_ix,
            40,
            "the view's place stays"
        );
    });
    assert_eq!(press_to(visual, "tab"), "Row 6");
    view.read_with(visual, |view, _| {
        assert_eq!(view.list.item_is_above_viewport(6), Some(false));
        assert_eq!(view.list.item_is_below_viewport(6), Some(false));
    });
}

/// Probe 13: Tab past the drawn rows asks the list to bring the next row
/// into view; before that frame is drawn, the view moves the list
/// elsewhere. The view's place stays, focus stays on a live stop, and the
/// next Tab reaches the next row in view.
#[gpui::test]
fn probe_a_view_move_during_a_tab_continuation_keeps_focus(cx: &mut TestAppContext) {
    let (view, visual) = root_window(cx, 420., 300., |_, cx| cx.new(FocusRows::new));
    use_text_size(visual, ReadingSize::Largest);
    // The last drawn row, so the next Tab has to scroll.
    let last_drawn = view.read_with(visual, |view, _| {
        (0..60)
            .take_while(|ix| view.list.item_is_below_viewport(*ix) == Some(false))
            .last()
            .unwrap()
    });
    view.update_in(visual, |view, window, cx| {
        view.buttons[last_drawn].focus(window, cx)
    });
    draw(visual);
    visual.simulate_keystrokes("tab");
    view.update(visual, |view, cx| {
        view.list.scroll_to(gpui::ListOffset {
            item_ix: 50,
            offset_in_item: px(0.),
        });
        cx.notify();
    });
    draw(visual);
    draw(visual);
    let label = focused_label(visual);
    assert!(
        label == format!("Row {last_drawn}") || label == format!("Row {}", last_drawn + 1),
        "focus stays on a live stop: {label:?}"
    );
    let next = if label == format!("Row {last_drawn}") {
        last_drawn + 1
    } else {
        last_drawn + 2
    };
    assert_eq!(press_to(visual, "tab"), format!("Row {next}"));
    view.read_with(visual, |view, _| {
        assert_eq!(view.list.item_is_below_viewport(next), Some(false));
        assert_eq!(view.list.item_is_above_viewport(next), Some(false));
    });
}

/// Forty rows in a kit virtual list inside a scrolling page, between a
/// button before it and one after; only the selected row's button is a Tab
/// stop (a list box's roving stop), and the view names that row in
/// `tab_items`. `extra` is a row whose button is a stop the view does not
/// name; the selected row can host an open kit popover.
struct SelectionRows {
    list: gpui::ListState,
    page: gpui::ScrollHandle,
    selected: Option<usize>,
    extra: Option<usize>,
    extra_focus: FocusHandle,
    opener: FocusHandle,
    popover: KitPopover,
    hosted: bool,
    after: FocusHandle,
}

impl SelectionRows {
    fn new(cx: &mut Context<Self>) -> Self {
        let opener = cx.focus_handle();
        Self {
            list: gpui::ListState::new(40, gpui::ListAlignment::Top, px(200.)),
            page: gpui::ScrollHandle::new(),
            selected: Some(20),
            extra: None,
            extra_focus: cx.focus_handle(),
            popover: KitPopover::new(opener.clone(), cx),
            opener,
            hosted: false,
            after: cx.focus_handle(),
        }
    }

    fn row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let selected = self.selected == Some(ix);
        let mut button = probe_button(("probe-pick", ix), &format!("Pick {ix}"), cx)
            .tab_stop(selected || self.extra == Some(ix));
        if self.extra == Some(ix) {
            button = button.track_focus(&self.extra_focus);
        }
        let row = div().flex().gap(SPACE_2).p(SPACE_1);
        if !(selected && self.hosted) {
            return row.child(button).into_any_element();
        }
        let content = stack()
            .child(probe_button("probe-pick-inside", "Inside", cx))
            .into_any_element();
        row.child(self.popover.render(
            "probe-pick-hosted",
            button.track_focus(&self.opener),
            "Pick popover",
            move || content,
            window,
            cx,
        ))
        .into_any_element()
    }
}

impl Render for SelectionRows {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        let selected = self.selected;
        scroll_y("probe-pick-page")
            .track_scroll(&self.page)
            .size_full()
            .flex()
            .flex_col()
            .gap(SPACE_2)
            .child(probe_button("probe-before", "Before", cx))
            .child(
                virtual_list("probe-pick-rows", &self.list, move |ix, window, cx| {
                    view.update(cx, |this, cx| this.row(ix, window, cx))
                })
                .tab_items(move |ix| Some(ix) == selected)
                .flex_none()
                .h(rems(9.)),
            )
            .child(probe_button("probe-after", "After", cx).track_focus(&self.after))
            .child(div().h(rems(40.)).child("Synthetic notes under the list."))
    }
}

fn selection_rows(cx: &mut TestAppContext) -> (Entity<SelectionRows>, &mut VisualTestContext) {
    let (view, visual) = root_window(cx, 480., 360., |_, cx| cx.new(SelectionRows::new));
    use_text_size(visual, ReadingSize::Largest);
    (view, visual)
}

/// Probe 14: at Largest in a small window, the wheel moves the selected row
/// (which hosts an open popover) out of view, below and then above. Tab
/// from before the list enters the row and then its popover, and Shift+Tab
/// from after the list enters the popover and then the row: the list is
/// never passed by, whichever side the row went.
#[gpui::test]
fn probe_tab_enters_a_scrolled_away_selection_and_its_popover(cx: &mut TestAppContext) {
    let (view, visual) = selection_rows(cx);
    // The person opens the selected row's popover, then Tabs on.
    view.update_in(visual, |view, window, cx| {
        view.hosted = true;
        view.list.scroll_to(gpui::ListOffset {
            item_ix: 19,
            offset_in_item: px(0.),
        });
        cx.notify();
        window.refresh();
    });
    draw(visual);
    view.update_in(visual, |view, window, cx| view.popover.toggle(window, cx));
    draw(visual);
    assert!(tab_to(visual, "Before"));
    let list = view.read_with(visual, |view, _| view.list.clone());
    for toward_end in [false, true] {
        wheel_to_edge(visual, &list, toward_end);
        assert!(
            list.item_is_above_viewport(20) != Some(false)
                || list.item_is_below_viewport(20) != Some(false),
            "row 20 is out of view"
        );
        assert_eq!(focused_label(visual), "Before");
        assert_eq!(press_to(visual, "tab"), "Pick 20");
        assert_eq!(press_to(visual, "tab"), "Inside");
        assert_eq!(press_to(visual, "tab"), "After");
        wheel_to_edge(visual, &list, toward_end);
        assert_eq!(press_to(visual, "shift-tab"), "Inside");
        assert_eq!(press_to(visual, "shift-tab"), "Pick 20");
        assert_eq!(press_to(visual, "shift-tab"), "Before");
    }
    let page = view.read_with(visual, |view, _| view.page.clone());
    let before = page.offset();
    assert_tab_region_after(
        visual,
        "Scrolled-away selection with a popover at Largest",
        "probe-pick-rows",
        &["Pick 20", "Inside", "Before", "After"],
        |visual| {
            page.set_offset(before);
            wheel_to_edge(visual, &list, true);
        },
    );
}

/// Probe 15: Tab from before the list lands on its entry gate, and before
/// the next frame the view clears the selection: no row holds a stop any
/// more. Focus goes on past the list, never staying on the gate.
#[gpui::test]
fn probe_a_selection_cleared_while_tab_enters_goes_past_the_list(cx: &mut TestAppContext) {
    let (view, visual) = selection_rows(cx);
    let list = view.read_with(visual, |view, _| view.list.clone());
    assert!(tab_to(visual, "Before"));
    wheel_to_edge(visual, &list, true);
    // The root's Tab step onto the gate before the rows (the selection is
    // out of view), with no frame drawn after it yet.
    visual.update(|window, cx| window.focus_next(cx));
    view.update(visual, |view, cx| {
        view.selected = None;
        cx.notify();
    });
    draw(visual);
    assert_eq!(focused_label(visual), "After");
}

/// Probe 19 (council R14B-2): Tab from before the list lands on its entry
/// gate and the list draws one frame, bringing the scrolled-away selected
/// row into view; then a newer request puts focus on the control after the
/// list. The entry belonged to that Tab and is dropped: focus stays where
/// the newer request put it. Before, the entry finished a frame later and
/// took focus back to the row.
#[gpui::test]
fn probe_a_newer_focus_request_cancels_a_pending_list_entry(cx: &mut TestAppContext) {
    let (view, visual) = selection_rows(cx);
    let list = view.read_with(visual, |view, _| view.list.clone());
    assert!(tab_to(visual, "Before"));
    wheel_to_edge(visual, &list, true);
    // The root's Tab step onto the gate before the rows.
    visual.update(|window, cx| window.focus_next(cx));
    // One frame: the list starts bringing row 20 into view.
    visual.update(|window, cx| {
        window.draw(cx).clear(cx);
        window.simulate_next_frame(cx);
    });
    // A newer request moves focus on.
    view.update_in(visual, |view, window, cx| view.after.focus(window, cx));
    draw(visual);
    assert_eq!(focused_label(visual), "After");
    draw(visual);
    assert_eq!(focused_label(visual), "After", "and stays there");
}

/// Probe 20 (council R14B-3): a control near the bottom of a scroll area
/// holds focus, and the window is made shorter. No content moved, so the
/// reveal, which watched where the control sat in the content, left it
/// wholly below the viewport. The area shows it again.
#[gpui::test]
fn probe_a_shorter_window_keeps_the_focused_control_in_view(cx: &mut TestAppContext) {
    let (_, visual) = root_window(cx, 720., 660., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 1, |this, _, cx| {
                // More content below than the window shows, already: the
                // area does not move when the window shrinks.
                scroll_y("probe-shrink")
                    .debug_selector(|| "probe-shrink".into())
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(div().h(px(420.)).flex_none())
                    .child(
                        button("probe-shrink-save", "Save changes", cx).track_focus(&this.focus[0]),
                    )
                    .child(div().h(px(350.)).flex_none())
                    .into_any_element()
            })
        })
    });
    assert!(tab_to(visual, "Save changes"));
    assert_shows(visual, "Save changes", "probe-shrink");
    resize(visual, 720., 330.);
    assert_eq!(focused_label(visual), "Save changes");
    assert_shows(visual, "Save changes", "probe-shrink");
}

/// Probe 16: one wheel turn moves one area. Over a list inside a scrolling
/// page, the wheel moves the list and not the page until the list is at its
/// end; then the wheel goes on to the page.
#[gpui::test]
fn probe_the_wheel_moves_the_list_under_it_before_the_page(cx: &mut TestAppContext) {
    let (view, visual) = selection_rows(cx);
    let (list, page) = view.read_with(visual, |view, _| (view.list.clone(), view.page.clone()));
    let before = page.offset();
    wheel_to_edge(visual, &list, true);
    assert_eq!(
        page.offset(),
        before,
        "the page stayed while the list moved"
    );
    let viewport = list.viewport_bounds();
    visual.simulate_event(gpui::ScrollEvent {
        position: viewport.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), -viewport.size.height)),
        ..Default::default()
    });
    draw(visual);
    assert!(
        page.offset().y < before.y,
        "at the list's end the wheel scrolls the page"
    );
}

/// Probe 17: the view names only row 0, out of view above, while the person
/// works in drawn row 30, which holds a stop the view does not name (the
/// gates are open). Tab from row 30 leaves the list for the control after
/// it, not back into the list through the gate after the rows; Shift+Tab
/// goes back to row 0.
#[gpui::test]
fn probe_tab_inside_a_list_never_stops_on_its_gates(cx: &mut TestAppContext) {
    let (view, visual) = selection_rows(cx);
    view.update(visual, |view, cx| {
        view.selected = Some(0);
        view.extra = Some(30);
        view.list.scroll_to(gpui::ListOffset {
            item_ix: 30,
            offset_in_item: px(0.),
        });
        cx.notify();
    });
    draw(visual);
    // The person clicks row 30's button.
    let click = |visual: &mut VisualTestContext| {
        view.update_in(visual, |view, window, cx| {
            view.extra_focus.focus(window, cx)
        });
        draw(visual);
        assert_eq!(focused_label(visual), "Pick 30");
    };
    click(visual);
    assert_eq!(press_to(visual, "tab"), "After");
    click(visual);
    assert_eq!(press_to(visual, "shift-tab"), "Pick 0");
    assert_eq!(press_to(visual, "shift-tab"), "Before");
}

/// Probe 18: a control in a row holds focus, and the wheel moves the row
/// out of view. The keyboard stays alive: focus stays on the control, the
/// list keeps the row in the frame out of sight, and Tab and Shift+Tab go
/// on from it (here, past the list, as the row is its only stop).
#[gpui::test]
fn probe_the_wheel_moving_the_focused_row_away_keeps_the_keyboard(cx: &mut TestAppContext) {
    let (view, visual) = selection_rows(cx);
    view.update(visual, |view, cx| {
        view.selected = Some(1);
        cx.notify();
    });
    draw(visual);
    let list = view.read_with(visual, |view, _| view.list.clone());
    for (key, beyond) in [("tab", "After"), ("shift-tab", "Before")] {
        list.scroll_to(gpui::ListOffset::default());
        draw(visual);
        assert!(tab_to(visual, "Pick 1"));
        wheel_to_edge(visual, &list, true);
        assert_eq!(list.item_is_above_viewport(1), Some(true));
        assert_eq!(
            focused_label(visual),
            "Pick 1",
            "focus stays on the control"
        );
        assert_eq!(press_to(visual, key), beyond, "{key} goes on from the row");
    }
}

/// Probe 19: focus is inside a popover a row hosts, and the wheel moves
/// that row out of view. Focus stays in the popover (the row and its
/// popover stay in the frame, out of sight), and Tab goes on from there to
/// the control after the list, around the window and back through the row
/// and its popover.
#[gpui::test]
fn probe_focus_in_a_popover_survives_the_wheel_moving_its_row_away(cx: &mut TestAppContext) {
    let (view, visual) = selection_rows(cx);
    view.update_in(visual, |view, window, cx| {
        view.hosted = true;
        view.list.scroll_to(gpui::ListOffset {
            item_ix: 19,
            offset_in_item: px(0.),
        });
        cx.notify();
        window.refresh();
    });
    draw(visual);
    view.update_in(visual, |view, window, cx| view.popover.toggle(window, cx));
    draw(visual);
    assert!(tab_to(visual, "Inside"));
    let list = view.read_with(visual, |view, _| view.list.clone());
    wheel_to_edge(visual, &list, true);
    assert_eq!(list.item_is_above_viewport(20), Some(true));
    assert_eq!(
        focused_label(visual),
        "Inside",
        "focus stays in the popover"
    );
    // The harness window holds one control outside the view, as the app's
    // toolbar is: Tab passes it on the way round.
    for expected in [
        "After",
        super::focus_harness::OUTSIDE,
        "Before",
        "Pick 20",
        "Inside",
    ] {
        assert_eq!(press_to(visual, "tab"), expected);
    }
}

/// Round 15, council (Astra B, R15B-2): a text field with a value and no
/// name passed both laps, its value standing in for its name. A value is
/// what the field holds, not what it is: the harness fails the stop.
#[gpui::test]
#[should_panic(expected = "is a Tab stop with no accessible name")]
fn r16_harness_fails_an_unnamed_field_that_has_a_value(cx: &mut TestAppContext) {
    use gpui::{InteractiveElement as _, Role, StatefulInteractiveElement as _};
    let (_, visual) = root_window(cx, 480., 320., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 1, |probe, _, _| {
                div()
                    .p_4()
                    .child(focus_target(
                        div()
                            .id("probe-unnamed")
                            .role(Role::TextInput)
                            .aria_value("synthetic-value")
                            .track_focus(&probe.focus[0].clone().tab_stop(true))
                            .w(px(100.))
                            .h(px(32.)),
                    ))
                    .into_any_element()
            })
        })
    });
    assert_tab_stops(visual, "Unnamed field with a value", &["synthetic-value"]);
}

/// Round 15, council (Astra B, R15B-3): two buttons named "Edit"; the
/// second leaves the Tab order after the first lap while staying drawn.
/// Comparing the laps by name, the first "Edit" stood in for both and the
/// harness passed. The laps are compared stop by stop (its node), so the
/// lost one fails.
#[gpui::test]
#[should_panic(expected = "the second tab lap never came back to")]
fn r16_harness_fails_a_lap_that_loses_one_of_two_same_named_stops(cx: &mut TestAppContext) {
    use std::{cell::Cell, rc::Rc};
    let removed = Rc::new(Cell::new(false));
    let visits = Rc::new(Cell::new(0usize));
    let (view, visual) = root_window(cx, 480., 320., |_, cx| {
        let removed = removed.clone();
        cx.new(|cx| {
            Probe::new(cx, 3, move |probe, _, cx| {
                let mut row = div().p_4();
                for (ix, focus) in probe.focus.iter().enumerate() {
                    let in_tab_order = ix != 2 || !removed.get();
                    let name = if ix == 0 { "Start" } else { "Edit" };
                    row = row.child(
                        button(("edit-probe", ix), name, cx)
                            .track_focus(focus)
                            .tab_stop(in_tab_order),
                    );
                }
                row.into_any_element()
            })
        })
    });
    view.update_in(visual, |probe, window, cx| {
        let seen = visits.clone();
        cx.on_focus(&probe.focus[2].clone(), window, move |_, _, _| {
            seen.set(seen.get() + 1)
        })
        .detach();
        let count = visits.clone();
        let flag = removed.clone();
        cx.on_focus(&probe.focus[1].clone(), window, move |_, _, cx| {
            // Once the second Edit has had focus, it leaves the Tab order.
            if count.get() > 0 && !flag.replace(true) {
                cx.notify();
            }
        })
        .detach();
        probe.focus[0].focus(window, cx);
    });
    assert_tab_stops(visual, "Repeated accessible names", &["Start", "Edit"]);
}

gpui::actions!(reviewer_fixture, [SwallowTab]);
#[gpui::test]
#[should_panic(expected = "never reached the outside stop")]
fn r17_harness_rejects_a_button_that_traps_both_tab_directions(cx: &mut TestAppContext) {
    use gpui::{InteractiveElement as _, KeyBinding};
    let (view, visual) = root_window(cx, 480., 320., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 1, |this, _, cx| {
                div()
                    .p_4()
                    .key_context("SyntheticTrap")
                    .on_action(|_: &SwallowTab, _, _| {})
                    .child(button("trap", "Edit", cx).track_focus(&this.focus[0]))
                    .into_any_element()
            })
        })
    });
    view.update_in(visual, |p, w, c| {
        c.bind_keys([
            KeyBinding::new("tab", SwallowTab, Some("SyntheticTrap")),
            KeyBinding::new("shift-tab", SwallowTab, Some("SyntheticTrap")),
        ]);
        p.focus[0].focus(w, c);
    });
    draw(visual);
    assert_tab_stops(visual, "Single trapped Edit", &["Edit"]);
}

/// Two scroll areas; the second one's only control is not a Tab stop.
fn half_reachable(cx: &mut TestAppContext) -> &mut VisualTestContext {
    let area = |id, body: Button| scroll_y(id).h(px(80.)).child(body);
    let (_, visual) = root_window(cx, 480., 320., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 0, move |_, _, cx| {
                div()
                    .child(area("probe-reached", button("reached", "Reached", cx)))
                    .child(area(
                        "probe",
                        button("missed", "Missed", cx).tab_stop(false),
                    ))
                    .into_any_element()
            })
        })
    });
    visual
}

/// One walk for several areas still needs a stop in each of them, also when
/// the missed one's name starts the name of one it reached.
#[gpui::test]
#[should_panic(expected = r#"never focused anything inside scroll area ["probe"]"#)]
fn harness_fails_a_shared_walk_that_misses_one_area(cx: &mut TestAppContext) {
    let visual = half_reachable(cx);
    assert_tab_regions(
        visual,
        "Two areas",
        &["probe-reached", "probe"],
        &["Reached"],
    );
}

#[gpui::test]
#[should_panic(expected = r#"never reached "Missed""#)]
fn harness_fails_a_control_tab_cannot_reach(cx: &mut TestAppContext) {
    let visual = half_reachable(cx);
    assert_tab_region(visual, "Two areas", "probe-reached", &["Reached", "Missed"]);
}

#[gpui::test]
#[should_panic(expected = "without a visible focus indicator")]
fn harness_rejects_an_ordinary_border_as_focus_paint(cx: &mut TestAppContext) {
    use gpui::{InteractiveElement as _, Role, StatefulInteractiveElement as _};
    let (_, visual) = root_window(cx, 480., 320., |_, cx| {
        cx.new(|cx| {
            Probe::new(cx, 1, |p, _, cx| {
                div()
                    .p_4()
                    .child(focus_target(
                        div()
                            .id("unpainted")
                            .role(Role::Button)
                            .aria_label("Edit")
                            .track_focus(&p.focus[0].clone().tab_stop(true))
                            .border_1()
                            .border_color(cx.theme().border)
                            .w(px(100.))
                            .h(px(32.))
                            .child("Edit"),
                    ))
                    .into_any_element()
            })
        })
    });
    assert_tab_stops(
        visual,
        "Unpainted button",
        &["Edit", super::focus_harness::OUTSIDE],
    );
}
