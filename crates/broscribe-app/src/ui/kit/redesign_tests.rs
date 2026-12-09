use gpui::{
    Context, FocusHandle, IntoElement, KeyDownEvent, KeyUpEvent, Keystroke, ParentElement, Render,
    Role, Styled, TestAppContext, VisualTestContext, Window, div, px, size,
};

use super::*;

const VOICE: AvatarIdentity<'static> = AvatarIdentity::Voice { number: 17 };
const PERSON: AvatarIdentity<'static> = AvatarIdentity::Person {
    name: "Mira Vale",
    hue: 4,
};
const ROW_TITLE: &str = "Afternoon workshop planning and a review of the supplies";
const ROW_FACTS: &[&str] = &["Friday afternoon", "38 minutes", "Imported recording"];
const LONG_NAME: AvatarIdentity<'static> = AvatarIdentity::Suggested {
    name: "Mira Vale of the Archive and Community Garden",
};

struct Probe {
    expanded: bool,
    activations: usize,
    removed: bool,
    chip_focus: FocusHandle,
    row_focus: FocusHandle,
    section_focus: FocusHandle,
    fallback: FocusHandle,
    popover: KitPopover,
    long_picker: bool,
}

impl Probe {
    fn new(cx: &mut Context<Self>) -> Self {
        let chip_focus = cx.focus_handle();
        Self {
            expanded: false,
            activations: 0,
            removed: false,
            long_picker: false,
            popover: KitPopover::new(chip_focus.clone(), cx),
            chip_focus,
            row_focus: cx.focus_handle(),
            section_focus: cx.focus_handle(),
            fallback: cx.focus_handle(),
        }
    }
}

impl Render for Probe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_rem_size(px(32.));
        super::scroll_y("probe-page")
            .size_full()
            .flex()
            .flex_col()
            .gap(SPACE_2)
            .px(SPACE_2)
            .child(person_avatar("avatar", PERSON, AvatarSize::Md, cx))
            .child(
                person_chip("pending-person", LONG_NAME, cx).debug_selector(|| "long-chip".into()),
            )
            .when(!self.removed, |root| {
                let chip = person_chip_trigger(
                    "voice",
                    VOICE,
                    &self.chip_focus,
                    self.popover.is_open(cx),
                    cx,
                    |this, window, cx| {
                        this.popover.toggle(window, cx);
                        cx.notify();
                    },
                );
                root.child(self.popover.render(
                    "voice-popup",
                    chip,
                    "Name Voice 17",
                    || {
                        if self.long_picker {
                            return stack()
                                .items_stretch()
                                .gap(SPACE_2)
                                .children((0usize..12).map(|i| {
                                    focus_target(design_button(
                                        ("pick-example", i),
                                        format!("Pick example {i}"),
                                        ActionStyle::default(),
                                        cx,
                                        |_, _, _| {},
                                    ))
                                }))
                                .into_any_element();
                        }
                        design_button(
                            "name-voice",
                            "Assign name",
                            ActionStyle::default(),
                            cx,
                            |this, window, cx| {
                                this.removed = true;
                                this.popover.dismiss_to(&this.fallback, window, cx);
                                cx.notify();
                            },
                        )
                        .into_any_element()
                    },
                    window,
                    cx,
                ))
            })
            .child(flag(
                "flag",
                FlagKind::Attention,
                "Two voices need names",
                cx,
            ))
            .child(notice_line(
                "notice",
                StatusKind::Failed,
                "Couldn’t transcribe.",
                "The recording is safe.",
                None,
                cx,
            ))
            .child(collapsible_section(
                section_disclosure(
                    "disclosure",
                    "Too short to tell",
                    Some(2),
                    self.expanded,
                    cx,
                    |this, _, cx| {
                        this.expanded = !this.expanded;
                        cx.notify();
                    },
                )
                .track_focus(&self.section_focus),
                [],
                self.expanded.then(|| {
                    crate::ui::text_line("disclosed", Role::Label, "Two recordings")
                        .into_any_element()
                }),
            ))
            .child(
                div()
                    .id("list")
                    .role(Role::ListBox)
                    .aria_label("Meetings")
                    .child(
                        div()
                            .debug_selector(|| "meeting-row".into())
                            .child(focus_ring(
                                &self.row_focus,
                                meeting_row(
                                    "meeting",
                                    MeetingRow {
                                        title: ROW_TITLE,
                                        facts: ROW_FACTS,
                                        flag: Some((FlagKind::Pending, "Saving")),
                                        people: &[PERSON, VOICE],
                                        selected: self.activations > 0,
                                        list_focused: false,
                                    },
                                    &self.row_focus,
                                    cx,
                                    |this, _, cx| {
                                        this.activations += 1;
                                        cx.notify();
                                    },
                                ),
                            )),
                    ),
            )
            .child(
                design_button(
                    "fallback",
                    "Next voice",
                    ActionStyle::default(),
                    cx,
                    |_, _, _| {},
                )
                .track_focus(&self.fallback),
            )
    }
}

fn state(window: &Window, id: &str, property: &str) -> serde_json::Value {
    let json: serde_json::Value =
        serde_json::from_str(&window.debug_a11y_tree_json().unwrap()).unwrap();
    let debug_id = format!("Name(\"{id}\")");
    let node = json["nodes"]
        .as_object()
        .unwrap()
        .values()
        .find(|node| node["element_id"] == debug_id)
        .unwrap_or_else(|| panic!("No node for {id}"));
    node["aria"][property].clone()
}

fn press(visual: &mut VisualTestContext, key: &'static str) {
    let keystroke = Keystroke::parse(key).unwrap();
    visual.simulate_event(KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    });
    visual.simulate_event(KeyUpEvent { keystroke });
}

#[gpui::test]
fn badges_and_status_surfaces_only_lay_out_their_present_children(cx: &mut TestAppContext) {
    struct StatusProbe;
    impl Render for StatusProbe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            window.set_rem_size(px(32.));
            let action = || div().child("Open").into_any_element();
            div()
                .flex()
                .flex_col()
                .child(
                    badge(BadgeTone::Suggested, "Suggested", cx).on_children_prepainted(
                        |bounds, _, _| {
                            assert_eq!(bounds.len(), 2, "outline and text");
                            assert!(bounds[0].size.height >= px(32.));
                        },
                    ),
                )
                .child(
                    app_banner("app", StatusKind::Info, "Calendar", "Ready", [], cx)
                        .on_children_prepainted(|bounds, _, _| assert_eq!(bounds.len(), 1)),
                )
                .child(
                    app_banner(
                        "app-action",
                        StatusKind::Failed,
                        "Calendar",
                        "Unavailable",
                        [action()],
                        cx,
                    )
                    .on_children_prepainted(|bounds, _, _| assert_eq!(bounds.len(), 2)),
                )
                .child(
                    banner("local", StatusKind::Info, Role::Note, "Local tip", cx).child(action()),
                )
                .child(
                    visor_status("visor", Face::Ready, None, None, [], cx)
                        .on_children_prepainted(|bounds, _, _| assert_eq!(bounds.len(), 1)),
                )
                .child(
                    visor_status("visor-action", Face::CantRecord, None, None, [action()], cx)
                        .on_children_prepainted(|bounds, _, _| assert_eq!(bounds.len(), 2)),
                )
        }
    }

    cx.update(crate::ui::theme::init);
    let (_, visual) = cx.add_window_view(|_, _| StatusProbe);
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(tree.read(tree.find("app")), ("Status", "Calendar Ready"));
        assert_eq!(
            tree.read(tree.find("app-action")),
            ("Alert", "Calendar Unavailable")
        );
        assert_eq!(tree.read(tree.find("local")), ("Note", "Local tip"));
        assert_eq!(tree.read(tree.find("visor")), ("Status", "Ready to record"));
        assert_eq!(
            tree.read(tree.find("visor-action")),
            ("Alert", "Can’t record")
        );
    });
}

#[gpui::test]
fn named_parts_and_disclosure_are_accessible(cx: &mut TestAppContext) {
    cx.update(crate::ui::theme::init);
    let (view, visual) = cx.add_window_view(|_, cx| Probe::new(cx));
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        for (id, role, label) in [
            ("avatar", "Image", "Mira Vale"),
            ("voice", "Button", "Voice 17"),
            (
                "pending-person",
                "Label",
                "Suggested person, Mira Vale of the Archive and Community Garden",
            ),
            ("flag", "Label", "Two voices need names"),
            (
                "notice",
                "Alert",
                "Couldn’t transcribe. The recording is safe.",
            ),
            ("disclosure", "Button", "Too short to tell (2)"),
            ("meeting", "ListBoxOption", ROW_TITLE),
        ] {
            let node = &tree.nodes[tree.find(id)];
            assert_eq!((node.role.as_str(), node.name.as_str()), (role, label));
        }
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|node| node.name == "Voice 17")
                .count(),
            1
        );
        assert_eq!(state(window, "disclosure", "expanded"), false);
        assert!(tree.all("disclosed").is_empty());
    });
    visual.update(|window, cx| view.read(cx).section_focus.clone().focus(window, cx));
    dialog_gate::draw(visual);
    press(visual, "enter");
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(state(window, "disclosure", "expanded"), true);
        assert_eq!(tree.nodes[tree.find("disclosed")].name, "Two recordings");
    });
    press(visual, "space");
    visual.update(|window, cx| {
        crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(state(window, "disclosure", "expanded"), false);
    });
}

#[gpui::test]
fn meeting_and_chip_fit_at_largest_and_meeting_activates_from_keyboard(cx: &mut TestAppContext) {
    cx.update(crate::ui::theme::init);
    let (view, visual) = cx.add_window_view(|_, cx| Probe::new(cx));
    visual.simulate_resize(size(px(380.), px(980.)));
    dialog_gate::draw(visual);
    let chip = visual.debug_bounds("long-chip").unwrap();
    let chip_name = visual.debug_bounds("static-person-chip-name").unwrap();
    assert!(chip.right() <= px(380.) && chip_name.right() <= chip.right());
    assert!(chip_name.size.height > px(32.), "the chip's name wraps");
    let row = visual.debug_bounds("meeting-row").unwrap();
    let title = visual.debug_bounds("meeting-row-title").unwrap();
    let facts = visual.debug_bounds("meeting-row-facts").unwrap();
    let side = visual.debug_bounds("meeting-row-side").unwrap();
    for bounds in [title, facts, side] {
        assert!(
            bounds.right() <= row.right() && bounds.bottom() <= row.bottom(),
            "row content extends past the row bounds"
        );
    }
    assert!(facts.top() >= title.bottom() && side.top() >= facts.bottom());
    visual.update(|window, cx| view.read(cx).row_focus.clone().focus(window, cx));
    dialog_gate::draw(visual);
    press(visual, "enter");
    visual.update(|window, cx| {
        assert_eq!(view.read(cx).activations, 1);
        crate::ui::a11y_tree::draw_and_read(window, cx);
        assert_eq!(state(window, "meeting", "selected"), true);
    });
}

#[gpui::test]
fn integ15_nested_picker_tab_reveals_choices(cx: &mut TestAppContext) {
    let (view, visual) = super::root_window(cx, 600., 480., |_, cx| {
        gpui::AppContext::new(cx, Probe::new)
    });
    view.update_in(visual, |view, window, cx| {
        view.long_picker = true;
        view.popover.toggle(window, cx);
        cx.notify();
    });
    dialog_gate::draw(visual);
    let required = (0..12)
        .map(|i| format!("Pick example {i}"))
        .collect::<Vec<_>>();
    let required = required.iter().map(String::as_str).collect::<Vec<_>>();
    super::assert_tab_region(visual, "Nested picker", "voice-popup-panel", &required);
}

#[gpui::test]
fn popover_reflows_to_sheet_and_restores_opener_or_fallback(cx: &mut TestAppContext) {
    cx.update(crate::ui::theme::init);
    let clock = cx.background_executor.clone();
    let (view, visual) = cx.add_window_view(|_, cx| Probe::new(cx));
    visual.simulate_resize(size(px(600.), px(900.)));
    dialog_gate::draw(visual);
    visual.update(|window, cx| view.read(cx).chip_focus.clone().focus(window, cx));
    dialog_gate::draw(visual);
    press(visual, "enter");
    visual.update(|window, cx| {
        let tree = crate::ui::a11y_tree::draw_and_read(window, cx);
        assert!(
            tree.nodes
                .iter()
                .any(|node| node.role == "Dialog" && node.name == "Name Voice 17")
        );
        assert_eq!(state(window, "voice", "expanded"), true);
    });
    let sheet = visual.debug_bounds("kit-popover-panel").unwrap();
    assert_eq!(sheet.bottom(), px(892.));
    press(visual, "escape");
    visual.update(|window, cx| {
        let probe = view.read(cx);
        assert!(!probe.popover.is_open(cx));
        assert!(probe.chip_focus.is_focused(window));
    });
    dialog_gate::draw(visual);
    press(visual, "space");
    dialog_gate::draw(visual);
    visual.update(|window, cx| window.focus_next(cx));
    dialog_gate::draw(visual);
    press(visual, "enter");
    dialog_gate::draw(visual);
    visual.update(|window, cx| {
        window.simulate_next_frame(cx);
    });
    visual.run_until_parked();
    clock.advance_clock(std::time::Duration::from_millis(10));
    visual.run_until_parked();
    visual.update(|window, cx| {
        let probe = view.read(cx);
        assert!(probe.removed);
        assert!(probe.fallback.is_focused(window));
    });
}
