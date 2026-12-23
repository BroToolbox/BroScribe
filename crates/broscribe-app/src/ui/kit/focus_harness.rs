//! The Tab-through harness: real Tab and Shift+Tab keystrokes through the
//! app's key bindings, with every stop's role, bounds and focus ring checked
//! against every scroll area around it.

use std::collections::BTreeSet;

use broscribe_core::config::ReadingSize;
use gpui::component::ActiveTheme as _;
use gpui::{Bounds, FocusHandle, Pixels, VisualTestContext, Window, point, px, size};

use super::focus_scroll::{RING_OUTSET, trace};

/// Roles that must show whole, focus ring included, whenever they hold focus.
const CONTROLS: &[&str] = &[
    "Button",
    "CheckBox",
    "ComboBox",
    "DisclosureTriangle",
    // A title that acts once focused: the meeting's renames on Enter or F2.
    "Heading",
    "Link",
    "ListBoxOption",
    "ListItem",
    "MenuItem",
    "MenuItemCheckBox",
    "MenuItemRadio",
    "MultilineTextInput",
    "PasswordInput",
    "RadioButton",
    "Row",
    "SearchInput",
    "Slider",
    "SpinButton",
    "Switch",
    "Tab",
    "TextInput",
    // The date field's time of day (its segments edit by arrow and digit).
    "TimeInput",
    "TreeItem",
];

/// Roles of containers that take focus themselves (a list that moves a
/// selection with the arrow keys, a navigation landmark, a dialog with no
/// Tab stop). They must show whole when they fit, and otherwise overlap the
/// visible area.
const CONTAINERS: &[&str] = &[
    "Dialog",
    "Grid",
    "Group",
    "List",
    "ListBox",
    "Main",
    "Navigation",
    "Pane",
    "RadioGroup",
    "Region",
    "TabList",
    "Toolbar",
    "Tree",
];

/// Containers that move a selection with the arrow keys: they may show
/// their focus on the active item (its outline) instead of a ring around
/// themselves.
const ACTIVE_ITEM: &[&str] = &["Grid", "List", "ListBox", "RadioGroup", "TabList", "Tree"];

/// Controls that move among their own parts on Tab before letting it go,
/// as a time field moves from its hour to its minute.
const SEGMENTED: &[&str] = &["TimeInput"];

/// Roles the harness deliberately does not check, each with its reason.
const SKIPPED: &[(&str, &str)] = &[
    // The window's own root holds focus only between surfaces, never as a
    // Tab stop a person lands on.
    ("Window", "the window root"),
];

/// Open `build`'s view under gpui-component's Root, as every app window is,
/// so the Tab bindings, dialog layers and focus traps apply. The window is
/// active, as the window a person types in is: GPUI tells focus listeners
/// about focus changes in the active window only.
pub(crate) fn root_window<V: gpui::Render>(
    cx: &mut gpui::TestAppContext,
    width: f32,
    height: f32,
    build: impl FnOnce(&mut Window, &mut gpui::Context<gpui::component::Root>) -> gpui::Entity<V>,
) -> (gpui::Entity<V>, &mut VisualTestContext) {
    if !cx.update(|cx| cx.has_global::<super::TextKeysBound>()) {
        cx.update(crate::ui::theme::init);
    }
    let mut built = None;
    let (_, visual) = cx.add_window_view(|window, cx| {
        let view = build(window, cx);
        built = Some(view.clone());
        let host =
            gpui::AppContext::new(cx, |cx| Host(view.into(), cx.focus_handle().tab_stop(true)));
        gpui::component::Root::new(host, window, cx)
    });
    visual.simulate_resize(size(px(width), px(height)));
    visual.update(|window, _| window.activate_window());
    settle(visual);
    (built.expect("the window was built"), visual)
}

/// Resize a test window to `width` × `height` logical pixels.
pub(crate) fn resize(visual: &mut VisualTestContext, width: f32, height: f32) {
    visual.simulate_resize(size(px(width), px(height)));
}

/// The pane a view fills in the app: the whole window, laid out as a column,
/// as the main window's content area and the auxiliary windows are. And,
/// as in the app, the view never has the window to itself: one control
/// outside it (the app's toolbar, a window's other pane) is a Tab stop, so
/// every cycle leaves the view and comes back into it from outside. Out of
/// the view's layout, in the window's bottom-right corner.
struct Host(gpui::AnyView, FocusHandle);

/// The accessible name of the control outside the view.
pub(crate) const OUTSIDE: &str = "Outside the view";

impl gpui::Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        use gpui::{
            InteractiveElement as _, ParentElement as _, StatefulInteractiveElement as _,
            Styled as _,
        };
        gpui::div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .child(self.0.clone())
            .child(
                gpui::div()
                    .id("harness-outside")
                    .role(gpui::Role::Button)
                    .aria_label(OUTSIDE)
                    .track_focus(&self.1)
                    .absolute()
                    .right_0()
                    .bottom_0()
                    .size(px(4.)),
            )
    }
}

/// Apply a reading size the way Settings does, and prove it took effect: the
/// theme's font size and the window's rem both change.
pub(crate) fn use_text_size(visual: &mut VisualTestContext, size: ReadingSize) {
    let expected = match size {
        ReadingSize::Standard => px(16.),
        ReadingSize::Largest => px(32.),
        other => panic!("Tab-through tests use Standard and Largest, not {other:?}"),
    };
    visual.update(|window, cx| {
        crate::ui::apply_reading_size(size, cx);
        window.set_rem_size(cx.theme().font_size);
        window.refresh();
    });
    settle(visual);
    visual.update(|window, cx| {
        assert_eq!(cx.theme().font_size, expected, "{size:?} font size");
        assert_eq!(window.rem_size(), expected, "{size:?} rem");
    });
}

/// Draw until scroll reveals have landed; the trace then holds the last frame.
fn settle(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    // A reveal lands a frame after focus moves, and an outer area's reveal
    // a frame after the inner one's.
    for _ in 0..2 {
        // A display frame: draw, then run what views queued for the next
        // frame (moving focus to a pane that just appeared, for instance).
        visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx);
        });
        visual.run_until_parked();
    }
    trace::clear();
    visual.update(|window, cx| window.draw(cx).clear(cx));
}

/// Settle after a single Tab/Shift+Tab or wheel step. Callers clear `trace`
/// before the input so GPUI's `flush_effects` frame is captured directly.
/// When no `on_next_frame` callbacks ran and that input produced a single
/// clean traced frame (`has_frame() && !has_pending() && !needs_redraw()`),
/// the fast path returns immediately and reuses the `flush_effects` frame as
/// the final traced frame without an extra `draw()` + `simulate_next_frame()`
/// pass; otherwise we draw up to 3 clean frames until callbacks, pending
/// reveals, and multi-frame redraws have all drained.
fn settle_after_step(visual: &mut VisualTestContext) {
    visual.run_until_parked();
    let ran = visual.update(|window, cx| window.simulate_next_frame(cx));
    if ran > 0 {
        visual.run_until_parked();
    }
    if ran == 0 && trace::has_frame() && !trace::has_pending() && !trace::needs_redraw() {
        return;
    }
    for _ in 0..3 {
        trace::clear();
        let ran = visual.update(|window, cx| {
            window.draw(cx).clear(cx);
            window.simulate_next_frame(cx)
        });
        visual.run_until_parked();
        if ran == 0 && !trace::has_pending() && !trace::needs_redraw() {
            break;
        }
    }
}

/// Walk one complete Tab cycle forward and one backward with real
/// keystrokes. Every stop must have an accessibility role in [`CONTROLS`] or
/// [`CONTAINERS`] (or a reason in [`SKIPPED`]), be a reveal target when it is
/// inside a scroll area, and show its focus ring unclipped inside the window
/// and every scroll area around it. The cycle must pass through the kit
/// scroll area `scope` and visit every `required` label (prefix match).
pub(crate) fn assert_tab_region(
    visual: &mut VisualTestContext,
    context: &str,
    scope: &str,
    required: &[&str],
) {
    assert_tab_regions(visual, context, &[scope], required);
}

/// [`assert_tab_region`] for several scroll areas of one unchanged window:
/// one walk, which must pass through every one of `scopes` both ways.
pub(crate) fn assert_tab_regions(
    visual: &mut VisualTestContext,
    context: &str,
    scopes: &[&str],
    required: &[&str],
) {
    walk_tab_cycle(visual, context, scopes, required, &mut |_| {});
}

/// [`assert_tab_region`], with `before` run before each direction's cycle:
/// a probe that scrolls a list with the wheel, for instance, so each
/// direction has to enter the list from a place the person left it.
pub(crate) fn assert_tab_region_after(
    visual: &mut VisualTestContext,
    context: &str,
    scope: &str,
    required: &[&str],
    mut before: impl FnMut(&mut VisualTestContext),
) {
    walk_tab_cycle(visual, context, &[scope], required, &mut before);
}

/// [`assert_tab_region`] for a surface whose controls all sit outside any
/// scroll area, such as a dialog's fixed footer under a text-only body: every
/// stop is checked the same way and every `required` label must be reached,
/// but no stop has to be inside a scroll area.
pub(crate) fn assert_tab_stops(visual: &mut VisualTestContext, context: &str, required: &[&str]) {
    walk_tab_cycle(visual, context, &[], required, &mut |_| {});
}

/// Scroll a GPUI list with the mouse wheel, as a person does, about a
/// viewport at a time, until it stops at its end (`toward_end`) or its start.
/// A list measures rows as they come into view, so one large wheel event
/// would stop at the rows measured so far.
pub(crate) fn wheel_to_edge(
    visual: &mut VisualTestContext,
    list: &gpui::ListState,
    toward_end: bool,
) {
    let at_edge = || {
        if toward_end {
            list.item_is_below_viewport(list.item_count().saturating_sub(1)) == Some(false)
        } else {
            list.logical_scroll_top() == gpui::ListOffset::default()
        }
    };
    for _ in 0..400 {
        if at_edge() {
            return;
        }
        let before = list.logical_scroll_top();
        let viewport = list.viewport_bounds();
        let window =
            visual.update(|window, _| Bounds::new(point(px(0.), px(0.)), window.viewport_size()));
        // Near the list's leading edge, beside the controls a row's
        // popover is anchored to.
        let visible = viewport.intersect(&window);
        let position = point(visible.left() + px(4.), visible.center().y);
        let step = viewport.size.height * 0.9;
        visual.simulate_mouse_move(position, None, gpui::Modifiers::none());
        trace::clear();
        visual.simulate_event(gpui::ScrollEvent {
            position,
            delta: gpui::ScrollDelta::Pixels(point(px(0.), if toward_end { -step } else { step })),
            ..Default::default()
        });
        settle_after_step(visual);
        assert!(
            list.logical_scroll_top() != before,
            "the wheel at {position:?} did not move the list from {before:?}, short of its {}",
            if toward_end { "end" } else { "start" }
        );
    }
    panic!("the wheel never brought the list to its edge");
}

fn walk_tab_cycle(
    visual: &mut VisualTestContext,
    context: &str,
    scopes: &[&str],
    required: &[&str],
    before: &mut dyn FnMut(&mut VisualTestContext),
) {
    visual.update(|window, cx| {
        assert!(
            cx.has_global::<super::TextKeysBound>(),
            "{context}: initialise the app with ui::theme::init so its key bindings apply"
        );
        assert!(
            window.root::<gpui::component::Root>().flatten().is_some(),
            "{context}: mount the view in gpui::component::Root, as the app does, so its \
             Tab bindings and focus traps apply"
        );
        window.activate_a11y_for_tests();
        // Key events go to the focused element's dispatch path. A window
        // with nothing focused yet has no path to the root's Tab binding;
        // every app window focuses something when it opens.
        if window.focused(cx).is_none() {
            window.focus_next(cx);
        }
    });
    settle(visual);
    let rem = visual.update(|window, _| window.rem_size());
    let context = format!("{context} (rem {rem:?})");
    for reverse in [false, true] {
        before(visual);
        settle(visual);
        let key = if reverse { "shift-tab" } else { "tab" };
        let (has_outside, trap) = visual.update(|window, cx| {
            let has_outside = window
                .debug_a11y_tree_json()
                .is_some_and(|tree| tree.contains("harness-outside"));
            (has_outside, gpui::base::active_focus_trap(window, cx))
        });
        let mut handles: Vec<FocusHandle> = Vec::new();
        let mut labels = BTreeSet::new();
        // Each stop by its node and name: two stops can share a name (two
        // rows' "Edit"), and a redrawn list item can get a new handle.
        let mut stops = BTreeSet::new();
        let mut unreached = scopes.to_vec();
        let mut last_nodes = None;
        let mut step = |visual: &mut VisualTestContext| {
            trace::clear();
            visual.simulate_keystrokes(key);
            settle_after_step(visual);
            let focus = visual
                .update(|window, cx| {
                    if let Some(trap) = &trap {
                        assert!(
                            trap.contains_focused(window, cx),
                            "{context}: {key} left the active modal focus trap"
                        );
                    }
                    window.focused(cx)
                })
                .unwrap_or_else(|| panic!("{context}: {key} left nothing focused"));
            let (label, areas, node, role) = visual.update(|window, cx| {
                check_stop(window, cx.theme().ring, &context, key, &mut last_nodes)
            });
            (focus, label, areas, node, role)
        };
        // The first lap: until a stop comes round again. A control that
        // moves among its own parts on Tab ([`SEGMENTED`]: a time field's
        // hour, then its minute) keeps focus for a press; it is one stop.
        // One that never lets Tab go still fails: the cycle never closes.
        let mut presses = 0usize;
        let mut previous: Option<FocusHandle> = None;
        let lap_start = loop {
            let (focus, label, areas, node, role) = step(visual);
            presses += 1;
            assert!(presses < 400, "{context}: the {key} cycle did not close");
            if previous.as_ref() == Some(&focus) && SEGMENTED.contains(&role.as_str()) {
                continue;
            }
            previous = Some(focus.clone());
            if handles.contains(&focus) {
                break (node, label);
            }
            handles.push(focus);
            for area in &areas {
                // Its closest scope only: `page-filters` is no stop in `page`.
                let reached = scopes
                    .iter()
                    .filter(|scope| is_region(area, scope))
                    .max_by_key(|scope| scope.len());
                unreached.retain(|scope| Some(scope) != reached);
            }
            labels.insert(label.clone());
            stops.insert((node, label));
        };
        if trap.is_none() && has_outside {
            assert!(
                labels.contains(OUTSIDE),
                "{context}: {key} never reached the outside stop: {labels:?}"
            );
        }
        if trap.is_none() {
            assert!(
                stops.len() > 1,
                "{context}: the {key} cycle stayed at one stop: {labels:?}"
            );
        }
        // The second lap, as many presses as the first: every stop comes
        // round again. A list the toolkit re-entered at the first stop in
        // view (where the first lap left it) skipped the stops above for
        // good. Compared stop by stop, by node (a redrawn list item can get
        // a new handle, and the same node) and not by name alone: a second
        // "Edit" that dropped out was hidden by the first (round 15,
        // council: Astra B, R15B-3).
        let mut again = BTreeSet::from([lap_start]);
        for _ in 2..presses {
            let (_, label, _, node, _) = step(visual);
            again.insert((node, label));
        }
        let missed: Vec<_> = stops
            .difference(&again)
            .map(|(node, label)| format!("{label:?} (node {node})"))
            .collect();
        assert!(
            missed.is_empty(),
            "{context}: the second {key} lap never came back to {missed:?}"
        );
        assert!(
            unreached.is_empty(),
            "{context}: {key} never focused anything inside scroll area {unreached:?}; stops: {labels:?}"
        );
        for label in required {
            assert!(
                labels.iter().any(|name| name.starts_with(label)),
                "{context}: {key} never reached {label:?}: {labels:?}"
            );
        }
    }
}

/// Whether a traced scroll area is the region `scope` names: the area
/// itself, or an item of the list it names (`scope-<n>`), or a dynamic ID
/// that starts with it (`recording-panel-page-<session>-<paused>`).
fn is_region(name: &str, scope: &str) -> bool {
    name == scope
        || name
            .strip_prefix(scope)
            .is_some_and(|rest| rest.starts_with('-'))
}

/// Press Tab until the control named `label` (prefix) holds focus, as a
/// person would reach it, and return whether it did.
pub(crate) fn tab_to(visual: &mut VisualTestContext, label: &str) -> bool {
    visual.update(|window, cx| {
        window.activate_a11y_for_tests();
        if window.focused(cx).is_none() {
            window.focus_next(cx);
        }
    });
    for _ in 0..400 {
        trace::clear();
        visual.simulate_keystrokes("tab");
        settle_after_step(visual);
        let focused = visual.update(|window, _| {
            let tree: serde_json::Value =
                serde_json::from_str(&window.debug_a11y_tree_json().unwrap_or_default())
                    .unwrap_or_default();
            tree["gpui_focus"]
                .as_str()
                .and_then(|node| tree["nodes"][node]["aria"]["label"].as_str())
                .unwrap_or_default()
                .to_owned()
        });
        if focused.starts_with(label) {
            return true;
        }
    }
    false
}

/// [`assert_tab_region`] at Standard and at Largest, proving each size took.
pub(crate) fn assert_tab_region_at_both_sizes(
    visual: &mut VisualTestContext,
    context: &str,
    scope: &str,
    required: &[&str],
) {
    for size in [ReadingSize::Standard, ReadingSize::Largest] {
        use_text_size(visual, size);
        assert_tab_region(visual, &format!("{context} at {size:?}"), scope, required);
    }
}

/// Focus something if nothing is, with the accessibility tree on.
fn prepare(visual: &mut VisualTestContext) {
    visual.update(|window, cx| {
        window.activate_a11y_for_tests();
        if window.focused(cx).is_none() {
            window.focus_next(cx);
        }
    });
    settle(visual);
}

/// The focused element's role and accessible name.
pub(crate) fn focused_node(window: &mut Window) -> (String, String) {
    let tree: serde_json::Value =
        serde_json::from_str(&window.debug_a11y_tree_json().unwrap_or_default())
            .unwrap_or_default();
    let node = tree["gpui_focus"]
        .as_str()
        .map(|focused| tree["nodes"][focused].clone())
        .unwrap_or_default();
    (
        node["aria"]["role"].as_str().unwrap_or_default().to_owned(),
        node["aria"]["label"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    )
}

/// Walk one Tab cycle with `key`; return how many stops were inside the
/// scroll area `scope` (its own stop included) and the last of them.
fn stops_inside(
    visual: &mut VisualTestContext,
    context: &str,
    key: &str,
    scope: &str,
    mut each: impl FnMut(&mut Window, &[trace::Visit]),
) -> usize {
    let mut handles: Vec<FocusHandle> = Vec::new();
    let mut inside = 0;
    loop {
        trace::clear();
        visual.simulate_keystrokes(key);
        settle_after_step(visual);
        let Some(focus) = visual.update(|window, cx| window.focused(cx)) else {
            break;
        };
        if handles.contains(&focus) {
            break;
        }
        handles.push(focus);
        assert!(
            handles.len() < 400,
            "{context}: the {key} cycle did not close"
        );
        let (visits, _, _) = trace::read();
        if visits.iter().any(|visit| is_region(&visit.name, scope)) {
            inside += 1;
            visual.update(|window, _| each(window, &visits));
        }
    }
    inside
}

/// For a kit scroll area that holds only text (`ScrollArea::text_region`,
/// `DialogBody::scroll_text_body`): while its text overflows, it is exactly
/// one Tab stop in each direction, itself, a region with the accessible
/// name `name`, its focus ring inside the window and every area around it,
/// and Down, Page Down, End, Up, Page Up and Home scroll it; while its text
/// fits, nothing in it or on it is a Tab stop. Returns whether it overflowed,
/// so a test can prove it covered the overflowing case.
pub(crate) fn assert_text_region(
    visual: &mut VisualTestContext,
    context: &str,
    scope: &str,
    name: &str,
) -> bool {
    prepare(visual);
    let position = trace::position(|drawn| is_region(drawn, scope)).unwrap_or_else(|| {
        panic!(
            "{context}: text region {scope:?} is not drawn; drawn: {:?}",
            trace::rendered()
        )
    });
    let overflows = position.overflows;
    let ring_colour = visual.update(|_, cx| cx.theme().ring);
    for key in ["tab", "shift-tab"] {
        let inside = stops_inside(visual, context, key, scope, |window, visits| {
            let (role, label) = focused_node(window);
            assert!(
                overflows,
                "{context}, {key}: {role} {label:?} is a Tab stop inside text region \
                 {scope:?}, whose text fits"
            );
            assert_eq!(
                (role.as_str(), label.as_str()),
                ("Region", name),
                "{context}, {key}: the only stop in text region {scope:?} is the region"
            );
            // The region is its own reveal target, dilated by its ring: the
            // kit ring outside its edge, never a fill.
            let (_, target, _) = trace::read();
            let ring = target
                .unwrap_or_else(|| panic!("{context}: region {name:?} is not a reveal target"));
            assert_ring_not_fill(
                window,
                ring_colour,
                context,
                key,
                &format!("region {name:?}"),
                ring.dilate(-RING_OUTSET),
                true,
            );
            let mut visible = Bounds::new(point(px(0.), px(0.)), window.viewport_size());
            // The region's own viewport is the first visit; its ring is
            // drawn outside it, inside the areas around it.
            for visit in visits.iter().skip(1) {
                if visit.clips
                    && let Some(viewport) = visit.viewport()
                {
                    visible = visible.intersect(&viewport);
                }
            }
            assert!(
                fits(ring, visible) && inside(ring, visible)
                    || !fits(ring, visible) && ring.intersects(&visible),
                "{context}, {key}: region {name:?} shows its ring at {ring:?} outside {visible:?}"
            );
            // Nothing else around it (a card that clips) cuts the ring.
            if fits(ring, visible)
                && let Some((painted, shown)) = clip_of(window, ring.dilate(-RING_OUTSET))
            {
                assert!(
                    inside(painted, shown),
                    "{context}, {key}: the focus ring of region {name:?} paints at \
                     {painted:?} but only {shown:?} of it shows"
                );
            }
        });
        assert_eq!(
            inside,
            usize::from(overflows),
            "{context}: {key} stopped {inside} time(s) in text region {scope:?} \
             (overflows: {overflows})"
        );
    }
    if overflows {
        assert!(
            tab_to(visual, name),
            "{context}: Tab never reached region {name:?}"
        );
        let at = |visual: &mut VisualTestContext| {
            settle(visual);
            trace::position(|drawn| is_region(drawn, scope)).expect("the region is drawn")
        };
        visual.simulate_keystrokes("end");
        let end = at(visual);
        assert!(
            end.at_end,
            "{context}: End left {scope:?} at {}",
            end.detail
        );
        visual.simulate_keystrokes("home");
        let start = at(visual);
        assert!(
            start.at_start,
            "{context}: Home left {scope:?} at {}",
            start.detail
        );
        visual.simulate_keystrokes("down");
        let down = at(visual);
        assert!(
            down.offset < start.offset,
            "{context}: Down did not scroll {scope:?}"
        );
        visual.simulate_keystrokes("pagedown");
        let page = at(visual);
        assert!(
            page.offset < down.offset || page.at_end,
            "{context}: Page Down did not scroll {scope:?}"
        );
        visual.simulate_keystrokes("pageup");
        visual.simulate_keystrokes("up");
        assert!(
            at(visual).at_start,
            "{context}: Page Up and Up did not return"
        );
        visual.update(|window, _| {
            let (role, label) = focused_node(window);
            assert_eq!(
                (role.as_str(), label.as_str()),
                ("Region", name),
                "{context}: the region keeps focus while it scrolls"
            );
        });
    }
    overflows
}

/// For a list area that a focusable owner moves through with its keys (a
/// list box, the live transcript card, a picker's search field): nothing
/// inside the area is a Tab stop; Tab reaches the owner (accessible name
/// starting `owner`); and when the area overflows, the owner's `to_end`
/// keys bring its end into view and `to_start` its start.
pub(crate) fn assert_owned_region(
    visual: &mut VisualTestContext,
    context: &str,
    scope: &str,
    owner: &str,
    to_end: &[&str],
    to_start: &[&str],
) {
    prepare(visual);
    assert!(
        trace::position(|drawn| is_region(drawn, scope)).is_some(),
        "{context}: scroll area {scope:?} is not drawn; drawn: {:?}",
        trace::rendered()
    );
    for key in ["tab", "shift-tab"] {
        let inside = stops_inside(visual, context, key, scope, |_, _| {});
        assert_eq!(
            inside, 0,
            "{context}: {key} focused something inside {scope:?}, which its owner {owner:?} scrolls"
        );
    }
    assert!(
        tab_to(visual, owner),
        "{context}: Tab never reached {owner:?}, which scrolls {scope:?}"
    );
    let at = |visual: &mut VisualTestContext| {
        settle(visual);
        trace::position(|drawn| is_region(drawn, scope)).expect("the area is drawn")
    };
    if !at(visual).overflows {
        return;
    }
    for key in to_end {
        visual.simulate_keystrokes(key);
    }
    let end = at(visual);
    assert!(
        end.at_end,
        "{context}: {owner:?} {to_end:?} left {scope:?} at {}",
        end.detail
    );
    for key in to_start {
        visual.simulate_keystrokes(key);
    }
    let start = at(visual);
    assert!(
        start.at_start,
        "{context}: {owner:?} {to_start:?} left {scope:?} at {}",
        start.detail
    );
}

/// Roles a person picks from: each says what it is.
const CHOICES: &[&str] = &[
    "ListBoxOption",
    "MenuItem",
    "MenuItemCheckBox",
    "MenuItemRadio",
    "RadioButton",
    "Tab",
    "TreeItem",
];

/// Every dialog and every choice in the window has an accessible name,
/// wherever focus is: a modal read as "dialog" alone, or a dropdown's rows
/// read as "list item" five times, tell a screen reader nothing (round 15,
/// K6). A list row a person selects (it says whether it is selected) is a
/// choice; a row that only holds other controls is not.
pub(crate) fn assert_named_tree(tree: &serde_json::Value, context: &str) {
    for node in tree["nodes"]
        .as_object()
        .into_iter()
        .flat_map(|nodes| nodes.values())
    {
        let aria = &node["aria"];
        let role = aria["role"].as_str().unwrap_or_default();
        let selectable_row = role == "ListItem" && aria.get("selected").is_some();
        if role == "Menu" {
            assert_kit_menu(node, context);
        }
        if MENU_COMMANDS.contains(&role) {
            // Round 16: a command says where it stands in its menu (from 0;
            // the menu holds the count).
            assert!(
                aria["position_in_set"].is_u64(),
                "{context}: a {role} has no place in its menu ({} {}); build menus with \
                 kit::MenuItems",
                node["element_id"],
                node["source_location"]
            );
        }
        if !(matches!(role, "Dialog" | "AlertDialog" | "Menu")
            || CHOICES.contains(&role)
            || selectable_row)
        {
            continue;
        }
        // A value is what a control holds, never what it is (round 15,
        // council: Astra B, R15B-2).
        let name = aria["label"].as_str().unwrap_or_default();
        assert!(
            !name.trim().is_empty(),
            "{context}: a {role} has no accessible name ({} {})",
            node["element_id"],
            node["source_location"]
        );
    }
}

/// Roles of a menu's commands.
const MENU_COMMANDS: &[&str] = &["MenuItem", "MenuItemCheckBox", "MenuItemRadio"];

/// Round 16 (focus part 6): every open menu is a kit menu (named for its
/// trigger, holding its commands' count, its lines separators), never the
/// toolkit's or one put together from buttons.
fn assert_kit_menu(node: &serde_json::Value, context: &str) {
    let element = node["element_id"].as_str().unwrap_or_default();
    assert!(
        element.contains(super::menu::MENU_ID),
        "{context}: a menu built outside the kit ({element} {}); open it with \
         kit::OpensMenu, kit::OpensContextMenu or kit::RowPopup",
        node["source_location"]
    );
    assert!(
        node["aria"]["size_of_set"].is_u64(),
        "{context}: the menu {element} does not hold its commands' count"
    );
}

/// [`assert_named_tree`] on the window as drawn now: for a surface the Tab
/// walk does not open, such as a dropdown's list.
pub(crate) fn assert_named_choices(visual: &mut VisualTestContext, context: &str) {
    visual.update(|window, cx| {
        window.activate_a11y_for_tests();
        window.draw(cx).clear(cx);
        let tree: serde_json::Value = serde_json::from_str(
            &window
                .debug_a11y_tree_json()
                .expect("the frame built an accessibility tree"),
        )
        .unwrap();
        assert_named_tree(&tree, context);
    });
}

/// Detects `<binding missed>` in a snapshot's `Debug` output without
/// allocating a `String`.
fn has_missed_binding(snapshot: &impl std::fmt::Debug) -> bool {
    const NEEDLE: &[u8] = b"<binding missed>";
    struct Detector {
        matched: bool,
        tail: [u8; 16],
        len: usize,
    }
    impl std::fmt::Write for Detector {
        fn write_str(&mut self, s: &str) -> std::fmt::Result {
            if self.matched {
                return Ok(());
            }
            if s.contains("<binding missed>") {
                self.matched = true;
                return Ok(());
            }
            for &b in s.as_bytes() {
                if self.len < NEEDLE.len() {
                    self.tail[self.len] = b;
                    self.len += 1;
                } else {
                    self.tail.copy_within(1.., 0);
                    self.tail[NEEDLE.len() - 1] = b;
                }
                if self.len == NEEDLE.len() && self.tail == *NEEDLE {
                    self.matched = true;
                    return Ok(());
                }
            }
            Ok(())
        }
    }
    let mut detector = Detector {
        matched: false,
        tail: [0; 16],
        len: 0,
    };
    let _ = std::fmt::write(&mut detector, format_args!("{snapshot:?}"));
    detector.matched
}

/// Check the focused stop; return its accessible name, the scroll areas
/// around it, its node (which stop it is, when two share a name), and its
/// role.
fn check_stop(
    window: &mut Window,
    ring_colour: gpui::Hsla,
    context: &str,
    key: &str,
    last_nodes: &mut Option<(String, serde_json::Value)>,
) -> (String, Vec<String>, String, String) {
    let json = window
        .debug_a11y_tree_json()
        .expect("the harness activates the accessibility tree");
    // Most presses change only the focus, which the dump writes before its
    // nodes: parse and check the nodes again only when their text changed.
    let (head, text) = json
        .split_once("\n  \"nodes\": ")
        .expect("the tree dump has its nodes");
    if last_nodes.as_ref().is_none_or(|(last, _)| last != text) {
        let mut tree: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_named_tree(&tree, &format!("{context}, {key}"));
        *last_nodes = Some((text.to_owned(), tree["nodes"].take()));
    }
    let nodes = &last_nodes.as_ref().unwrap().1;
    let Some(node) = head
        .split_once("\n  \"gpui_focus\": \"")
        .and_then(|(_, rest)| rest.split('"').next())
        .map(|focused| &nodes[focused])
    else {
        panic!(
            "{context}, {key}: the focused element has no accessibility node \
             (give it a role and a name)"
        );
    };
    // The node's AccessKit ID, which its element keeps from frame to frame
    // (the dump's own keys do not).
    let focused = node["accesskit_id"].as_str().unwrap_or_default().to_owned();
    let role = node["aria"]["role"].as_str().unwrap_or_default().to_owned();
    // The stop's name, never its value: a field that holds text but has no
    // name is read as its text alone (round 15, council: Astra B, R15B-2).
    let label = node["aria"]["label"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let element = node["element_id"].as_str().unwrap_or_default();
    let stop = format!("{role} {label:?} ({element})");
    if SKIPPED.iter().any(|(skipped, _)| *skipped == role) || label == OUTSIDE {
        return (label, Vec::new(), focused, role);
    }
    assert!(
        !label.trim().is_empty(),
        "{context}, {key}: {stop} is a Tab stop with no accessible name"
    );
    let container = CONTAINERS.contains(&role.as_str());
    assert!(
        container || CONTROLS.contains(&role.as_str()),
        "{context}, {key}: {stop} has a role the Tab-through harness does not \
         know; add it to CONTROLS, CONTAINERS or SKIPPED with a reason"
    );

    let (visits, target, target_inside) = trace::read();
    let semantic = gpui::base::test_support::snapshots(window)
        .into_iter()
        .filter(|snapshot| {
            snapshot.label().unwrap_or_default() == label
                // A disabled control can advertise its Focus action without
                // publishing a binding in the snapshot; it is not the stop.
                && snapshot.disabled() != Some(true)
                && snapshot
                    .role()
                    .is_some_and(|known| format!("{known:?}") == role)
                // A node whose focus binding was not registered for tests
                // cannot say; its bounds come from its reveal target.
                && !has_missed_binding(snapshot)
                && snapshot.focused() == Some(true)
        })
        .map(|snapshot| snapshot.bounds())
        .min_by(|a, b| area(a).total_cmp(&area(b)));
    if !visits.is_empty() {
        assert!(
            target.is_some() && target_inside,
            "{context}, {key}: {stop} is inside scroll area {:?} but is not a \
             reveal target (use a kit control or kit::focus_target)",
            visits[0].name
        );
    }
    let page = container && visits.is_empty();
    let bounds = semantic
        .or_else(|| target.map(|target| target.dilate(-RING_OUTSET)))
        .or_else(|| {
            // A page-level container (a view's Main landmark) outside every
            // scroll area cannot be scrolled out of view.
            page.then(|| Bounds::new(point(px(0.), px(0.)), window.viewport_size()))
        })
        .unwrap_or_else(|| {
            panic!(
                "{context}, {key}: no bounds for {stop}: it is neither a reveal \
                 target nor a test-support node"
            )
        });

    // A container, region or heading that takes focus itself never shows it
    // as a fill in the focus colour: a fill is the selection treatment. One
    // with no active item of its own (a text region, a page, a title) shows
    // the kit ring around itself; a list or list box may show its focus on
    // its active row instead.
    if (container || role == "Heading") && (semantic.is_some() || target.is_some()) {
        let ring = !ACTIVE_ITEM.contains(&role.as_str()) && role != "Dialog";
        assert_ring_not_fill(window, ring_colour, context, key, &stop, bounds, ring);
    }

    if !container && role != "Heading" {
        let track_only = role == "Switch";
        let painted = paints_control_focus(window, bounds, ring_colour, track_only)
            || target.is_some_and(|target| {
                paints_control_focus(window, target.dilate(-RING_OUTSET), ring_colour, track_only)
            });
        assert!(
            painted,
            "{context}, {key}: {stop} at {bounds:?} holds keyboard focus without a visible focus indicator"
        );
    }

    let mut visible = Bounds::new(point(px(0.), px(0.)), window.viewport_size());
    let mut areas = Vec::new();
    for visit in &visits {
        if visit.clips
            && let Some(viewport) = visit.viewport()
        {
            visible = visible.intersect(&viewport);
        }
        areas.push(visit.name.clone());
    }
    let ring = bounds.dilate(RING_OUTSET);
    let must_fit = !container || fits(ring, visible);
    if must_fit {
        assert!(
            inside(ring, visible),
            "{context}, {key}: {stop} at {bounds:?} shows its focus ring at {ring:?} \
             outside the visible {visible:?} (scroll areas, innermost first: {areas:?})"
        );
        if let Some((painted, shown)) = clip_of(window, bounds) {
            assert!(
                inside(painted, shown),
                "{context}, {key}: the focus ring of {stop} paints at {painted:?} but only \
                 {shown:?} of it shows"
            );
        }
    } else {
        assert!(
            bounds.intersects(&visible),
            "{context}, {key}: {stop} at {bounds:?} is outside the visible {visible:?} \
             (scroll areas: {areas:?})"
        );
    }
    (label, areas, focused, role)
}

/// Nothing in the focus colour fills the focused container, region or
/// heading at `bounds` in the last frame (GPUI paints a box shadow under the
/// whole element, so a shadow "halo" on an element with no fill of its own
/// read as a selection); with `ring_required`, it shows the kit focus ring:
/// a border-only quad in the focus colour [`RING_OUTSET`] outside its edge.
fn assert_ring_not_fill(
    window: &Window,
    ring: gpui::Hsla,
    context: &str,
    key: &str,
    stop: &str,
    bounds: Bounds<Pixels>,
    ring_required: bool,
) {
    let scale = window.scale_factor();
    let quads = window.painted_quads();
    let unscaled = |b: Bounds<gpui::ScaledPixels>| {
        Bounds::new(
            point(px(b.origin.x.0 / scale), px(b.origin.y.0 / scale)),
            size(px(b.size.width.0 / scale), px(b.size.height.0 / scale)),
        )
    };
    let hue = |colour: gpui::Hsla| {
        (colour.h - ring.h).abs() < 1e-3
            && (colour.s - ring.s).abs() < 1e-3
            && (colour.l - ring.l).abs() < 1e-3
            && colour.a > 0.
    };
    // Around the element: centred on it, its size plus the ring at most.
    // (An accessibility node's bounds can include the element's margins.)
    let near = |a: Pixels, b: Pixels| (a - b).abs() <= px(1.5);
    let ringed = quads.iter().any(|quad| {
        let drawn = unscaled(quad.bounds);
        let fits_side = |drawn: Pixels, node: Pixels| {
            drawn >= node * 0.75 && drawn <= node + RING_OUTSET * 2. + px(1.5)
        };
        quad.background.as_solid().is_some_and(|fill| fill.a == 0.)
            && quad.border_widths.top.0 > 0.
            && hue(quad.border_color)
            && near(drawn.center().x, bounds.center().x)
            && near(drawn.center().y, bounds.center().y)
            && fits_side(drawn.size.width, bounds.size.width)
            && fits_side(drawn.size.height, bounds.size.height)
    });
    assert!(
        ringed || !ring_required,
        "{context}, {key}: {stop} at {bounds:?} holds keyboard focus without the kit \
         focus ring around it (kit::focus_ring)"
    );
    let filled = quads.iter().find(|quad| {
        // GPUI can paint a square border as solid quads the size of the
        // entire box, each clipped to one thin strip along its edge.
        let drawn = unscaled(quad.bounds.intersect(&quad.content_mask.bounds));
        quad.background.as_solid().is_some_and(hue)
            && area(&drawn.intersect(&bounds)) >= area(&bounds) / 4.
    });
    assert!(
        filled.is_none(),
        "{context}, {key}: {stop} at {bounds:?} is filled with the focus colour \
         ({filled:?}); its focus must be a ring, not a fill"
    );
}

/// Recognize a focus-colour outline.
fn paints_control_focus(
    window: &Window,
    bounds: Bounds<Pixels>,
    ring: gpui::Hsla,
    track_only: bool,
) -> bool {
    let scale = window.scale_factor();
    let bounds = bounds.scale(scale);
    let near = |a: gpui::ScaledPixels, b: gpui::ScaledPixels| (a.0 - b.0).abs() <= 2. * scale;
    window.painted_quads().iter().any(|quad| {
        let drawn = quad.bounds;
        let colour = quad.border_color;
        let focus_colour = (colour.h - ring.h).abs() < 1e-3
            && (colour.s - ring.s).abs() < 1e-3
            && (colour.l - ring.l).abs() < 1e-3;
        if colour.a == 0.
            || !drawn.intersects(&quad.content_mask.bounds)
            || !focus_colour
            || quad.border_widths.top.0 == 0.
        {
            return false;
        }
        // The toolkit switch rings the track at one end of the labelled row.
        if track_only {
            return bounds.contains(&drawn.center());
        }
        near(drawn.center().x, bounds.center().x)
            && near(drawn.center().y, bounds.center().y)
            && drawn.size.width.0 >= bounds.size.width.0 * 0.75
            && drawn.size.width.0 <= bounds.size.width.0 + 8. * scale
            && drawn.size.height.0 >= bounds.size.height.0 * 0.75
            && drawn.size.height.0 <= bounds.size.height.0 + 8. * scale
    })
}

fn area(bounds: &Bounds<Pixels>) -> f32 {
    f32::from(bounds.size.width) * f32::from(bounds.size.height)
}

fn fits(bounds: Bounds<Pixels>, visible: Bounds<Pixels>) -> bool {
    bounds.size.height <= visible.size.height + px(0.5)
        && bounds.size.width <= visible.size.width + px(0.5)
}

fn inside(bounds: Bounds<Pixels>, visible: Bounds<Pixels>) -> bool {
    let tolerance = px(0.5);
    bounds.left() >= visible.left() - tolerance
        && bounds.right() <= visible.right() + tolerance
        && bounds.top() >= visible.top() - tolerance
        && bounds.bottom() <= visible.bottom() + tolerance
}

/// Where the focused control's paint is clipped: GPUI splits a bordered,
/// rounded quad into bands that each carry part of the clip, so the bands of
/// one quad together show how much of it paints. Returns the ring's (or, for
/// the kit's halo, the box's) bounds and the union of their clips; `None`
/// when the control paints no box.
fn clip_of(window: &Window, bounds: Bounds<Pixels>) -> Option<(Bounds<Pixels>, Bounds<Pixels>)> {
    let scale = window.scale_factor();
    let logical = |bounds: Bounds<gpui::ScaledPixels>| {
        Bounds::new(
            point(px(bounds.origin.x.0 / scale), px(bounds.origin.y.0 / scale)),
            size(
                px(bounds.size.width.0 / scale),
                px(bounds.size.height.0 / scale),
            ),
        )
    };
    let near = |a: Pixels, b: Pixels| (a - b).abs() <= px(0.75);
    let same_box = |quad: Bounds<Pixels>, target: Bounds<Pixels>| {
        near(quad.left(), target.left())
            && near(quad.right(), target.right())
            && near(quad.top(), target.top())
            && near(quad.bottom(), target.bottom())
    };
    let mut groups: Vec<(Bounds<Pixels>, Bounds<Pixels>)> = Vec::new();
    for quad in window.painted_quads() {
        let (quad, mask) = (logical(quad.bounds), logical(quad.content_mask.bounds));
        if !(0..=5).any(|grow| same_box(quad, bounds.dilate(px(grow as f32)))) {
            continue;
        }
        let shown = mask.intersect(&quad);
        match groups.iter_mut().find(|(seen, _)| *seen == quad) {
            Some((_, union)) if !shown.is_empty() => *union = union.union(&shown),
            Some(_) => {}
            None => groups.push((quad, shown)),
        }
    }
    // The widest group is the ring band when the control paints one.
    groups
        .into_iter()
        .max_by(|(a, _), (b, _)| area(a).total_cmp(&area(b)))
}
